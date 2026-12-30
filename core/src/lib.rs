mod anilist;
mod commands;
mod db;
pub mod db_validate;
mod discord;
mod library;
pub mod models;
mod mpvipc;
mod playback;
mod recognize;
mod rss;
mod show_torrents;
mod sync_queue;
pub mod updater;

use parking_lot::Mutex;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub use anilist::valid_account_id;
pub use commands::TrackingConfig;
pub use db::Db;
pub use library::{library_binding_folder, LibraryBinding, LibraryBindingScope};
pub use models::*;
pub use playback::{NowPlaying, TrackingPrompt};
pub use sync_queue::{AbsentCorrection, PendingChange, WatchHistoryItem};

pub struct ProfileWait {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl ProfileWait {
    pub const TIMEOUT: Duration = Duration::from_secs(1);

    pub fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            deadline: Instant::now() + Self::TIMEOUT,
            cancelled,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Profile opening cancelled.".into());
        }
        Ok(())
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn lock(&self, file: &std::fs::File) -> Result<(), String> {
        use std::fs::TryLockError;

        loop {
            self.check()?;
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error))
                    if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.to_string()),
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Profile initialization is busy. Retry in a moment.".into());
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    #[cfg(unix)]
    pub fn secure_profile_dir(&self, path: &Path, allow_empty_shared: bool) -> Result<(), String> {
        secure_profile_dir_with_hook(
            self,
            path,
            allow_empty_shared,
            can_restore_profile_mode,
            || {},
        )
    }
}

#[cfg(unix)]
pub fn secure_profile_dir(path: &Path, allow_empty_shared: bool) -> Result<(), String> {
    ProfileWait::new(Arc::default()).secure_profile_dir(path, allow_empty_shared)
}

#[cfg(unix)]
fn secure_profile_dir_with_hook(
    wait: &ProfileWait,
    path: &Path,
    allow_empty_shared: bool,
    can_restore_mode: impl FnOnce(u32, u32) -> bool,
    after_tighten: impl FnOnce(),
) -> Result<(), String> {
    use std::fs::{File, Permissions};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let directory = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            format!(
                "Could not open profile directory {}: {error}",
                path.display()
            )
        })?;
    wait.lock(&directory).map_err(|error| {
        format!(
            "Could not lock profile directory {}: {error}",
            path.display()
        )
    })?;
    let metadata = directory.metadata().map_err(|error| error.to_string())?;
    let euid = unsafe { libc::geteuid() };
    if i64::from(metadata.uid()) != i64::from(euid) {
        return Err(format!(
            "The profile directory must be owned by the current user: {}",
            path.display()
        ));
    }
    let mode = metadata.mode() & 0o7777;
    let shared = mode & 0o022 != 0;
    let check_identity = || -> Result<(), String> {
        let current = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if (current.dev(), current.ino()) != (metadata.dev(), metadata.ino()) {
            return Err(format!("The profile directory changed: {}", path.display()));
        }
        Ok(())
    };
    let empty = || -> Result<bool, String> {
        check_identity()?;
        let result = profile_dir_is_empty(&directory);
        check_identity()?;
        result.map_err(|error| error.to_string())
    };
    let shared_error = || {
        format!(
            "The profile directory must not be writable by other users: {}",
            path.display()
        )
    };
    if shared && !(allow_empty_shared && can_restore_mode(mode, metadata.gid()) && empty()?) {
        return Err(shared_error());
    }
    if mode == 0o700 {
        return Ok(());
    }
    directory
        .set_permissions(Permissions::from_mode(0o700))
        .map_err(|error| {
            format!(
                "Could not secure profile directory {}: {error}",
                path.display()
            )
        })?;
    if !shared {
        return Ok(());
    }
    after_tighten();
    let error = match empty() {
        Ok(true) => return Ok(()),
        Ok(false) => shared_error(),
        Err(error) => error,
    };
    directory
        .set_permissions(Permissions::from_mode(mode))
        .and_then(|()| verify_restored_profile_mode(&directory, mode))
        .map_err(|restore_error| {
            format!(
                "{error}. Could not restore permissions on profile directory {}: {restore_error}",
                path.display()
            )
        })?;
    Err(error)
}

#[cfg(unix)]
fn can_restore_special_bits<G: TryFrom<u32> + PartialEq>(
    mode: u32,
    egid: G,
    supplementary_groups: &[G],
    dir_gid: u32,
) -> bool {
    if mode & 0o4000 != 0 {
        return false;
    }
    mode & 0o2000 == 0
        || G::try_from(dir_gid).is_ok_and(|gid| gid == egid || supplementary_groups.contains(&gid))
}

#[cfg(unix)]
fn can_restore_profile_mode(mode: u32, dir_gid: u32) -> bool {
    if mode & 0o2000 == 0 {
        return can_restore_special_bits::<libc::gid_t>(mode, 0, &[], dir_gid);
    }
    let egid = unsafe { libc::getegid() };
    supplementary_groups()
        .is_ok_and(|groups| can_restore_special_bits(mode, egid, &groups, dir_gid))
}

#[cfg(unix)]
fn supplementary_groups() -> std::io::Result<Vec<libc::gid_t>> {
    use std::io;

    loop {
        let size = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        let capacity = size.max(1);
        let mut groups = vec![0; capacity as usize];
        let count = unsafe { libc::getgroups(capacity, groups.as_mut_ptr()) };
        if count >= 0 {
            groups.truncate(count as usize);
            return Ok(groups);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINVAL) {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn verify_restored_profile_mode(directory: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let restored = directory.metadata()?.mode() & 0o7777;
    if restored == mode {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "expected mode {mode:04o}, found {restored:04o}"
    )))
}

#[cfg(unix)]
fn profile_dir_is_empty(directory: &std::fs::File) -> std::io::Result<bool> {
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::ptr::NonNull;

    struct DirStream(NonNull<libc::DIR>);

    impl Drop for DirStream {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    // Each check needs a fresh directory offset.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let Some(stream) = NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) }) else {
        return Err(io::Error::last_os_error());
    };
    let _ = fd.into_raw_fd();
    let stream = DirStream(stream);

    loop {
        clear_errno();
        let entry = unsafe { libc::readdir(stream.0.as_ptr()) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) {
                Ok(true)
            } else {
                Err(error)
            };
        }
        let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
}

#[cfg(unix)]
fn clear_errno() {
    #[cfg(target_os = "aix")]
    use libc::_Errno as errno;
    #[cfg(any(target_os = "illumos", target_os = "solaris"))]
    use libc::___errno as errno;
    #[cfg(any(
        target_os = "android",
        target_os = "cygwin",
        target_os = "espidf",
        target_os = "netbsd",
        target_os = "nuttx",
        target_os = "openbsd",
        target_env = "newlib"
    ))]
    use libc::__errno as errno;
    #[cfg(any(
        target_os = "dragonfly",
        target_os = "emscripten",
        target_os = "fuchsia",
        target_os = "hurd",
        target_os = "l4re",
        target_os = "linux",
        target_os = "redox"
    ))]
    use libc::__errno_location as errno;
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    use libc::__error as errno;
    #[cfg(target_os = "nto")]
    use libc::__get_errno_ptr as errno;
    #[cfg(target_os = "haiku")]
    use libc::_errnop as errno;

    #[cfg(not(target_os = "vxworks"))]
    unsafe {
        *errno() = 0;
    }
    #[cfg(target_os = "vxworks")]
    unsafe {
        libc::errnoSet(0);
    }
}

pub trait Platform: Send + Sync {
    fn open_url(&self, url: &str) -> Result<(), String>;
    fn open_path(&self, path: &Path) -> Result<(), String>;
    fn reveal_path(&self, path: &Path) -> Result<(), String>;
}

#[derive(Clone, Debug)]
pub struct Event {
    pub generation: u64,
    pub account_id: Option<i64>,
    pub prompt_id: Option<u64>,
    pub kind: EventKind,
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum EventKind {
    AuthExpired,
    NowPlaying(NowPlaying),
    TrackingPrompt(TrackingPrompt),
    TrackingAsk(TrackingPrompt),
    EpisodeUpdated(ListEntry),
    PendingChanged(Option<Vec<i64>>),
    WatchHistoryUpdated(i64),
    UpdateAvailable(UpdateInfo),
    UpdateFailed(String),
}

impl EventKind {
    fn is_global(&self) -> bool {
        matches!(self, Self::UpdateAvailable(_) | Self::UpdateFailed(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventOrigin {
    pub generation: u64,
    pub account_id: Option<i64>,
}

#[derive(Clone)]
pub struct Core {
    state: Arc<commands::AppState>,
    runtime: tokio::runtime::Handle,
    platform: Arc<dyn Platform>,
    data_dir: PathBuf,
    latest_update: Arc<Mutex<Option<UpdateInfo>>>,
    failed_update: Arc<Mutex<Option<String>>>,
    services_started: Arc<AtomicBool>,
    quitting: tokio::sync::watch::Sender<bool>,
    detected_watch: Arc<Mutex<Option<playback::DetectedWatch>>>,
    discord_updates: tokio::sync::watch::Sender<Option<discord::PresenceInfo>>,
}

impl Core {
    pub fn open(
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
        platform: Arc<dyn Platform>,
    ) -> Result<Self, String> {
        Self::open_with_wait(
            data_dir,
            runtime,
            platform,
            &ProfileWait::new(Arc::default()),
        )
    }

    pub fn open_with_wait(
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
        platform: Arc<dyn Platform>,
        wait: &ProfileWait,
    ) -> Result<Self, String> {
        wait.check()?;
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .recursive(true)
            .create(&data_dir)
            .map_err(|e| e.to_string())?;
        #[cfg(unix)]
        wait.secure_profile_dir(&data_dir, true)?;
        wait.check()?;
        let db = db::Db::open(&data_dir.join("kurisu.db")).map_err(|e| e.to_string())?;
        Ok(Self::from_db(db, data_dir, runtime, platform))
    }

    pub fn from_db(
        db: db::Db,
        data_dir: PathBuf,
        runtime: tokio::runtime::Handle,
        platform: Arc<dyn Platform>,
    ) -> Self {
        let mut anilist = anilist::AniList::new();
        if let Ok(Some(token)) = db.saved_token() {
            anilist.set_token(Some(token));
        }
        let matchers = if anilist.has_token() {
            recognize::build_matchers(&db)
        } else {
            Vec::new()
        };
        let (events, _) = broadcast::channel(128);
        Self {
            state: Arc::new(commands::AppState {
                anilist: Mutex::new(anilist),
                db: Arc::new(db),
                user: Mutex::new(None),
                auth_intent: tokio::sync::watch::channel(0).0,
                entry_lock: Default::default(),
                remote_lock: Default::default(),
                matchers: Mutex::new(Arc::new(matchers)),
                library_cache: Default::default(),
                events,
                last_auth_expired: Mutex::new(None),
                last_now_playing: Mutex::new(None),
                last_tracking_prompt: Mutex::new(None),
                staged_progress: Mutex::new(None),
            }),
            runtime,
            platform,
            data_dir,
            latest_update: Arc::new(Mutex::new(None)),
            failed_update: Arc::new(Mutex::new(None)),
            services_started: Arc::new(AtomicBool::new(false)),
            quitting: tokio::sync::watch::channel(false).0,
            detected_watch: Default::default(),
            discord_updates: tokio::sync::watch::channel(None).0,
        }
    }

    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(future)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.state.events.subscribe()
    }
    pub fn generation(&self) -> u64 {
        *self.state.auth_intent.borrow()
    }
    pub fn remote_write_active(&self) -> bool {
        self.state.remote_lock.try_lock().is_err()
    }
    pub async fn wait_for_remote_settlement(&self, generation: u64) -> bool {
        if self.generation() != generation {
            return false;
        }
        let mut changes = self.state.auth_intent.subscribe();
        tokio::select! {
            biased;
            _ = changes.wait_for(|current| *current != generation) => false,
            guard = self.state.remote_lock.lock() => {
                drop(guard);
                self.generation() == generation
            }
        }
    }
    #[cfg(feature = "test-support")]
    pub async fn hold_remote_lock_for_test(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.state.remote_lock.clone().lock_owned().await
    }
    pub(crate) fn state(&self) -> &commands::AppState {
        &self.state
    }
    pub(crate) fn app_setting_sync(&self, key: &str) -> Option<String> {
        if !["close_to_tray", "auto_update"].contains(&key) {
            return None;
        }
        self.state.db.get_setting(key).ok().flatten()
    }
    pub fn emit(&self, kind: EventKind) {
        self.state.emit(kind);
    }

    pub fn event_is_current(&self, event: &Event) -> bool {
        self.state.event_is_current(event)
    }

    pub fn cached_tracking_target(&self, prompt: &TrackingPrompt) -> Option<i64> {
        self.state
            .db
            .cached_episode_total(prompt.media_id)
            .ok()
            .flatten()
            .map(|total| total.map_or(prompt.episode, |total| prompt.episode.min(total)))
    }

    pub async fn acknowledge_tracking_prompt(&self, event: Event) -> bool {
        self.state.acknowledge_tracking_prompt(event).await
    }

    pub fn recovery_events(&self) -> Vec<Event> {
        let mut events = Vec::with_capacity(6);
        let expired = self.state.last_auth_expired.lock().clone();
        if let Some(expired) = expired {
            if self.event_is_current(&expired) {
                events.push(expired);
            }
        }
        let origin = self.state.origin();
        events.push(Event {
            generation: origin.generation,
            account_id: origin.account_id,
            prompt_id: None,
            kind: EventKind::PendingChanged(None),
        });
        let now = self.state.last_now_playing.lock().clone();
        events.push(
            now.filter(|event| self.event_is_current(event))
                .unwrap_or(Event {
                    generation: origin.generation,
                    account_id: origin.account_id,
                    prompt_id: None,
                    kind: EventKind::NowPlaying(playback::idle()),
                }),
        );
        if let Some(prompt) = self.state.retained_tracking_prompt() {
            events.push(prompt);
        }
        if let Some(info) = self.latest_update.lock().clone() {
            events.push(Event {
                generation: origin.generation,
                account_id: None,
                prompt_id: None,
                kind: EventKind::UpdateAvailable(info),
            });
        }
        if let Some(message) = self.failed_update.lock().clone() {
            events.push(Event {
                generation: origin.generation,
                account_id: None,
                prompt_id: None,
                kind: EventKind::UpdateFailed(message),
            });
        }
        events
    }
    pub(crate) fn update_discord(&self, desired: Option<discord::PresenceInfo>) {
        self.discord_updates.send_replace(desired);
    }

    pub async fn get_preference(&self, key: String) -> Result<Option<String>, String> {
        let db_key = preference_key(&key)?;
        if is_scoped_list_preference(&key) {
            let _entry = self.state.entry_lock.lock().await;
            let has_token = self.state.anilist.lock().has_token();
            return self
                .state
                .db
                .get_scoped_preference(&db_key, has_token)
                .map_err(|e| e.to_string());
        }
        self.state
            .db
            .get_setting(&db_key)
            .map_err(|e| e.to_string())
    }

    pub fn get_list_sort_preferences(&self) -> [Result<Option<String>, String>; 2] {
        self.state
            .db
            .get_list_sort_preferences()
            .map(|value| value.map_err(|error| error.to_string()))
    }

    pub fn set_list_sort_preferences(&self, sort: &str, descending: bool) -> Result<(), String> {
        self.state
            .db
            .set_settings(&[
                ("native_preference:kurisu.list.sort", sort),
                (
                    "native_preference:kurisu.list.dir",
                    if descending { "desc" } else { "asc" },
                ),
            ])
            .map_err(|error| error.to_string())
    }

    pub async fn confirm_tracking_prompt(
        &self,
        event: Event,
        displayed_target: i64,
    ) -> Result<(), String> {
        commands::confirm_tracking_prompt(event, displayed_target, &self.state).await
    }
    pub async fn set_preference(&self, key: String, value: Option<String>) -> Result<(), String> {
        if is_scoped_list_preference(&key) {
            return Err("Scoped list preferences require set_workspace_preference".into());
        }
        let key = preference_key(&key)?;
        match value {
            Some(value) => self
                .state
                .db
                .set_setting(&key, &value)
                .map_err(|e| e.to_string()),
            None => self
                .state
                .db
                .delete_setting(&key)
                .map_err(|e| e.to_string()),
        }
    }

    pub async fn set_workspace_preference(
        &self,
        key: String,
        value: Option<String>,
        account: Option<i64>,
    ) -> Result<(), String> {
        if is_scoped_list_preference(&key) {
            let db_key = preference_key(&key)?;
            // Account replacement and queued list writes must agree on the owner at commit.
            let _entry = self.state.entry_lock.lock().await;
            let has_token = self.state.anilist.lock().has_token();
            return self
                .state
                .db
                .set_scoped_preference(&db_key, value.as_deref(), account, has_token)
                .map_err(|e| e.to_string());
        }
        self.set_preference(key, value).await
    }
}

fn is_scoped_list_preference(key: &str) -> bool {
    matches!(
        key,
        "kurisu.list.q" | "kurisu.list.filter" | "kurisu.list.synced"
    )
}

fn preference_key(key: &str) -> Result<String, String> {
    const KEYS: &[&str] = &[
        "kurisu.list.sort",
        "kurisu.list.dir",
        "kurisu.list.filter",
        "kurisu.list.q",
        "kurisu.list.synced",
        "kurisu.cal.mine",
        "kurisu.torrents.new",
        "kurisu.torrents.statuses",
        "kurisu.torrents.filters",
    ];
    if KEYS.contains(&key) {
        Ok(format!("native_preference:{key}"))
    } else {
        Err(format!("not a UI preference key: {key}"))
    }
}

pub struct Services {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    playback: Option<playback::PlaybackTask>,
    started: Option<Arc<AtomicBool>>,
}

impl Services {
    pub async fn shutdown(mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some(playback) = self.playback.take() {
            playback.shutdown().await;
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }
}

impl Drop for Services {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.playback.take();
        if let Some(started) = self.started.take() {
            started.store(false, Ordering::SeqCst);
        }
    }
}

impl Core {
    pub fn start_services(&self) -> Services {
        if self.services_started.swap(true, Ordering::SeqCst) {
            return Services {
                tasks: Vec::new(),
                playback: None,
                started: None,
            };
        }
        self.discord_updates.send_replace(None);
        let discord_rx = self.discord_updates.subscribe();
        let discord = self.spawn(async move {
            discord::run(discord_rx).await;
        });
        let playback = playback::spawn(self.clone());
        let core = self.clone();
        let sync = self.spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                if let Err(error) = sync_queue::flush_background(core.state()).await {
                    log::debug!("pending sync: {error}");
                }
            }
        });
        let core = self.clone();
        let updates = self.spawn(async move {
            let data_dir = core.data_dir.clone();
            let failed = tokio::task::spawn_blocking(move || {
                updater::sweep_update_leftovers(&data_dir);
                updater::sweep_install_dir()
            })
            .await
            .unwrap_or(false);
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if failed {
                let message = updater::FAILED_MESSAGE.to_string();
                *core.failed_update.lock() = Some(message.clone());
                core.emit(EventKind::UpdateFailed(message));
            }
            if !updater::auto_check_eligible() {
                return;
            }
            let check = core.clone();
            let notify = core.clone();
            updater::watch_updates(
                move || check.app_setting_sync("auto_update").as_deref() != Some("0"),
                move |info| {
                    *notify.latest_update.lock() = Some(info.clone());
                    notify.emit(EventKind::UpdateAvailable(info));
                },
            )
            .await;
        });
        Services {
            tasks: vec![discord, sync, updates],
            playback: Some(playback),
            started: Some(self.services_started.clone()),
        }
    }
}

impl Core {
    pub async fn get_tracking_config(&self) -> TrackingConfig {
        commands::get_tracking_config(&self.state)
    }
    pub async fn try_get_tracking_config(&self) -> Result<TrackingConfig, String> {
        commands::try_get_tracking_config(&self.state)
    }
    pub async fn set_tracking_config(
        &self,
        mode: String,
        prompt_seconds: u64,
        auto_percent: u64,
        auto_ask: bool,
        mpv_ipc_socket: String,
        discord_enabled: bool,
    ) -> Result<TrackingConfig, String> {
        commands::set_tracking_config(
            mode,
            prompt_seconds,
            auto_percent,
            auto_ask,
            mpv_ipc_socket,
            discord_enabled,
            &self.state,
        )
    }
    pub async fn is_logged_in(&self) -> bool {
        commands::is_logged_in(&self.state)
    }
    pub async fn get_app_setting(&self, key: String) -> Result<Option<String>, String> {
        commands::get_app_setting(key, &self.state)
    }
    pub async fn set_app_setting(&self, key: String, value: String) -> Result<(), String> {
        commands::set_app_setting(key, value, &self.state)
    }
    pub async fn login_with_token(&self, token: String) -> Result<User, String> {
        self.login(Some(token), None).await
    }

    /// An absent token starts browser sign-in. The list owner can outlive sign-out.
    pub async fn login(
        &self,
        token: Option<String>,
        last_account: Option<i64>,
    ) -> Result<User, String> {
        self.login_for_intent(self.begin_login_intent(), token, last_account)
            .await
    }

    pub fn begin_login_intent(&self) -> u64 {
        if *self.quitting.borrow() {
            return self.generation();
        }
        self.state.begin_auth_intent()
    }

    pub async fn login_for_intent(
        &self,
        intent: u64,
        token: Option<String>,
        last_account: Option<i64>,
    ) -> Result<User, String> {
        let mut quitting = self.quitting.subscribe();
        tokio::select! {
            biased;
            _ = quitting.wait_for(|quit| *quit) => Err("Sign-in cancelled during shutdown.".into()),
            result = async {
                match token {
                    Some(token) => commands::login_with_token_inner(token, &self.state, intent, last_account).await,
                    None => commands::login_oauth(self.platform.as_ref(), &self.state, intent, last_account).await,
                }
            } => result,
        }
    }

    /// Cancel sign-in without invalidating playback writes draining in Services::shutdown.
    pub fn begin_quit(&self) {
        self.quitting.send_replace(true);
    }

    pub fn cancel_login(&self) {
        self.state.cancel_login();
    }
    pub async fn logout(&self) -> Result<(), String> {
        commands::logout(&self.state).await
    }
    pub async fn current_user(&self) -> Result<Option<User>, String> {
        commands::current_user_mode(&self.state, false).await
    }
    pub async fn saved_account_id(&self) -> Option<i64> {
        self.state.db.saved_list_owner()
    }
    pub async fn refresh_current_user(&self) -> Result<Option<User>, String> {
        commands::current_user_mode(&self.state, true).await
    }
    pub async fn search_anime_page(&self, query: String, page: i64) -> Result<SearchPage, String> {
        self.search_anime_page_after(query, page, &[]).await
    }
    pub async fn search_anime_page_after(
        &self,
        query: String,
        page: i64,
        accepted_ids: &[i64],
    ) -> Result<SearchPage, String> {
        commands::search_anime_page(query, page, accepted_ids, &self.state).await
    }
    pub async fn get_season(&self, season: String, year: i64) -> Result<Vec<Media>, String> {
        commands::get_season(season, year, &self.state).await
    }
    pub async fn get_recommendations(&self, media_id: i64) -> Result<Vec<Media>, String> {
        commands::get_recommendations(media_id, &self.state).await
    }
    pub async fn get_media(&self, id: i64) -> Result<Media, String> {
        commands::get_media(id, &self.state).await
    }
    pub async fn get_media_detail(&self, id: i64) -> Result<MediaDetail, String> {
        commands::get_media_detail(id, &self.state).await
    }
    pub async fn get_airing_schedule(
        &self,
        start: i64,
        end: i64,
    ) -> Result<Vec<AiringItem>, String> {
        commands::get_airing_schedule(start, end, &self.state).await
    }
    pub async fn sync_my_list(&self) -> Result<Vec<ListEntry>, String> {
        commands::sync_my_list_inner(&self.state).await
    }
    pub async fn local_entries(&self) -> Result<Vec<ListEntry>, String> {
        commands::local_entries(&self.state).await
    }
    pub async fn local_entry_updates(
        &self,
        media_ids: Vec<i64>,
        account_id: i64,
    ) -> Result<Vec<Option<ListEntry>>, String> {
        commands::local_entry_updates(media_ids, account_id, &self.state).await
    }
    pub async fn get_entry(&self, media_id: i64) -> Result<Option<ListEntry>, String> {
        commands::get_entry(media_id, &self.state).await
    }
    pub async fn update_entry(
        &self,
        media_id: i64,
        status: Option<String>,
        progress: Option<i64>,
        score: Option<f64>,
        repeat: Option<i64>,
    ) -> Result<ListEntry, String> {
        commands::update_entry(media_id, status, progress, score, repeat, &self.state).await
    }
    pub async fn set_progress(
        &self,
        media_id: i64,
        progress: i64,
        expected: Option<i64>,
    ) -> Result<ListEntry, String> {
        commands::set_progress(media_id, progress, expected, &self.state).await
    }
    pub async fn get_library_folders(&self) -> Result<Vec<String>, String> {
        commands::get_library_folders(&self.state).await
    }
    pub async fn add_library_folder(&self, path: String) -> Result<Vec<String>, String> {
        commands::add_library_folder(path, &self.state).await
    }
    pub async fn remove_library_folder(&self, path: String) -> Result<Vec<String>, String> {
        commands::remove_library_folder(path, &self.state).await
    }
    pub async fn scan_library(&self) -> Result<LibraryScan, String> {
        commands::scan_library(&self.state).await
    }
    pub async fn bind_library_path(
        &self,
        path: String,
        media_id: i64,
        episode_offset: Option<i64>,
        scope: LibraryBindingScope,
    ) -> Result<(), String> {
        commands::bind_library_path(path, media_id, episode_offset, scope, &self.state).await
    }
    pub async fn relink_library_file(
        &self,
        path: String,
        media_id: i64,
        episode_offset: Option<i64>,
        expected_owner: i64,
    ) -> Result<(), String> {
        self.relink_library_path(
            path,
            media_id,
            episode_offset,
            LibraryBindingScope::File,
            expected_owner,
        )
        .await
    }

    pub async fn relink_library_path(
        &self,
        path: String,
        media_id: i64,
        episode_offset: Option<i64>,
        scope: LibraryBindingScope,
        expected_owner: i64,
    ) -> Result<(), String> {
        commands::bind_library_path_checked(
            path,
            media_id,
            episode_offset,
            scope,
            Some(expected_owner),
            &self.state,
        )
        .await
    }

    /// Return the exact owner even when a different folder binding is active.
    pub async fn library_binding_for(&self, path: String) -> Result<Option<i64>, String> {
        commands::library_binding_for(path, &self.state).await
    }
    pub async fn library_binding_details(
        &self,
        path: String,
    ) -> Result<Option<LibraryBinding>, String> {
        commands::library_binding_details(path, &self.state).await
    }
    pub async fn get_watch_history(
        &self,
        limit: Option<i64>,
        before: Option<i64>,
    ) -> Result<Vec<WatchHistoryItem>, String> {
        commands::get_watch_history(limit, before, &self.state).await
    }
    pub async fn unbind_library_media(&self, media_id: i64) -> Result<(), String> {
        commands::unbind_library_media(media_id, &self.state).await
    }
    pub async fn get_rss_feeds(&self) -> Result<Vec<String>, String> {
        commands::get_rss_feeds(&self.state)
    }
    pub async fn add_rss_feed(&self, url: String) -> Result<Vec<String>, String> {
        commands::add_rss_feed(url, &self.state)
    }
    pub async fn remove_rss_feed(&self, url: String) -> Result<Vec<String>, String> {
        commands::remove_rss_feed(url, &self.state)
    }
    pub async fn fetch_torrents(&self) -> Result<TorrentFetch, String> {
        commands::fetch_torrents(&self.state).await
    }
    pub async fn mark_torrents_seen(&self, guids: Vec<String>) -> Result<(), String> {
        commands::mark_torrents_seen(guids, &self.state)
    }
    pub async fn search_torrents(
        &self,
        query: String,
        category: Option<String>,
        filter: Option<String>,
    ) -> Result<Vec<TorrentItem>, String> {
        commands::search_torrents(query, category, filter, &self.state).await
    }
    pub async fn find_show_torrents(
        &self,
        media_id: i64,
        category: Option<String>,
        filter: Option<String>,
    ) -> Result<ShowTorrents, String> {
        commands::find_show_torrents(media_id, category, filter, &self.state).await
    }
    pub async fn get_user_stats(&self) -> Result<UserStats, String> {
        commands::get_user_stats(&self.state).await
    }
    pub async fn get_notifications_page(&self, page: i64) -> Result<NotificationPage, String> {
        commands::get_notifications_page(page, &self.state).await
    }
    pub async fn mark_notifications_read(&self) -> Result<(), String> {
        commands::mark_notifications_read(&self.state).await
    }
    pub async fn check_update(&self) -> Result<UpdateInfo, String> {
        commands::check_update().await
    }
    pub async fn install_update(&self) -> Result<String, String> {
        commands::install_update(self.data_dir.clone(), None).await
    }
    pub async fn install_confirmed_update(&self, tag: String) -> Result<String, String> {
        commands::install_update(self.data_dir.clone(), Some(&tag)).await
    }
    pub async fn get_pending_changes(&self) -> Result<Vec<PendingChange>, String> {
        sync_queue::get_pending_changes(&self.state).await
    }
    /// Returns no result if the requested session is no longer current.
    pub async fn get_pending_changes_for(
        &self,
        generation: u64,
        account: i64,
    ) -> Result<Option<Vec<PendingChange>>, String> {
        sync_queue::read_pending_changes(
            &self.state,
            Some(EventOrigin {
                generation,
                account_id: Some(account),
            }),
        )
        .await
    }
    pub async fn sync_pending_changes(&self) -> Result<Vec<PendingChange>, String> {
        sync_queue::sync_pending_changes(&self.state).await
    }
    /// Correct a removed entry's saved edit locally. Sending requires a new review.
    pub async fn correct_absent_pending_change(
        &self,
        displayed: &PendingChange,
        progress: Option<i64>,
        score: Option<f64>,
    ) -> Result<(), String> {
        sync_queue::correct_absent_pending_change(displayed, progress, score, &self.state).await
    }
    pub async fn resolve_pending_change(
        &self,
        keep_local: bool,
        displayed: &PendingChange,
    ) -> Result<(), String> {
        sync_queue::resolve_displayed_pending_change(keep_local, displayed, &self.state).await
    }
    pub fn pending_update_failed(&self) -> Option<String> {
        self.failed_update.lock().clone()
    }
    pub fn clear_update_failed(&self) {
        let had = self.failed_update.lock().take().is_some();
        if had {
            drop(self.runtime.spawn_blocking(|| {
                let _ = updater::take_update_failed();
            }));
        }
    }
    pub async fn take_update_failed(&self) -> Option<String> {
        let failed = self.failed_update.lock().take();
        if failed.is_some() {
            let _ = tokio::task::spawn_blocking(updater::take_update_failed).await;
        }
        failed
    }
    pub async fn take_pending_update(&self) -> Option<UpdateInfo> {
        self.latest_update.lock().take()
    }
}

#[cfg(test)]
mod core_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) struct TestPlatform;
    impl Platform for TestPlatform {
        fn open_url(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn open_path(&self, _: &Path) -> Result<(), String> {
            Ok(())
        }
        fn reveal_path(&self, _: &Path) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(unix)]
    fn group_writable_profile(mode: u32) -> (commands::TestDirectory, PathBuf) {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::{chown, PermissionsExt};

        let parent = commands::TestDirectory::new();
        let path = parent.0.join("profile");
        fs::create_dir(&path).unwrap();
        if mode & 0o2000 != 0 {
            let egid = i64::from(unsafe { libc::getegid() });
            chown(&path, None, Some(egid.try_into().unwrap())).unwrap();
        }
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        (parent, path)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_rejects_retry_after_a_profile_gains_an_entry_during_permission_change() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        for mode in [0o775, 0o2775] {
            let (_parent, path) = group_writable_profile(mode);
            let current_mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(current_mode(), mode);

            let injected = path.join("injected");
            let error = secure_profile_dir_with_hook(
                &ProfileWait::new(Arc::default()),
                &path,
                true,
                can_restore_profile_mode,
                || {
                    assert_eq!(current_mode(), 0o700);
                    fs::write(&injected, b"fixture").unwrap();
                },
            )
            .expect_err("reject a profile populated after tightening permissions");
            assert_eq!(
                error,
                format!(
                    "The profile directory must not be writable by other users: {}",
                    path.display()
                )
            );
            assert_eq!(current_mode(), mode);

            let error = Core::open(
                path.clone(),
                tokio::runtime::Handle::current(),
                Arc::new(TestPlatform),
            )
            .err()
            .expect("reject the same profile on retry");
            assert!(error.contains("writable by other users"), "{error}");
            assert_eq!(current_mode(), mode);
            assert_eq!(fs::read(injected).unwrap(), b"fixture");
            assert!(!path.join("kurisu.db").exists());
        }
    }

    fn open(label: &str) -> (Core, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "kurisu-core-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let core = Core::open(
            dir.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(TestPlatform),
        )
        .unwrap();
        (core, dir)
    }

    fn logout_fixture(db: Db) -> Core {
        db.upsert_media(&Media {
            id: 1,
            title_english: Some("Fixture series".into()),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        Core::from_db(
            db,
            PathBuf::new(),
            tokio::runtime::Handle::current(),
            Arc::new(TestPlatform),
        )
    }

    #[tokio::test]
    async fn opening_cache_without_a_saved_token_keeps_it_hidden() {
        let core = logout_fixture(Db::open(Path::new(":memory:")).unwrap());
        assert!(core.state.db.get_entry(1).unwrap().is_some());
        assert!(core.state.matchers.lock().is_empty());
        library::bind_path(&core.state.db, "/anime", 1, -2).unwrap();
        core.state
            .db
            .put_pending(
                7,
                &sync_queue::Pending {
                    media_id: 1,
                    deleting: false,
                    deletion_id: None,
                    base: core.state.db.get_entry(1).unwrap(),
                    patch: sync_queue::Patch {
                        progress: Some(5),
                        ..Default::default()
                    },
                    error: None,
                    conflict: false,
                    missing_media: false,
                    score_format: None,
                    playback: false,
                    base_score_format: None,
                    rejected_progress: None,
                    retry_error: None,
                    rejected_total: None,
                },
            )
            .unwrap();
        core.state.db.set_setting("anilist_user_id", "7").unwrap();
        assert!(core.local_entries().await.unwrap().is_empty());
        assert!(core.get_entry(1).await.unwrap().is_none());
        assert!(core.get_pending_changes().await.unwrap().is_empty());
        assert!(core.sync_pending_changes().await.unwrap().is_empty());
        assert!(core.get_watch_history(None, None).await.unwrap().is_empty());
        *core.state.matchers.lock() = Arc::new(recognize::build_matchers(&core.state.db));
        assert!(!core.state.matchers.lock().is_empty());
        assert_eq!(
            core.find_show_torrents(1, None, None).await.unwrap_err(),
            "This show is no longer on your list"
        );
        assert_eq!(
            core.library_binding_details("/anime/ep03.mkv".into())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            core.bind_library_path("/anime".into(), 1, None, LibraryBindingScope::Folder)
                .await
                .unwrap_err(),
            "only shows on your list can be linked"
        );
    }

    #[tokio::test]
    async fn failed_token_delete_and_blank_restores_in_memory_session_for_retry() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let user = User {
            id: 7,
            name: "Fixture".into(),
            ..Default::default()
        };
        db.replace_account("test-session", &user).unwrap();
        let core = logout_fixture(db);
        *core.state.user.lock() = Some(user);
        let db = &core.state.db;
        db.0.lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_token_delete BEFORE DELETE ON settings
                 WHEN OLD.key = 'anilist_token'
                 BEGIN SELECT RAISE(ABORT, 'fixture token delete failed'); END;
                 CREATE TEMP TRIGGER fail_token_insert BEFORE INSERT ON settings
                 WHEN NEW.key = 'anilist_token'
                 BEGIN SELECT RAISE(ABORT, 'fixture token blank failed'); END;
                 CREATE TEMP TRIGGER fail_token_update BEFORE UPDATE ON settings
                 WHEN NEW.key = 'anilist_token'
                 BEGIN SELECT RAISE(ABORT, 'fixture token blank failed'); END;",
            )
            .unwrap();

        let error = core.logout().await.unwrap_err();
        assert!(error.contains("fixture token delete failed"), "{error}");
        assert!(core.is_logged_in().await);
        assert_eq!(core.current_user().await.unwrap().unwrap().id, 7);
        assert_eq!(
            db.get_setting("anilist_token").unwrap().as_deref(),
            Some("test-session")
        );
        assert!(db.get_entry(1).unwrap().is_some());
        assert_eq!(core.state.matchers.lock()[0].media_id, 1);

        db.0.lock()
            .execute_batch(
                "DROP TRIGGER fail_token_delete;
                 DROP TRIGGER fail_token_insert;
                 DROP TRIGGER fail_token_update;",
            )
            .unwrap();
        core.logout().await.unwrap();
        assert!(!core.is_logged_in().await);
        assert!(core.current_user().await.unwrap().is_none());
        assert!(db.get_setting("anilist_token").unwrap().is_none());
        assert!(db.get_entry(1).unwrap().is_none());
    }

    #[tokio::test]
    async fn rejected_token_cleanup_handles_database_failures_across_restart() {
        for (blank_blocked, marker_failure) in [
            (false, None),
            (true, None),
            (true, Some("ABORT, 'fixture rejection marker failed'")),
            (true, Some("IGNORE")),
        ] {
            let (core, dir) = open("rejected-token-cleanup");
            let user = User {
                id: 7,
                name: "Fixture".into(),
                ..Default::default()
            };
            let db = &core.state.db;
            db.replace_account("test-session", &user).unwrap();
            db.0.lock()
                .execute_batch(
                    "CREATE TRIGGER refuse_token_delete BEFORE DELETE ON settings
                     WHEN OLD.key = 'anilist_token'
                     BEGIN SELECT RAISE(ABORT, 'fixture delete failed'); END;",
                )
                .unwrap();
            if blank_blocked {
                db.0.lock()
                    .execute_batch(
                        "CREATE TRIGGER refuse_token_blank BEFORE INSERT ON settings
                         WHEN NEW.key = 'anilist_token' AND NEW.value = ''
                         BEGIN SELECT RAISE(ABORT, 'fixture blank failed'); END;",
                    )
                    .unwrap();
            }
            if let Some(failure) = marker_failure {
                db.0.lock()
                    .execute_batch(&format!(
                        "CREATE TRIGGER refuse_token_marker BEFORE INSERT ON settings
                         WHEN NEW.key = 'anilist_token_rejected'
                         BEGIN SELECT RAISE({failure}); END;"
                    ))
                    .unwrap();
            }
            let (api, _) = anilist::mock_api(vec![(
                401,
                serde_json::json!({"errors":[{"message":"Invalid token"}]}),
            )])
            .await;
            *core.state.anilist.lock() = api;
            let result = core.refresh_current_user().await;
            if marker_failure.is_some() {
                assert!(result
                    .unwrap_err()
                    .contains("could not disable the saved token"));
            } else {
                assert!(result.unwrap().is_none());
            }
            assert!(!core.is_logged_in().await);
            assert_eq!(
                db.get_setting(db::TOKEN_KEY).unwrap().as_deref(),
                Some(if blank_blocked { "test-session" } else { "" })
            );
            drop(core);

            let reopen = || {
                Core::open(
                    dir.clone(),
                    tokio::runtime::Handle::current(),
                    Arc::new(TestPlatform),
                )
                .unwrap()
            };
            let reopened = reopen();
            assert_eq!(reopened.is_logged_in().await, marker_failure.is_some());
            let viewer = (
                200,
                serde_json::json!({"data":{"Viewer":{"id":7,"name":"Fixture"}}}),
            );
            let rejected_token_retained = blank_blocked && marker_failure.is_none();
            let (api, _) =
                anilist::mock_api(vec![viewer; 1 + usize::from(rejected_token_retained)]).await;
            *reopened.state.anilist.lock() = api;
            if rejected_token_retained {
                reopened
                    .state
                    .db
                    .0
                    .lock()
                    .execute_batch(
                        "CREATE TRIGGER refuse_marker_removal BEFORE DELETE ON settings
                     WHEN OLD.key = 'anilist_token_rejected' BEGIN SELECT RAISE(IGNORE); END;",
                    )
                    .unwrap();
                assert!(reopened
                    .login_with_token("unsaved-session".into())
                    .await
                    .is_err());
                assert_eq!(reopen().state.db.saved_token().unwrap(), None);
                reopened
                    .state
                    .db
                    .0
                    .lock()
                    .execute_batch("DROP TRIGGER refuse_marker_removal")
                    .unwrap();
            }
            assert_eq!(
                reopened
                    .login_with_token("new-session".into())
                    .await
                    .unwrap()
                    .id,
                7
            );
            drop(reopened);
            assert!(reopen().is_logged_in().await);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_list_owner_preservation_clears_scoped_preferences_on_logout_and_expiry() {
        for expired in [false, true] {
            let (core, dir) = open(&format!("preserve-owner-failure-{expired}"));
            let viewer_a = serde_json::json!({"data":{"Viewer":{"id":71,"name":"Alice"}}});
            let (api, _) = anilist::mock_api(vec![(200, viewer_a)]).await;
            *core.state.anilist.lock() = api;
            assert_eq!(core.login(Some("tok-a".into()), None).await.unwrap().id, 71);
            for (key, val) in [
                ("kurisu.list.q", "alice private query"),
                ("kurisu.list.filter", "PAUSED"),
                ("kurisu.list.synced", "999"),
            ] {
                core.set_workspace_preference(key.into(), Some(val.into()), Some(71))
                    .await
                    .unwrap();
            }
            core.state.db.delete_setting(db::LIST_OWNER_KEY).unwrap();
            core.state
                .db
                .0
                .lock()
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_owner_preserve BEFORE INSERT ON settings
                     WHEN NEW.key = 'native_preference:kurisu.list.owner'
                     BEGIN SELECT RAISE(ABORT, 'fixture owner preserve failed'); END;",
                )
                .unwrap();

            if expired {
                let (api, _) = anilist::mock_api(vec![(
                    401,
                    serde_json::json!({"errors":[{"message":"Invalid token"}]}),
                )])
                .await;
                *core.state.anilist.lock() = api;
                assert!(core.refresh_current_user().await.unwrap().is_none());
            } else {
                let error = core.logout().await.unwrap_err();
                assert!(error.contains("fixture owner preserve failed"), "{error}");
            }
            for key in ["kurisu.list.q", "kurisu.list.filter", "kurisu.list.synced"] {
                assert!(
                    core.get_preference(key.into()).await.unwrap().is_none(),
                    "expired={expired}, key={key}"
                );
            }
            core.state
                .db
                .0
                .lock()
                .execute_batch("DROP TRIGGER fail_owner_preserve")
                .unwrap();
            let viewer_b = serde_json::json!({"data":{"Viewer":{"id":72,"name":"Bob"}}});
            let (api, _) = anilist::mock_api(vec![(200, viewer_b)]).await;
            *core.state.anilist.lock() = api;
            assert_eq!(core.login(Some("tok-b".into()), None).await.unwrap().id, 72);
            assert!(core
                .get_preference("kurisu.list.q".into())
                .await
                .unwrap()
                .is_none());
            drop(core);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn list_preference_owner_survives_sign_out_and_restart_and_blocks_late_writes() {
        for expired in [false, true] {
            let (core, dir) = open(&format!("restart-list-owner-{expired}"));
            let viewer_a = serde_json::json!({"data":{"Viewer":{"id":71,"name":"Alice"}}});
            let (api, _) = anilist::mock_api(vec![(200, viewer_a.clone())]).await;
            *core.state.anilist.lock() = api;
            assert_eq!(core.login(Some("tok-a".into()), None).await.unwrap().id, 71);
            for (key, val) in [
                ("kurisu.list.q", "private search"),
                ("kurisu.list.filter", "DROPPED"),
                ("kurisu.list.synced", "12345"),
            ] {
                core.set_workspace_preference(key.into(), Some(val.into()), Some(71))
                    .await
                    .unwrap();
            }
            core.set_preference("kurisu.list.sort".into(), Some("title".into()))
                .await
                .unwrap();

            if expired {
                let (api, _) = anilist::mock_api(vec![(
                    401,
                    serde_json::json!({"errors":[{"message":"Invalid token"}]}),
                )])
                .await;
                *core.state.anilist.lock() = api;
                assert!(core.refresh_current_user().await.unwrap().is_none());
            } else {
                core.logout().await.unwrap();
            }
            for late_account in [Some(71), None] {
                core.set_workspace_preference(
                    "kurisu.list.q".into(),
                    Some("late signed-out leak".into()),
                    late_account,
                )
                .await
                .unwrap();
            }
            assert_eq!(
                core.get_preference("kurisu.list.q".into())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("private search")
            );
            drop(core);

            let reopened = Core::open(
                dir.clone(),
                tokio::runtime::Handle::current(),
                Arc::new(TestPlatform),
            )
            .unwrap();
            assert_eq!(reopened.saved_account_id().await, Some(71));
            let (api, _) = anilist::mock_api(vec![(200, viewer_a)]).await;
            *reopened.state.anilist.lock() = api;
            assert_eq!(
                reopened
                    .login(Some("tok-a2".into()), None)
                    .await
                    .unwrap()
                    .id,
                71
            );
            assert_eq!(
                reopened
                    .get_preference("kurisu.list.q".into())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("private search")
            );
            reopened.logout().await.unwrap();
            drop(reopened);

            let reopened = Core::open(
                dir.clone(),
                tokio::runtime::Handle::current(),
                Arc::new(TestPlatform),
            )
            .unwrap();
            assert_eq!(reopened.saved_account_id().await, Some(71));
            let viewer_b = serde_json::json!({"data":{"Viewer":{"id":72,"name":"Bob"}}});
            let (api, _) = anilist::mock_api(vec![(200, viewer_b)]).await;
            *reopened.state.anilist.lock() = api;
            assert_eq!(
                reopened.login(Some("tok-b".into()), None).await.unwrap().id,
                72
            );
            for key in ["kurisu.list.q", "kurisu.list.filter", "kurisu.list.synced"] {
                assert!(
                    reopened.get_preference(key.into()).await.unwrap().is_none(),
                    "expired={expired}, key={key}"
                );
            }
            assert_eq!(
                reopened
                    .get_preference("kurisu.list.sort".into())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("title")
            );
            assert_eq!(reopened.saved_account_id().await, Some(72));
            drop(reopened);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn lag_recovery_replays_active_account_expiry() {
        let (api, _) = anilist::mock_api(vec![(
            401,
            serde_json::json!({"errors": [{"message": "Invalid Token"}]}),
        )])
        .await;
        let (core, dir) = open("expired-recovery");
        *core.state.anilist.lock() = api;
        core.state
            .db
            .replace_account(
                "test-session",
                &User {
                    id: 7,
                    name: "Test".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let error = core
            .update_entry(1, Some("PLANNING".into()), None, None, None)
            .await
            .unwrap_err();
        assert!(error.contains("expired"));
        let recovered = core.recovery_events();
        assert!(recovered
            .iter()
            .any(|event| matches!(&event.kind, EventKind::AuthExpired)
                && event.account_id == Some(7)));
        assert!(recovered.iter().all(|event| core.event_is_current(event)));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn prompt(media_id: i64, episode: i64) -> TrackingPrompt {
        TrackingPrompt {
            media_id,
            episode,
            title: "Synthetic show".into(),
            raw_title: format!("Synthetic show - {episode:02}"),
            progress: episode - 1,
        }
    }

    #[tokio::test]
    async fn retained_prompt_rejects_replaced_account_and_advanced_progress() {
        let (core, dir) = open("prompt-origin");
        core.state.db.set_setting("anilist_user_id", "7").unwrap();
        let mut receiver = core.subscribe();
        core.emit(EventKind::TrackingPrompt(prompt(11, 3)));
        let old = receiver.recv().await.unwrap();
        core.state.auth_intent.send_replace(1);
        core.state.db.set_setting("anilist_user_id", "8").unwrap();
        assert!(!core.event_is_current(&old));
        assert!(!core.acknowledge_tracking_prompt(old).await);
        core.emit(EventKind::TrackingPrompt(prompt(11, 3)));
        let current = receiver.recv().await.unwrap();
        assert_eq!(current.generation, 1);
        assert_eq!(current.account_id, Some(8));
        assert!(core.event_is_current(&current));
        core.state
            .db
            .upsert_media(&Media {
                id: 11,
                ..Default::default()
            })
            .unwrap();
        core.state
            .db
            .upsert_entry(&ListEntry {
                media_id: 11,
                status: "CURRENT".into(),
                progress: 3,
                ..Default::default()
            })
            .unwrap();
        assert!(!core.event_is_current(&current));
        core.state
            .db
            .upsert_entry(&ListEntry {
                media_id: 11,
                status: "REPEATING".into(),
                progress: 0,
                ..Default::default()
            })
            .unwrap();
        assert!(!core.event_is_current(&current));
        assert!(!core.acknowledge_tracking_prompt(current).await);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn prompt_during_pending_read(status: u16) {
        use std::time::Duration;

        let body = if status == 200 {
            serde_json::json!({"data":{"SaveMediaListEntry":{
                "mediaId": 11,
                "id":1011,"status":"CURRENT","progress":3,"repeat":0,
                "score":null,"updatedAt":123
            }}})
        } else {
            serde_json::json!({"errors":[{"message":"Synthetic rejection","status":status}]})
        };
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (mut api, mut requests) =
            anilist::mock_api_gated(vec![(status, body)], Some(gate.clone())).await;
        api.record_viewer(7);
        let (core, dir) = open(&format!("prompt-pending-{status}"));
        *core.state.anilist.lock() = api;
        core.state
            .db
            .replace_account(
                "test-session",
                &User {
                    id: 7,
                    ..Default::default()
                },
            )
            .unwrap();
        core.state
            .db
            .upsert_media(&Media {
                id: 11,
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        core.state
            .db
            .upsert_entry(&ListEntry {
                id: Some(1011),
                media_id: 11,
                status: "CURRENT".into(),
                progress: 2,
                ..Default::default()
            })
            .unwrap();
        let mut events = core.subscribe();
        core.emit(EventKind::TrackingPrompt(prompt(11, 3)));
        let offered = events.recv().await.unwrap();
        let worker = core.clone();
        let save = tokio::spawn(async move { worker.set_progress(11, 3, Some(2)).await });
        tokio::time::timeout(Duration::from_secs(3), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!save.is_finished());
        assert_eq!(core.local_entries().await.unwrap()[0].progress, 3);
        let file = dir.join("episode03.mkv");
        std::fs::write(&file, []).unwrap();
        core.state.db.set_setting("tracking_auto_ask", "0").unwrap();
        playback::tests::qualified_tick(&core, &file, 11, 3).await;
        assert!(core.state.db.watch_history(7, 10, None).unwrap().is_empty());
        assert!(core.event_is_current(&offered));
        assert_eq!(
            core.recovery_events()
                .iter()
                .filter(|event| { event.prompt_id == offered.prompt_id })
                .count(),
            1
        );
        gate.add_permits(1);
        let result = tokio::time::timeout(Duration::from_secs(3), save)
            .await
            .unwrap()
            .unwrap();
        if status == 400 {
            assert!(result.is_err());
            assert_eq!(core.get_entry(11).await.unwrap().unwrap().progress, 2);
            assert!(core.get_pending_changes().await.unwrap().is_empty());
            assert!(core.event_is_current(&offered));
            assert!(core.state.db.watch_history(7, 10, None).unwrap().is_empty());
            let (mut api, _) = anilist::mock_api(vec![(
                200,
                serde_json::json!({
                    "data":{"SaveMediaListEntry":{
                        "mediaId": 11,
                        "id":1011,"status":"CURRENT","progress":3,"repeat":0,
                        "score":null,"updatedAt":124
                    }}
                }),
            )])
            .await;
            api.record_viewer(7);
            *core.state.anilist.lock() = api;
            assert_eq!(core.set_progress(11, 3, Some(2)).await.unwrap().progress, 3);
            assert!(core.get_pending_changes().await.unwrap().is_empty());
        } else {
            assert_eq!(result.unwrap().progress, 3);
            assert_eq!(
                core.get_pending_changes().await.unwrap().len(),
                usize::from(status == 503)
            );
        }
        playback::tests::qualified_tick(&core, &file, 11, 3).await;
        assert_eq!(core.state.db.watch_history(7, 10, None).unwrap().len(), 1);
        assert!(!core.event_is_current(&offered));
        assert!(!core
            .recovery_events()
            .iter()
            .any(|event| event.prompt_id == offered.prompt_id));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rejected_progress_after_pending_read_keeps_prompt_for_retry() {
        for status in [400, 200, 503] {
            prompt_during_pending_read(status).await;
        }
    }

    #[tokio::test]
    async fn services_cancel_owned_tasks_and_release_start_guard() {
        let (core, dir) = open("cancel");
        let dropped = Arc::new(AtomicUsize::new(0));
        struct Flag(Arc<AtomicUsize>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let marker = dropped.clone();
        let task = core.spawn(async move {
            let _flag = Flag(marker);
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        core.services_started.store(true, Ordering::SeqCst);
        Services {
            tasks: vec![task],
            playback: None,
            started: Some(core.services_started.clone()),
        }
        .shutdown()
        .await;
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!core.services_started.load(Ordering::SeqCst));
        let running = core.start_services();
        let duplicate = core.start_services();
        assert!(duplicate.tasks.is_empty());
        drop(duplicate);
        running.shutdown().await;
        assert!(!core.services_started.load(Ordering::SeqCst));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sort_preferences_roll_back_when_either_write_is_ignored() {
        let (core, dir) = open("sort-preferences-ignored-write");
        core.set_list_sort_preferences("title", false).unwrap();
        for key in ["sort", "dir"] {
            core.state
                .db
                .0
                .lock()
                .execute_batch(&format!(
                    "CREATE TRIGGER ignore_sort_write BEFORE INSERT ON settings
                     WHEN NEW.key = 'native_preference:kurisu.list.{key}'
                     BEGIN SELECT RAISE(IGNORE); END;"
                ))
                .unwrap();
            let result = core.set_list_sort_preferences("score", true);
            assert_eq!(
                core.get_list_sort_preferences(),
                [Ok(Some("title".into())), Ok(Some("asc".into()))]
            );
            assert!(result.is_err());
            core.state
                .db
                .0
                .lock()
                .execute_batch("DROP TRIGGER ignore_sort_write")
                .unwrap();
        }
        core.set_list_sort_preferences("score", true).unwrap();
        drop(core);
        let db = Db::open(&dir.join("kurisu.db")).unwrap();
        let [sort, direction] = db.get_list_sort_preferences();
        assert_eq!(sort.unwrap().as_deref(), Some("score"));
        assert_eq!(direction.unwrap().as_deref(), Some("desc"));
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn wait_for_remote_settlement_observes_superseded_background_flush_without_events() {
        use serde_json::json;
        use std::task::{Context, Waker};
        use std::time::Duration;

        let db = Db::open(Path::new(":memory:")).unwrap();
        let user = User {
            id: 7,
            name: "Fixture".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        };
        db.replace_account("fixture-token", &user).unwrap();
        let core = logout_fixture(db);
        core.state
            .db
            .upsert_entry(&ListEntry {
                id: Some(22),
                media_id: 1,
                status: "CURRENT".into(),
                progress: 3,
                score: Some(0.0),
                repeat: 0,
                updated_at: Some(100),
                media: None,
                queued_creation: None,
            })
            .unwrap();
        *core.state.user.lock() = Some(user);

        let (_, pending, _) = sync_queue::stage(
            core.state(),
            1,
            sync_queue::Patch {
                progress: Some(8),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        core.state.db.put_pending(7, &pending).unwrap();

        let preflight = json!({
            "data": {
                "Media": {
                    "id": 1,
                    "episodes": 12,
                    "mediaListEntry": {
                        "id": 22,
                        "mediaId": 1,
                        "status": "CURRENT",
                        "progress": 3,
                        "score": 0.0,
                        "repeat": 0,
                        "updatedAt": 100
                    }
                }
            }
        });
        let saved = json!({
            "data": {
                "SaveMediaListEntry": {
                    "id": 22,
                    "mediaId": 1,
                    "status": "CURRENT",
                    "progress": 8,
                    "score": 0.0,
                    "repeat": 0,
                    "updatedAt": 200
                }
            }
        });
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (mut api, mut requests) =
            anilist::mock_api_gated(vec![(200, preflight), (200, saved)], Some(gate.clone())).await;
        api.set_token(Some("fixture-token".into()));
        api.record_viewer(7);
        *core.state.anilist.lock() = api;

        let flush_core = core.clone();
        let flush =
            tokio::spawn(async move { sync_queue::flush_background(flush_core.state()).await });

        let first = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first["query"].as_str().unwrap().contains("mediaListEntry"));
        gate.add_permits(1);

        let second = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(second["query"]
            .as_str()
            .unwrap()
            .contains("SaveMediaListEntry"));

        let mut events = core.subscribe();
        core.cancel_login();
        let restored_gen = core.generation();
        assert!(core.remote_write_active());
        assert_eq!(core.current_user().await.unwrap().unwrap().id, 7);
        assert_eq!(
            core.get_pending_changes_for(restored_gen, 7)
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        let pre_settlement = core.local_entries().await.unwrap();
        assert_eq!(pre_settlement[0].updated_at, Some(100));

        let mut settlement = Box::pin(core.wait_for_remote_settlement(restored_gen));
        assert!(settlement
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());

        gate.add_permits(1);
        assert!(tokio::time::timeout(Duration::from_secs(2), settlement)
            .await
            .unwrap());
        assert!(!core.remote_write_active());
        assert!(core
            .get_pending_changes_for(restored_gen, 7)
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        let entries = core.local_entries().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, Some(22));
        assert_eq!(entries[0].progress, 8);
        assert_eq!(entries[0].updated_at, Some(200));

        assert!(tokio::time::timeout(Duration::from_secs(2), flush)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn update_failed_clear_and_take_consume_recovery_and_marker_only_when_present() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        const CHILD: &str = "KURISU_TEST_UPDATE_FAILED_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let exe = std::env::current_exe().unwrap();
            let dir = TempDir(std::env::temp_dir().join(format!(
                "kurisu-update-failed-child-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
            std::fs::create_dir(&dir.0).unwrap();
            let child = dir.0.join(exe.file_name().unwrap());
            std::fs::copy(&exe, &child).unwrap();
            let output = tokio::task::spawn_blocking(move || {
                let mut command = std::process::Command::new(&child);
                command
                    .args([
                        "--exact",
                        "core_tests::update_failed_clear_and_take_consume_recovery_and_marker_only_when_present",
                        "--nocapture",
                    ])
                    .env(CHILD, "1");
                updater::output_copied_test_exe(&mut command)
            })
            .await
            .unwrap();
            drop(dir);
            let output = output.unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        updater::init_install_path().unwrap();
        let install_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let marker = install_dir.join(updater::FAILED_MARKER);
        std::fs::write(&marker, b"failed").unwrap();
        assert!(updater::sweep_install_dir());

        let _data_cleanup;
        let (core, data_dir) = open("update-failed-lifecycle");
        _data_cleanup = TempDir(data_dir);
        assert!(core.pending_update_failed().is_none());
        core.clear_update_failed();
        assert!(core.take_update_failed().await.is_none());
        assert!(marker.exists());

        *core.failed_update.lock() = Some(updater::FAILED_MESSAGE.to_string());
        assert_eq!(
            core.pending_update_failed().as_deref(),
            Some(updater::FAILED_MESSAGE)
        );
        assert!(core.recovery_events().iter().any(|event| matches!(
            &event.kind,
            EventKind::UpdateFailed(message) if message == updater::FAILED_MESSAGE
        )));

        core.clear_update_failed();
        assert!(core.pending_update_failed().is_none());
        assert!(!core
            .recovery_events()
            .iter()
            .any(|event| matches!(event.kind, EventKind::UpdateFailed(_))));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "clear_update_failed did not remove the failure marker"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        std::fs::write(&marker, b"failed-again").unwrap();
        assert!(updater::sweep_install_dir());
        *core.failed_update.lock() = Some(updater::FAILED_MESSAGE.to_string());
        assert_eq!(
            core.take_update_failed().await.as_deref(),
            Some(updater::FAILED_MESSAGE)
        );
        assert!(core.pending_update_failed().is_none());
        assert!(!core
            .recovery_events()
            .iter()
            .any(|event| matches!(event.kind, EventKind::UpdateFailed(_))));
        assert!(!marker.exists());
    }
}
