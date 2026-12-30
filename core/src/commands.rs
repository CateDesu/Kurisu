use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::OwnedMutexGuard;

use crate::anilist::{self, AniList};
use crate::db::{CatalogRead, CatalogUpdate, Db, TOKEN_KEY, TOKEN_REJECTED_KEY};
use crate::library;
use crate::models::{
    AiringItem, EntryDetails, FuzzyDate, LibraryScan, ListEntry, ListStatus, Media, MediaDetail,
    NotificationPage, SearchPage, ShowTorrents, TorrentFetch, TorrentItem, User, UserStats,
};
use crate::recognize;
use crate::rss;

const CLIENT_ID_KEY: &str = "anilist_client_id";
const REDIRECT_URI_KEY: &str = "anilist_redirect_uri";
const USERNAME_KEY: &str = "anilist_username";
const USER_ID_KEY: &str = "anilist_user_id";
const PROFILE_KEY: &str = "anilist_profile";

const DEFAULT_CLIENT_ID: &str = "45266";
static NEXT_PROMPT_ID: AtomicU64 = AtomicU64::new(1);
/// Must exactly match the redirect URI registered with AniList.
const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:39417/";

pub struct AppState {
    pub anilist: Mutex<AniList>,
    pub db: std::sync::Arc<Db>,
    pub user: Mutex<Option<User>>,
    pub auth_intent: tokio::sync::watch::Sender<u64>,
    /// Protect local entry and account transitions. Never hold during network I/O.
    pub entry_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serialize remote mutations, snapshots and account replacement.
    pub remote_lock: Arc<tokio::sync::Mutex<()>>,
    /// Refresh after list changes that affect recognition.
    pub(crate) matchers: Mutex<Arc<Vec<recognize::Matcher>>>,
    pub library_cache: Arc<Mutex<library::ScanCache>>,
    pub events: tokio::sync::broadcast::Sender<crate::Event>,
    pub last_auth_expired: Mutex<Option<crate::Event>>,
    pub last_now_playing: Mutex<Option<crate::Event>>,
    pub(crate) last_tracking_prompt: Mutex<Option<RetainedTrackingPrompt>>,
    pub(crate) staged_progress: Mutex<Option<(i64, i64)>>,
}

pub(crate) struct RetainedTrackingPrompt {
    event: crate::Event,
    entry_identity: Option<crate::EntryIdentity>,
    watched: Option<crate::playback::PromptWatch>,
}

fn same_tracking_prompt(a: &crate::Event, b: &crate::Event) -> bool {
    if a.generation != b.generation
        || a.account_id != b.account_id
        || a.prompt_id.is_none()
        || a.prompt_id != b.prompt_id
    {
        return false;
    }
    match (&a.kind, &b.kind) {
        (crate::EventKind::TrackingPrompt(a), crate::EventKind::TrackingPrompt(b))
        | (crate::EventKind::TrackingAsk(a), crate::EventKind::TrackingAsk(b)) => a == b,
        _ => false,
    }
}

impl AppState {
    pub(crate) fn cached_score_format(&self) -> Result<Option<String>, String> {
        Ok(self
            .db
            .cached_user()
            .map_err(|e| e.to_string())?
            .and_then(|user| user.score_format))
    }

    pub(crate) fn origin(&self) -> crate::EventOrigin {
        crate::EventOrigin {
            generation: *self.auth_intent.borrow(),
            account_id: crate::sync_queue::account_id(&self.db),
        }
    }

    pub(crate) fn origin_is_current(&self, origin: crate::EventOrigin) -> bool {
        self.origin() == origin
    }

    fn send_event(
        &self,
        origin: crate::EventOrigin,
        kind: crate::EventKind,
        watched: Option<crate::playback::PromptWatch>,
    ) {
        let prompt_id = matches!(
            &kind,
            crate::EventKind::TrackingPrompt(_) | crate::EventKind::TrackingAsk(_)
        )
        .then(|| NEXT_PROMPT_ID.fetch_add(1, Ordering::Relaxed));
        let event = crate::Event {
            generation: origin.generation,
            account_id: if kind.is_global() {
                None
            } else {
                origin.account_id
            },
            prompt_id,
            kind,
        };
        match &event.kind {
            crate::EventKind::AuthExpired => {
                *self.last_auth_expired.lock() = Some(event.clone());
            }
            crate::EventKind::NowPlaying(now) => {
                if !now.active {
                    self.clear_tracking_prompt_from(origin);
                }
                *self.last_now_playing.lock() = Some(event.clone());
            }
            crate::EventKind::TrackingPrompt(prompt) | crate::EventKind::TrackingAsk(prompt) => {
                let Ok(entry) = self.db.get_entry(prompt.media_id) else {
                    return;
                };
                let mut retained = self.last_tracking_prompt.lock();
                if !self.origin_is_current(origin) {
                    return;
                }
                *retained = Some(RetainedTrackingPrompt {
                    event: event.clone(),
                    entry_identity: entry.as_ref().map(ListEntry::identity),
                    watched,
                });
            }
            _ => {}
        }
        let _ = self.events.send(event);
    }

    pub(crate) fn emit_from(&self, origin: crate::EventOrigin, kind: crate::EventKind) {
        if kind.is_global() || self.origin_is_current(origin) {
            self.send_event(origin, kind, None);
        }
    }

    pub(crate) fn emit_tracking_offer(
        &self,
        origin: crate::EventOrigin,
        kind: crate::EventKind,
        watched: crate::playback::PromptWatch,
    ) {
        if self.origin_is_current(origin) {
            self.send_event(origin, kind, Some(watched));
        }
    }

    pub(crate) fn event_is_current(&self, event: &crate::Event) -> bool {
        if event.kind.is_global() {
            return true;
        }
        if matches!(&event.kind, crate::EventKind::AuthExpired) {
            return self.origin().generation == event.generation
                && !self.anilist.lock().has_token()
                && self.last_auth_expired.lock().as_ref().is_some_and(|last| {
                    last.generation == event.generation && last.account_id == event.account_id
                });
        }
        if matches!(
            &event.kind,
            crate::EventKind::TrackingPrompt(_) | crate::EventKind::TrackingAsk(_)
        ) {
            return self
                .retained_tracking_prompt()
                .as_ref()
                .is_some_and(|retained| same_tracking_prompt(retained, event));
        }
        let current = self.origin();
        current.generation == event.generation && current.account_id == event.account_id
    }

    pub(crate) fn clear_tracking_prompt_from(&self, origin: crate::EventOrigin) {
        let mut retained = self.last_tracking_prompt.lock();
        if retained.as_ref().is_some_and(|retained| {
            let event = &retained.event;
            event.generation == origin.generation && event.account_id == origin.account_id
        }) {
            retained.take();
        }
    }

    fn clear_tracking_prompt_if_advanced(&self, origin: crate::EventOrigin, entry: &ListEntry) {
        let mut retained = self.last_tracking_prompt.lock();
        if retained.as_ref().is_some_and(|retained| {
            let event = &retained.event;
            match &event.kind {
                crate::EventKind::TrackingPrompt(prompt)
                | crate::EventKind::TrackingAsk(prompt) => {
                    event.generation == origin.generation
                        && event.account_id == origin.account_id
                        && prompt.media_id == entry.media_id
                        && entry.progress >= prompt.episode
                }
                _ => false,
            }
        }) {
            retained.take();
        }
    }

    pub(crate) fn clear_tracking_prompt_for_media(
        &self,
        origin: crate::EventOrigin,
        media_id: i64,
    ) {
        let mut retained = self.last_tracking_prompt.lock();
        if retained.as_ref().is_some_and(|retained| {
            let event = &retained.event;
            match &event.kind {
                crate::EventKind::TrackingPrompt(prompt)
                | crate::EventKind::TrackingAsk(prompt) => {
                    event.generation == origin.generation
                        && event.account_id == origin.account_id
                        && prompt.media_id == media_id
                }
                _ => false,
            }
        }) {
            retained.take();
        }
    }

    pub(crate) fn retained_tracking_prompt(&self) -> Option<crate::Event> {
        let retained = self.last_tracking_prompt.lock().as_ref()?.event.clone();
        let origin = self.origin();
        let prompt = match &retained.kind {
            crate::EventKind::TrackingPrompt(prompt) | crate::EventKind::TrackingAsk(prompt) => {
                prompt
            }
            _ => return None,
        };
        let obsolete = retained.generation != origin.generation
            || retained.account_id != origin.account_id
            || self
                .db
                .unqueued_progress(prompt.media_id, origin.account_id)
                .ok()
                .flatten()
                .is_some_and(|progress| progress >= prompt.episode);
        if obsolete {
            let mut current = self.last_tracking_prompt.lock();
            if current
                .as_ref()
                .is_some_and(|current| same_tracking_prompt(&current.event, &retained))
            {
                current.take();
            }
            None
        } else {
            Some(retained)
        }
    }

    pub(crate) async fn acknowledge_tracking_prompt(&self, event: crate::Event) -> bool {
        let _guard = self.entry_lock.lock().await;
        if !self
            .retained_tracking_prompt()
            .as_ref()
            .is_some_and(|retained| same_tracking_prompt(retained, &event))
        {
            return false;
        }
        self.take_tracking_prompt(&event)
    }

    fn take_tracking_prompt(&self, event: &crate::Event) -> bool {
        let mut retained = self.last_tracking_prompt.lock();
        if retained
            .as_ref()
            .is_some_and(|current| same_tracking_prompt(&current.event, event))
        {
            retained.take();
            true
        } else {
            false
        }
    }

    pub fn emit(&self, kind: crate::EventKind) {
        self.emit_from(self.origin(), kind);
    }

    /// Caller serializes list writes with entry_lock.
    pub fn refresh_matchers(&self) {
        if !self.anilist.lock().has_token() {
            return;
        }
        let previous = self.matchers.lock().clone();
        let matchers = recognize::refresh_matchers(&self.db, &previous, None);
        *self.matchers.lock() = matchers;
    }

    fn invalidate_matchers(&self) {
        let matchers = recognize::build_matchers(&self.db);
        *self.matchers.lock() = Arc::new(matchers);
    }

    fn clear_session(&self) {
        // Playback samples recognition before it takes the entry lock.
        *self.matchers.lock() = Arc::new(Vec::new());
        self.anilist.lock().set_token(None);
        *self.user.lock() = None;
    }

    fn restore_session(&self, token: Option<String>, user: Option<User>) {
        if let Some(token) = token {
            self.anilist.lock().set_token(Some(token));
            *self.user.lock() = user;
            self.refresh_matchers();
        }
    }

    fn cache_media_batch(&self, read: &CatalogRead, media: &mut Vec<Media>) {
        let removed = read.removed_media();
        media.retain(|item| !removed.contains(&item.id));
        read.preserve_newer(&self.db, media.iter_mut());
        if self.db.upsert_media_batch(media).is_ok() {
            read.record_write(
                &self.db,
                CatalogUpdate::Metadata,
                media.iter().map(|item| item.id),
            );
        }
        self.refresh_media_matchers(&media.iter().map(|item| item.id).collect::<Vec<_>>());
    }

    fn refresh_media_matchers(&self, ids: &[i64]) {
        if !self.anilist.lock().has_token() {
            return;
        }
        let previous = self.matchers.lock().clone();
        let matchers = recognize::refresh_matchers(&self.db, &previous, Some(ids));
        *self.matchers.lock() = matchers;
    }

    pub(crate) fn begin_auth_intent(&self) -> u64 {
        let mut intent = 0;
        self.auth_intent.send_modify(|current| {
            *current = current.wrapping_add(1);
            intent = *current;
        });
        self.last_tracking_prompt.lock().take();
        intent
    }

    pub(crate) fn cancel_login(&self) {
        self.begin_auth_intent();
    }

    fn check_auth_intent(&self, intent: u64) -> Result<(), String> {
        self.auth_intent_guard(intent).map(drop)
    }

    pub(crate) fn auth_intent_guard(
        &self,
        generation: u64,
    ) -> Result<tokio::sync::watch::Ref<'_, u64>, String> {
        let intent = self.auth_intent.borrow();
        if *intent != generation {
            return Err(AUTH_REPLACED.into());
        }
        Ok(intent)
    }

    async fn auth_intent_changed(&self, intent: u64) {
        let mut changes = self.auth_intent.subscribe();
        let _ = changes.wait_for(|current| *current != intent).await;
    }
}

const SESSION_EXPIRED: &str = "Your AniList session expired or was revoked. Please sign in again.";
const AUTH_REPLACED: &str = "A newer sign-in or sign-out replaced this attempt.";

fn check_write_session(state: &AppState, expected_token: &Option<String>) -> Result<(), String> {
    if state.anilist.lock().token() != *expected_token {
        return Err("Your AniList account changed. Try again.".into());
    }
    Ok(())
}

fn entry_account(state: &AppState, origin: crate::EventOrigin) -> Result<i64, String> {
    origin
        .account_id
        .or_else(|| {
            let verified = state.anilist.lock().verified_account()?;
            let owners = state
                .db
                .get_settings_batch(&[USER_ID_KEY, crate::db::LIST_OWNER_KEY])
                .ok()?;
            owners
                .values()
                .all(|owner| owner.parse::<i64>() == Ok(verified))
                .then_some(verified)
        })
        .filter(|id| anilist::valid_account_id(*id))
        .ok_or_else(|| "Reconnect to AniList to verify your account.".into())
}

fn require_write_session(state: &AppState, expected_token: &Option<String>) -> Result<(), String> {
    if expected_token.is_none() {
        return Err("not authenticated".into());
    }
    check_write_session(state, expected_token)
}

pub(crate) fn check_write_origin(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
) -> Result<(), String> {
    require_write_session(state, token)?;
    if !state.origin_is_current(origin) {
        return Err(AUTH_REPLACED.into());
    }
    Ok(())
}

pub(crate) fn write_origin_guard<'a>(
    state: &'a AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
) -> Result<tokio::sync::watch::Ref<'a, u64>, String> {
    let intent = state.auth_intent_guard(origin.generation)?;
    require_write_session(state, token)?;
    if crate::sync_queue::account_id(&state.db) != origin.account_id {
        return Err(AUTH_REPLACED.into());
    }
    Ok(intent)
}

pub(crate) fn write_session_account_matches(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
) -> bool {
    require_write_session(state, token).is_ok()
        && crate::sync_queue::account_id(&state.db) == origin.account_id
}

fn signed_out_origin_guard(
    state: &AppState,
    origin: crate::EventOrigin,
) -> Result<tokio::sync::watch::Ref<'_, u64>, String> {
    let intent = state.auth_intent_guard(origin.generation)?;
    check_write_session(state, &None)?;
    if crate::sync_queue::account_id(&state.db) != origin.account_id {
        return Err(AUTH_REPLACED.into());
    }
    Ok(intent)
}

fn clear_rejected_session_after<T>(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    settle: impl FnOnce() -> T,
) -> Option<(T, WriteAuthFailure)> {
    let intent = state.auth_intent.borrow();
    if *intent != origin.generation
        || crate::sync_queue::account_id(&state.db) != origin.account_id
        || require_write_session(state, token).is_err()
    {
        return None;
    }
    let failure = match remove_saved_token(&state.db) {
        Ok(warning) => {
            if let Some(warning) = warning {
                log::warn!("failed to scrub rejected token: {warning}");
            }
            WriteAuthFailure::Expired
        }
        Err(error) => {
            log::warn!("failed to remove rejected token: {error}");
            match state.db.durable_write(|tx| {
                let written = tx.execute(
                    "INSERT OR REPLACE INTO settings (key,value) VALUES (?,'1')",
                    [TOKEN_REJECTED_KEY],
                )?;
                anyhow::ensure!(written == 1, "token rejection marker was not written");
                Ok(())
            }) {
                Ok(()) => WriteAuthFailure::Expired,
                Err(error) => {
                    log::error!("failed to record rejected token: {error}");
                    WriteAuthFailure::PersistenceFailed
                }
            }
        }
    };
    state.clear_session();
    let settled = settle();
    if let Err(e) = state.db.preserve_list_owner() {
        log::warn!("failed to preserve list owner of the rejected session: {e}");
        for key in crate::db::SCOPED_LIST_PREFERENCE_KEYS {
            if let Err(del_err) = state.db.delete_setting(key) {
                log::warn!("failed to clear unowned list preference {key}: {del_err}");
            }
        }
    }
    if let Err(e) = state.db.delete_setting(USERNAME_KEY) {
        log::warn!("failed to drop rejected username from db: {e}");
    }
    if let Err(e) = state.db.delete_setting(USER_ID_KEY) {
        log::warn!("failed to drop rejected user ID from db: {e}");
    }
    if let Err(e) = state.db.delete_setting(PROFILE_KEY) {
        log::warn!("failed to drop rejected profile from db: {e}");
    }
    if let Err(e) = state.db.clear_entries() {
        log::warn!("failed to clear the cached list of the rejected session: {e}");
    }
    state.send_event(origin, crate::EventKind::AuthExpired, None);
    drop(intent);
    state.clear_tracking_prompt_from(origin);
    Some((settled, failure))
}

#[derive(Debug, Clone, Copy)]
enum WriteAuthFailure {
    Expired,
    PersistenceFailed,
    Replaced,
}

impl WriteAuthFailure {
    fn message(self) -> &'static str {
        match self {
            Self::Expired => SESSION_EXPIRED,
            Self::PersistenceFailed => concat!(
                "Your AniList session expired. Kurisu could not disable the saved token. ",
                "It may be loaded again after a restart. Please sign in again."
            ),
            Self::Replaced => AUTH_REPLACED,
        }
    }
}

/// Caller holds remote_lock and entry_lock when handling an auth rejection.
fn reject_write_session(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
) -> WriteAuthFailure {
    clear_rejected_session_after(state, origin, token, || {})
        .map_or(WriteAuthFailure::Replaced, |(_, failure)| failure)
}

pub(crate) fn write_err(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    e: &anyhow::Error,
) -> String {
    if anilist::is_auth_rejection(e) {
        reject_write_session(state, origin, token).message().into()
    } else {
        e.to_string()
    }
}

/// Caller holds remote_lock and entry_lock.
pub(crate) fn settle_write_error<T>(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    error: &anyhow::Error,
    settle: impl FnOnce(&str) -> Result<T, String>,
) -> Result<(T, String), String> {
    if anilist::is_auth_rejection(error) {
        let (settled, failure) =
            clear_rejected_session_after(state, origin, token, || settle(SESSION_EXPIRED))
                .ok_or(AUTH_REPLACED)?;
        return Ok((settled?, failure.message().into()));
    }
    let _intent = write_origin_guard(state, origin, token)?;
    let message = error.to_string();
    Ok((settle(&message)?, message))
}

/// auto_ask and discord_enabled work independently of the tracking mode.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TrackingConfig {
    pub mode: String, // off, prompt or auto
    pub prompt_seconds: u64,
    pub auto_percent: u64,
    pub auto_ask: bool,
    /// Empty uses the default MPV socket paths.
    pub mpv_ipc_socket: String,
    pub discord_enabled: bool,
}

impl Default for TrackingConfig {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            prompt_seconds: 120,
            auto_percent: 80,
            auto_ask: true,
            mpv_ipc_socket: String::new(),
            discord_enabled: true,
        }
    }
}

const TRACKING_MODE_KEY: &str = "tracking_mode";
const TRACKING_PROMPT_KEY: &str = "tracking_prompt_seconds";
const TRACKING_AUTO_KEY: &str = "tracking_auto_percent";
const TRACKING_AUTO_ASK_KEY: &str = "tracking_auto_ask";
const TRACKING_MPV_SOCKET_KEY: &str = "tracking_mpv_socket";
const TRACKING_DISCORD_KEY: &str = "tracking_discord";

impl TrackingConfig {
    /// Compatibility fallback. Decision-making callers should use try_load.
    pub fn load(db: &Db) -> Self {
        Self::try_load(db).unwrap_or_else(|error| {
            log::warn!("tracking config read failed, using defaults: {error}");
            Self::default()
        })
    }

    pub fn try_load(db: &Db) -> Result<Self, String> {
        let kv = db
            .get_settings_batch(&[
                TRACKING_MODE_KEY,
                TRACKING_PROMPT_KEY,
                TRACKING_AUTO_KEY,
                TRACKING_AUTO_ASK_KEY,
                TRACKING_MPV_SOCKET_KEY,
                TRACKING_DISCORD_KEY,
            ])
            .map_err(|error| error.to_string())?;
        let mode = kv
            .get(TRACKING_MODE_KEY)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "off".to_string());
        let prompt_seconds = kv
            .get(TRACKING_PROMPT_KEY)
            .and_then(|s| s.parse().ok())
            .filter(|&s: &u64| s > 0)
            .unwrap_or(120);
        let auto_percent = kv
            .get(TRACKING_AUTO_KEY)
            .and_then(|s| s.parse().ok())
            .filter(|&p: &u64| (1..=100).contains(&p))
            .unwrap_or(80);
        let auto_ask = kv
            .get(TRACKING_AUTO_ASK_KEY)
            .map(|s| s != "0")
            .unwrap_or(true);
        let mpv_ipc_socket = kv.get(TRACKING_MPV_SOCKET_KEY).cloned().unwrap_or_default();
        let discord_enabled = kv
            .get(TRACKING_DISCORD_KEY)
            .map(|s| s != "0")
            .unwrap_or(true);
        Ok(Self {
            mode,
            prompt_seconds,
            auto_percent,
            auto_ask,
            mpv_ipc_socket,
            discord_enabled,
        })
    }

    pub fn save(&self, db: &Db) -> Result<(), String> {
        db.set_settings(&[
            (TRACKING_MODE_KEY, &self.mode),
            (TRACKING_PROMPT_KEY, &self.prompt_seconds.to_string()),
            (TRACKING_AUTO_KEY, &self.auto_percent.to_string()),
            (TRACKING_AUTO_ASK_KEY, if self.auto_ask { "1" } else { "0" }),
            (TRACKING_MPV_SOCKET_KEY, self.mpv_ipc_socket.trim()),
            (
                TRACKING_DISCORD_KEY,
                if self.discord_enabled { "1" } else { "0" },
            ),
        ])
        .map_err(|e| e.to_string())
    }
}

pub fn get_tracking_config(state: &AppState) -> TrackingConfig {
    TrackingConfig::load(&state.db)
}

pub fn try_get_tracking_config(state: &AppState) -> Result<TrackingConfig, String> {
    TrackingConfig::try_load(&state.db)
}

pub fn set_tracking_config(
    mode: String,
    prompt_seconds: u64,
    auto_percent: u64,
    auto_ask: bool,
    mpv_ipc_socket: String,
    discord_enabled: bool,
    state: &AppState,
) -> Result<TrackingConfig, String> {
    let normalized_mode = match mode.as_str() {
        "prompt" | "auto" => mode,
        _ => "off".to_string(),
    };
    let mpv_ipc_socket = mpv_ipc_socket.trim().chars().take(512).collect::<String>();
    let cfg = TrackingConfig {
        mode: normalized_mode,
        prompt_seconds: prompt_seconds.clamp(1, 3_600),
        auto_percent: auto_percent.clamp(1, 100),
        auto_ask,
        mpv_ipc_socket,
        discord_enabled,
    };
    cfg.save(&state.db)?;
    Ok(cfg)
}

pub fn is_logged_in(state: &AppState) -> bool {
    state.anilist.lock().has_token()
}

/// Keep credentials out of generic settings access.
const APP_SETTING_KEYS: &[&str] = &["close_to_tray", "auto_update"];

fn check_app_setting_key(key: &str) -> Result<(), String> {
    if APP_SETTING_KEYS.contains(&key) {
        Ok(())
    } else {
        Err(format!("not a UI setting key: {key}"))
    }
}

pub fn get_app_setting(key: String, state: &AppState) -> Result<Option<String>, String> {
    read_app_setting(&state.db, &key)
}

fn read_app_setting(db: &Db, key: &str) -> Result<Option<String>, String> {
    check_app_setting_key(key)?;
    db.get_setting(key).map_err(|e| e.to_string())
}

pub fn set_app_setting(key: String, value: String, state: &AppState) -> Result<(), String> {
    check_app_setting_key(&key)?;
    state
        .db
        .set_setting(&key, &value)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
pub async fn login_with_token(
    token: String,
    state: &AppState,
    last_account: Option<i64>,
) -> Result<User, String> {
    let intent = state.begin_auth_intent();
    login_with_token_inner(token, state, intent, last_account).await
}

pub(crate) async fn login_with_token_inner(
    token: String,
    state: &AppState,
    intent: u64,
    last_account: Option<i64>,
) -> Result<User, String> {
    state.check_auth_intent(intent)?;
    // Keep the current token until the replacement passes verification.
    let mut probe = state.anilist.lock().clone();
    probe.set_token(Some(token.clone()));
    let user = tokio::select! {
        result = probe.viewer() => result.map_err(|e| e.to_string())?,
        _ = state.auth_intent_changed(intent) => return Err(AUTH_REPLACED.into()),
    };
    let _remote = state.remote_lock.lock().await;
    let _write = state.entry_lock.lock().await;
    let current_intent = state.auth_intent.borrow();
    if *current_intent != intent {
        return Err(AUTH_REPLACED.into());
    }
    let session_changed = state.anilist.lock().token().as_ref() != Some(&token);
    if session_changed {
        *state.matchers.lock() = Arc::new(Vec::new());
    }
    let switching = saved_api_account_id(state) != Some(user.id);
    if switching && !session_changed {
        *state.matchers.lock() = Arc::new(Vec::new());
    }
    let account_changed =
        match state
            .db
            .replace_account_with_last_account(&token, &user, last_account)
        {
            Ok(changed) => changed,
            Err(e) => {
                if switching || session_changed {
                    state.refresh_matchers();
                }
                return Err(e.to_string());
            }
        };
    if account_changed || session_changed {
        state.invalidate_matchers();
    }
    *state.user.lock() = Some(user.clone());
    let mut al = state.anilist.lock();
    al.set_token(Some(token));
    al.record_viewer(user.id);
    Ok(user)
}

pub async fn login_oauth(
    platform: &dyn crate::Platform,
    state: &AppState,
    intent: u64,
    last_account: Option<i64>,
) -> Result<User, String> {
    state.check_auth_intent(intent)?;
    let client_id = state
        .db
        .get_setting(CLIENT_ID_KEY)
        .map_err(|e| e.to_string())?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());
    let redirect_uri = state
        .db
        .get_setting(REDIRECT_URI_KEY)
        .map_err(|e| e.to_string())?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_REDIRECT_URI.to_string());
    if client_id != DEFAULT_CLIENT_ID || redirect_uri != DEFAULT_REDIRECT_URI {
        return Err("Browser sign-in requires Kurisu's registered AniList client. Use an access token for a custom client.".into());
    }
    let (oauth_state, _, rx) = start_oauth_callback(state, intent, anilist::OAUTH_PORT).await?;
    let url = anilist::authorize_url(&client_id, &redirect_uri, &oauth_state);
    platform.open_url(&url)?;
    finish_oauth_login(state, intent, rx, last_account).await
}

async fn finish_oauth_login(
    state: &AppState,
    intent: u64,
    receiver: anilist::OAuthReceiver,
    last_account: Option<i64>,
) -> Result<User, String> {
    let code = wait_for_oauth_code(state, intent, receiver).await?;
    let api = state.anilist.lock().clone();
    let token = tokio::select! {
        result = api.exchange_code(&code) => result.map_err(|e| e.to_string())?,
        _ = state.auth_intent_changed(intent) => return Err(AUTH_REPLACED.into()),
    };
    login_with_token_inner(token, state, intent, last_account).await
}

async fn start_oauth_callback(
    state: &AppState,
    intent: u64,
    port: u16,
) -> Result<(String, u16, anilist::OAuthReceiver), String> {
    for attempt in 0..20 {
        state.check_auth_intent(intent)?;
        match anilist::start_callback_server_on(port) {
            Ok(listener) => return Ok(listener),
            Err(error)
                if attempt < 19
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse) =>
            {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                    _ = state.auth_intent_changed(intent) => return Err(AUTH_REPLACED.into()),
                }
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    unreachable!()
}

async fn wait_for_oauth_code(
    state: &AppState,
    intent: u64,
    receiver: anilist::OAuthReceiver,
) -> Result<String, String> {
    state.check_auth_intent(intent)?;
    let code = tokio::select! {
        result = tokio::time::timeout(std::time::Duration::from_secs(300), receiver) => result
            .map_err(|_| "Timed out waiting for AniList to redirect.".to_string())?
            .map_err(|_| "OAuth callback channel closed.".to_string())?,
        _ = state.auth_intent_changed(intent) => Err(AUTH_REPLACED.into()),
    }?;
    state.check_auth_intent(intent)?;
    Ok(code)
}

// Admitted writes own their guards even if the caller stops awaiting the result.
async fn persist<T: Send + 'static>(
    entry: OwnedMutexGuard<()>,
    remote: Option<OwnedMutexGuard<()>>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || {
        let _remote = remote;
        let _entry = entry;
        work()
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn logout(state: &Arc<AppState>) -> Result<(), String> {
    let intent = state.begin_auth_intent();
    logout_inner(state, intent).await
}

async fn logout_inner(state: &Arc<AppState>, intent: u64) -> Result<(), String> {
    let remote = state.remote_lock.clone().lock_owned().await;
    let entry = state.entry_lock.clone().lock_owned().await;
    state.check_auth_intent(intent)?;
    let previous_token = state.anilist.lock().token();
    let previous_user = state.user.lock().clone();
    state.clear_session();
    let state = state.clone();
    persist(entry, Some(remote), move || {
        finish_logout(&state, previous_token, previous_user)
    })
    .await
}

fn remove_saved_token(db: &Db) -> Result<Option<String>, String> {
    let Err(e) = db.scrub_setting(TOKEN_KEY) else {
        return Ok(None);
    };
    if db
        .get_setting(TOKEN_KEY)
        .is_ok_and(|saved| saved.is_none_or(|token| token.is_empty()))
    {
        return Ok(Some(format!(
            "signed out, but the token could not be scrubbed from the local database: {e}"
        )));
    }
    db.durable_write(|tx| {
        let written = tx.execute(
            "INSERT OR REPLACE INTO settings (key,value) VALUES (?, '')",
            [TOKEN_KEY],
        )?;
        anyhow::ensure!(written == 1, "the saved token was not blanked");
        Ok(())
    })
    .map_err(|_| e.to_string())?;
    Ok(Some(e.to_string()))
}

fn finish_logout(
    state: &AppState,
    previous_token: Option<String>,
    previous_user: Option<User>,
) -> Result<(), String> {
    let token_warning = match remove_saved_token(&state.db) {
        Ok(warning) => warning,
        Err(e) if previous_token.is_some() => {
            state.restore_session(previous_token, previous_user);
            return Err(e);
        }
        Err(e) => Some(e),
    };
    let mut cleanup_error = None;
    let mut record = |result: anyhow::Result<()>| {
        if let Err(e) = result {
            if cleanup_error.is_none() {
                cleanup_error = Some(e.to_string());
            }
        }
    };
    if let Err(e) = state.db.preserve_list_owner() {
        record(Err(e));
        for key in crate::db::SCOPED_LIST_PREFERENCE_KEYS {
            record(state.db.delete_setting(key));
        }
    }
    record(state.db.clear_entries());
    record(state.db.delete_setting(USERNAME_KEY));
    record(state.db.delete_setting(USER_ID_KEY));
    record(state.db.delete_setting(PROFILE_KEY));
    if let Some(error) = token_warning.or(cleanup_error) {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn refresh_current_user(state: &AppState) -> Result<Option<User>, String> {
    current_user_mode(state, true).await
}

#[cfg(test)]
async fn current_user_inner(state: &AppState) -> Result<Option<User>, String> {
    current_user_mode(state, false).await
}

pub(crate) async fn current_user_mode(
    state: &AppState,
    refresh: bool,
) -> Result<Option<User>, String> {
    let intent = *state.auth_intent.borrow();
    let (al, origin) = {
        let _write = state.entry_lock.lock().await;
        state.check_auth_intent(intent)?;
        let al = state.anilist.lock().clone();
        if !al.has_token() {
            return Ok(None);
        }
        if !refresh {
            if let Some(u) = state.user.lock().clone() {
                return Ok(Some(u));
            }
        }
        (al, state.origin())
    };
    let token_used = al.token();
    let (result, _remote, _write) = tokio::select! {
        _ = state.auth_intent_changed(intent) => return Err(AUTH_REPLACED.into()),
        ready = async {
            let result = al.viewer().await;
            let remote = state.remote_lock.lock().await;
            let write = state.entry_lock.lock().await;
            (result, remote, write)
        } => ready,
    };
    let current_intent = state.auth_intent.borrow();
    if *current_intent != intent {
        return Err(AUTH_REPLACED.into());
    }
    if state.anilist.lock().token() != token_used
        || crate::sync_queue::account_id(&state.db) != origin.account_id
    {
        return Ok(state.user.lock().clone());
    }
    if !refresh {
        if let Some(user) = state.user.lock().clone() {
            return Ok(Some(user));
        }
    }
    let u = match result {
        Ok(u) => {
            let switching = origin.account_id != Some(u.id);
            if switching {
                *state.matchers.lock() = Arc::new(Vec::new());
            }
            let changed = match state.db.replace_account(token_used.as_deref().unwrap(), &u) {
                Ok(changed) => changed,
                Err(e) => {
                    if switching {
                        state.anilist.lock().set_token(token_used);
                        state.refresh_matchers();
                    }
                    return Err(e.to_string());
                }
            };
            state.anilist.lock().record_viewer(u.id);
            if changed || switching {
                state.invalidate_matchers();
            }
            u
        }
        // Keep cached data accessible during an outage.
        Err(e) => {
            if anilist::is_auth_rejection(&e) {
                drop(current_intent);
                return match reject_write_session(state, origin, &token_used) {
                    WriteAuthFailure::Expired => Ok(None),
                    failure => Err(failure.message().into()),
                };
            }
            if refresh {
                *state.user.lock() = None;
            }
            let name = state
                .db
                .get_setting(USERNAME_KEY)
                .map_err(|e| e.to_string())?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| e.to_string())?;
            let id = origin
                .account_id
                .filter(|id| anilist::valid_account_id(*id))
                .unwrap_or_default();
            let mut user = state
                .db
                .cached_user()
                .map_err(|e| e.to_string())?
                .unwrap_or(User {
                    id,
                    name,
                    ..Default::default()
                });
            user.offline = true;
            return Ok(Some(user));
        }
    };
    *state.user.lock() = Some(u.clone());
    Ok(Some(u))
}

fn catalog_origin_guard<'a>(
    state: &'a AppState,
    origin: crate::EventOrigin,
    expected_token: &Option<String>,
) -> Result<tokio::sync::watch::Ref<'a, u64>, String> {
    if expected_token.is_some() {
        write_origin_guard(state, origin, expected_token)
    } else {
        signed_out_origin_guard(state, origin)
    }
}

async fn catalog_read_err(
    state: &AppState,
    origin: crate::EventOrigin,
    expected_token: &Option<String>,
    error: anyhow::Error,
) -> String {
    if error.is::<anilist::UnsentRequest>() {
        return AUTH_REPLACED.into();
    }
    if expected_token.is_some() && anilist::is_auth_rejection(&error) {
        let _remote = state.remote_lock.lock().await;
        let _guard = state.entry_lock.lock().await;
        if let Err(session_err) = check_write_session(state, expected_token) {
            return session_err;
        }
        return write_err(state, origin, expected_token, &error);
    }
    error.to_string()
}

pub async fn search_anime_page(
    query: String,
    page: i64,
    accepted_ids: &[i64],
    state: &AppState,
) -> Result<SearchPage, String> {
    if query.trim().is_empty() || !(1..=10000).contains(&page) {
        return Err("invalid search or page".into());
    }
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let read = state.db.catalog_read();
    let mut result = match al.search_page(query.trim(), page, 25, accepted_ids).await {
        Ok(result) => result,
        Err(e) => return Err(catalog_read_err(state, origin, &expected_token, e).await),
    };
    let _write = state.entry_lock.lock().await;
    let _intent = catalog_origin_guard(state, origin, &expected_token)?;
    state.cache_media_batch(&read, &mut result.items);
    Ok(result)
}

pub async fn get_season(season: String, year: i64, state: &AppState) -> Result<Vec<Media>, String> {
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let read = state.db.catalog_read();
    let mut media = match al.season_all(&season, year).await {
        Ok(media) => media,
        Err(e) => return Err(catalog_read_err(state, origin, &expected_token, e).await),
    };
    let _write = state.entry_lock.lock().await;
    let _intent = catalog_origin_guard(state, origin, &expected_token)?;
    state.cache_media_batch(&read, &mut media);
    Ok(media)
}

pub async fn get_recommendations(media_id: i64, state: &AppState) -> Result<Vec<Media>, String> {
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let read = state.db.catalog_read();
    let mut media = match al.recommendations(media_id).await {
        Ok(media) => media,
        Err(e) => return Err(catalog_read_err(state, origin, &expected_token, e).await),
    };
    let _write = state.entry_lock.lock().await;
    let _intent = catalog_origin_guard(state, origin, &expected_token)?;
    state.cache_media_batch(&read, &mut media);
    Ok(media)
}

pub async fn get_media(id: i64, state: &AppState) -> Result<Media, String> {
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let read = state.db.catalog_read();
    if let Some(m) = state.db.get_media(id).map_err(|e| e.to_string())? {
        return Ok(m);
    }
    let result = al.media_by_id(id).await;
    let mut v = match result {
        Ok(v) => v,
        Err(e) if e.is::<anilist::UnsentRequest>() => return Err(AUTH_REPLACED.into()),
        Err(e) if expected_token.is_some() && anilist::is_auth_rejection(&e) => {
            let _remote = state.remote_lock.lock().await;
            let _guard = state.entry_lock.lock().await;
            check_write_session(state, &expected_token)?;
            return Err(write_err(state, origin, &expected_token, &e));
        }
        Err(e) => {
            let _write = state.entry_lock.lock().await;
            let _intent = catalog_origin_guard(state, origin, &expected_token)?;
            if read.removed_media().contains(&id) {
                return Err(MEDIA_GONE.into());
            }
            if anilist::media_not_found(&e) {
                if read.has_newer_media(id) {
                    if let Some(media) = state
                        .db
                        .cached_catalog_media(id)
                        .map_err(|e| e.to_string())?
                    {
                        return Ok(media);
                    }
                }
                return Err(MEDIA_GONE.into());
            }
            return Err(e.to_string());
        }
    };
    let _write = state.entry_lock.lock().await;
    let _intent = catalog_origin_guard(state, origin, &expected_token)?;
    if read.removed_media().contains(&id) {
        return Err(MEDIA_GONE.into());
    }
    read.preserve_newer(&state.db, [&mut v]);
    state.db.upsert_media(&v).map_err(|e| e.to_string())?;
    read.record_write(&state.db, CatalogUpdate::Metadata, std::iter::once(v.id));
    state.refresh_media_matchers(&[v.id]);
    Ok(v)
}

pub async fn get_media_detail(id: i64, state: &AppState) -> Result<MediaDetail, String> {
    get_media_detail_inner(id, state).await
}

async fn get_media_detail_inner(id: i64, state: &AppState) -> Result<MediaDetail, String> {
    const SECTIONS: [&str; 3] = ["relations", "characters", "staff"];
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let check_origin = || catalog_origin_guard(state, origin, &expected_token);
    let key = format!("media_detail:{id}");
    let cached = || {
        state
            .db
            .get_setting(&key)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str::<MediaDetail>(&v).ok())
            .filter(|detail| {
                detail.media.id == id && (detail.cached_at.is_some() || detail.media.has_metadata())
            })
            .map(|mut detail| {
                detail.media.episodes = detail.media.known_episodes();
                for relation in &mut detail.relations {
                    relation.media.episodes = relation.media.known_episodes();
                }
                detail
            })
    };
    let read = state.db.catalog_read();
    let fallback = |error: anyhow::Error, removed: &std::collections::HashSet<i64>| {
        if removed.contains(&id) {
            return Err(MEDIA_GONE.into());
        }
        if let Some(mut detail) = cached() {
            detail.relations.retain(|r| !removed.contains(&r.media.id));
            state.db.restore_cached_metadata(&mut detail.media);
            state.db.restore_cached_relations(&mut detail.relations);
            detail.warning = Some(error.to_string());
            return Ok(detail);
        }
        match state
            .db
            .cached_catalog_media(id)
            .map_err(|e| e.to_string())?
        {
            Some(media) => Ok(MediaDetail {
                media,
                relations: vec![],
                characters: vec![],
                staff: vec![],
                cached_at: None,
                warning: Some(error.to_string()),
                unavailable_sections: SECTIONS.map(str::to_owned).into(),
            }),
            None => Err(error.to_string()),
        }
    };
    match al.media_detail(id).await {
        Ok(mut detail) => {
            let _write = state.entry_lock.lock().await;
            let _intent = check_origin()?;
            let removed = read.removed_media();
            if removed.contains(&id) {
                return Err(MEDIA_GONE.into());
            }
            detail.relations.retain(|r| !removed.contains(&r.media.id));
            read.preserve_newer(
                &state.db,
                std::iter::once(&mut detail.media).chain(
                    detail
                        .relations
                        .iter_mut()
                        .map(|relation| &mut relation.media),
                ),
            );
            if state.db.upsert_media_detail(&detail.media).is_ok() {
                read.record_write(&state.db, CatalogUpdate::Detail, std::iter::once(id));
            }
            if state
                .db
                .upsert_media_batch(
                    &detail
                        .relations
                        .iter()
                        .map(|r| r.media.clone())
                        .collect::<Vec<_>>(),
                )
                .is_ok()
            {
                read.record_write(
                    &state.db,
                    CatalogUpdate::Metadata,
                    detail.relations.iter().map(|relation| relation.media.id),
                );
            }
            let ids = std::iter::once(detail.media.id)
                .chain(detail.relations.iter().map(|relation| relation.media.id))
                .collect::<Vec<_>>();
            state.refresh_media_matchers(&ids);
            let unavailable = detail.unavailable_sections.clone();
            let newer = SECTIONS.map(|section| read.has_newer_section(id, section));
            if let Some(mut old) = (newer.contains(&true) || !unavailable.is_empty())
                .then(cached)
                .flatten()
            {
                for (section, newer) in SECTIONS.into_iter().zip(newer) {
                    let incoming_unavailable = unavailable.iter().any(|name| name == section);
                    if !incoming_unavailable && !newer {
                        continue;
                    }
                    match section {
                        "relations" => {
                            detail.relations = std::mem::take(&mut old.relations);
                            detail.relations.retain(|r| !removed.contains(&r.media.id));
                            state.db.restore_cached_relations(&mut detail.relations);
                        }
                        "characters" => detail.characters = std::mem::take(&mut old.characters),
                        "staff" => detail.staff = std::mem::take(&mut old.staff),
                        _ => {}
                    }
                    if newer {
                        detail.unavailable_sections.retain(|name| name != section);
                        if old.unavailable_sections.iter().any(|name| name == section) {
                            detail.unavailable_sections.push(section.into());
                        }
                    }
                }
            }
            detail.cached_at = Some(chrono::Utc::now().timestamp());
            if state.db.cache_media_detail_sections(&key, &detail).is_ok() {
                for section in SECTIONS {
                    if !unavailable.iter().any(|name| name == section) {
                        read.record_write(
                            &state.db,
                            CatalogUpdate::Section(section),
                            std::iter::once(id),
                        );
                    }
                }
            }
            Ok(detail)
        }
        Err(e) if e.is::<anilist::UnsentRequest>() => Err(AUTH_REPLACED.into()),
        Err(e) if expected_token.is_some() && anilist::is_auth_rejection(&e) => {
            let _remote = state.remote_lock.lock().await;
            let _guard = state.entry_lock.lock().await;
            check_write_session(state, &expected_token)?;
            Err(write_err(state, origin, &expected_token, &e))
        }
        Err(e) if anilist::media_not_found(&e) => {
            let _remote = state.remote_lock.lock().await;
            let _guard = state.entry_lock.lock().await;
            if read.has_newer_media(id) {
                let _intent = check_origin()?;
                return fallback(e, &read.removed_media());
            }
            if expected_token.is_some() {
                let intent = write_origin_guard(state, origin, &expected_token)?;
                crate::sync_queue::mark_media_missing_from(state, origin, intent, id, true)
                    .map_err(|e| e.to_string())?;
            } else {
                let _intent = signed_out_origin_guard(state, origin)?;
                state
                    .db
                    .commit_media_removal(Some(id), |_| Ok(()))
                    .map_err(|e| e.to_string())?;
            }
            Err(MEDIA_GONE.to_string())
        }
        Err(e) => {
            let _write = state.entry_lock.lock().await;
            let _intent = check_origin()?;
            fallback(e, &read.removed_media())
        }
    }
}

pub async fn get_airing_schedule(
    start: i64,
    end: i64,
    state: &AppState,
) -> Result<Vec<AiringItem>, String> {
    if !end
        .checked_sub(start)
        .is_some_and(|span| (1..=15 * 86_400).contains(&span))
    {
        return Err("invalid schedule range".to_string());
    }
    let origin = state.origin();
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let expected_token = al.token();
    let read = state.db.catalog_read();
    let mut items = match al.airing_schedule(start, end).await {
        Ok(items) => items,
        Err(e) => return Err(catalog_read_err(state, origin, &expected_token, e).await),
    };
    let _write = state.entry_lock.lock().await;
    let _intent = catalog_origin_guard(state, origin, &expected_token)?;
    let removed = read.removed_media();
    items.retain(|item| !removed.contains(&item.media.id));
    read.preserve_newer(&state.db, items.iter_mut().map(|item| &mut item.media));
    let on_list: std::collections::HashSet<i64> = state
        .db
        .entry_media_ids()
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    for item in &items {
        if on_list.contains(&item.media.id) && state.db.upsert_media(&item.media).is_ok() {
            read.record_write(
                &state.db,
                CatalogUpdate::Metadata,
                std::iter::once(item.media.id),
            );
        }
    }
    state.refresh_media_matchers(
        &items
            .iter()
            .filter(|item| on_list.contains(&item.media.id))
            .map(|item| item.media.id)
            .collect::<Vec<_>>(),
    );
    Ok(items)
}

#[cfg(test)]
pub(crate) async fn sync_my_list(state: &Arc<AppState>) -> Result<Vec<ListEntry>, String> {
    sync_my_list_inner(state).await
}

fn saved_api_account_id(state: &AppState) -> Option<i64> {
    crate::sync_queue::account_id(&state.db).filter(|id| anilist::valid_account_id(*id))
}

fn check_read_account(
    state: &AppState,
    account: i64,
    token: &Option<String>,
    intent: u64,
) -> Result<(), String> {
    check_write_session(state, token)?;
    state.check_auth_intent(intent)?;
    if saved_api_account_id(state) != Some(account) {
        return Err("Your AniList account changed. Try again.".into());
    }
    Ok(())
}

pub(crate) async fn sync_my_list_inner(state: &Arc<AppState>) -> Result<Vec<ListEntry>, String> {
    let pre_intent = *state.auth_intent.borrow();
    let pre_token = state.anilist.lock().token();
    if pre_token.is_none() {
        return Err("not logged in".to_string());
    }
    let pre_account = saved_api_account_id(state);
    if pre_account.is_none() {
        // Profile adoption acquires remote_lock itself.
        current_user_mode(state, true).await?;
    }
    let remote = state.remote_lock.clone().lock_owned().await;
    let _write = state.entry_lock.lock().await;
    state.check_auth_intent(pre_intent)?;
    require_write_session(state, &pre_token)?;
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, pre_intent);
    if !al.has_token() {
        return Err("not logged in".to_string());
    }
    let account = saved_api_account_id(state)
        .ok_or("Reconnect to AniList to verify your account before syncing")?;
    if pre_account.is_some_and(|expected| expected != account) {
        return Err("Your AniList account changed. Try again.".into());
    }
    let token = pre_token;
    let intent = pre_intent;
    let origin = crate::EventOrigin {
        generation: intent,
        account_id: Some(account),
    };
    drop(_write);
    match crate::sync_queue::flush_from(state, origin).await {
        Ok(()) => {}
        Err(crate::sync_queue::EntryFlushError::Entry(error)) => {
            log::debug!("pending sync: {error}")
        }
        Err(crate::sync_queue::EntryFlushError::Batch(error)) => return Err(error),
    }
    let _write = state.entry_lock.lock().await;
    check_read_account(state, account, &token, intent)?;
    let mut score_format = state
        .db
        .cached_user()
        .map_err(|e| e.to_string())?
        .and_then(|user| user.score_format);
    drop(_write);
    let mut snapshot = None;
    for _ in 0..3 {
        // Pin every chunk so a format change cannot mix score scales.
        let read = state.db.catalog_read();
        let result = al.user_list(account, score_format.as_deref()).await;
        let entries = {
            let _write = state.entry_lock.lock().await;
            check_read_account(state, account, &token, intent)?;
            result.map_err(|e| write_err(state, origin, &token, &e))?
        };
        let result = al.viewer().await;
        let _write = state.entry_lock.lock().await;
        check_read_account(state, account, &token, intent)?;
        let user = result.map_err(|e| write_err(state, origin, &token, &e))?;
        let _intent = write_origin_guard(state, origin, &token)?;
        state.anilist.lock().record_viewer(user.id);
        if user.id != account {
            return Err("Account changed".into());
        }
        if score_format == user.score_format {
            snapshot = Some((entries, user, read));
            break;
        }
        score_format = user.score_format;
    }
    let (mut entries, user, read) = snapshot.ok_or(
        "Score format kept changing during sync. Try again after changing your AniList settings.",
    )?;
    let entry = state.entry_lock.clone().lock_owned().await;
    check_read_account(state, account, &token, intent)?;
    let token = token.ok_or("Not signed in")?;
    let state = state.clone();
    persist(entry, Some(remote), move || {
        let intent = state.auth_intent_guard(intent)?;
        let removed = read.removed_media();
        entries.retain(|entry| !removed.contains(&entry.media_id));
        read.preserve_newer(
            &state.db,
            entries.iter_mut().filter_map(|entry| entry.media.as_mut()),
        );
        state.db.replace_account_and_list(&token, &user, None, Some(&entries)).map_err(|e| {
            format!(
                "sync incomplete: the remote list could not be cached, remote deletions were not reconciled: {e}"
            )
        })?;
        read.record_write(
            &state.db,
            CatalogUpdate::Metadata,
            entries
                .iter()
                .filter_map(|entry| entry.media.as_ref().map(|media| media.id)),
        );
        *state.user.lock() = Some(user);
        drop(intent);
        let overlay = crate::sync_queue::overlay(&state);
        state.refresh_matchers();
        let saved_media = overlay.map_err(|e| e.to_string())?;
        let _ = state.db.prune_media_cache(30);
        state.db.entries_with_saved_media(saved_media).map_err(|e| e.to_string())
    })
    .await
}

pub async fn local_entries(state: &AppState) -> Result<Vec<ListEntry>, String> {
    local_entries_inner(state).await
}

async fn local_entries_inner(state: &AppState) -> Result<Vec<ListEntry>, String> {
    let _write = state.entry_lock.lock().await;
    if !state.anilist.lock().has_token() {
        return Ok(Vec::new());
    }
    let saved_media = crate::sync_queue::overlay(state).map_err(|e| e.to_string())?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || db.entries_with_saved_media(saved_media))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub async fn local_entry_updates(
    media_ids: Vec<i64>,
    account_id: i64,
    state: &AppState,
) -> Result<Vec<Option<ListEntry>>, String> {
    local_entry_updates_inner(state, &media_ids, account_id).await
}

async fn local_entry_updates_inner(
    state: &AppState,
    media_ids: &[i64],
    account_id: i64,
) -> Result<Vec<Option<ListEntry>>, String> {
    let token = state.anilist.lock().token();
    let _write = state.entry_lock.lock().await;
    if token.is_none()
        || state.anilist.lock().token() != token
        || crate::sync_queue::account_id(&state.db) != Some(account_id)
    {
        return Err("Account changed".into());
    }
    local_entry_updates_locked(state, media_ids, account_id)
}

fn local_entry_updates_locked(
    state: &AppState,
    media_ids: &[i64],
    account_id: i64,
) -> Result<Vec<Option<ListEntry>>, String> {
    let mut matchers_changed = false;
    let entries = media_ids
        .iter()
        .map(|&media_id| {
            let mut stored = state.db.get_entry(media_id).map_err(|e| e.to_string())?;
            let pending = match state.db.pending_change(account_id, media_id) {
                Ok(pending) => pending,
                Err(error) if error.is::<crate::sync_queue::DamagedPending>() => return Ok(stored),
                Err(error) => return Err(error.to_string()),
            };
            let Some(pending) = pending.filter(|pending| !pending.needs_cleanup_only()) else {
                return Ok(stored);
            };
            if !crate::sync_queue::overlay_allowed(state, account_id, &pending, stored.as_ref())
                .map_err(|e| e.to_string())?
            {
                return Ok(stored);
            }
            if pending.deleting {
                if let Some(entry) = stored.as_mut().filter(|entry| entry.media.is_none()) {
                    let total = state
                        .db
                        .cached_episode_total(media_id)
                        .map_err(|e| e.to_string())?;
                    entry.media = pending.saved_media(total);
                }
                return Ok(stored);
            }
            if pending.missing_media {
                if stored.is_some() {
                    state.db.delete_entry(media_id).map_err(|e| e.to_string())?;
                    matchers_changed = true;
                }
                return Ok(None);
            }
            let entry = crate::sync_queue::projected_entry(state, &pending, stored.clone())
                .map_err(|e| e.to_string())?;
            if stored.as_ref().is_none_or(|stored| {
                stored.status != entry.status
                    || stored.progress != entry.progress
                    || stored.score != entry.score
                    || stored.repeat != entry.repeat
                    || stored.queued_creation != entry.queued_creation
            }) {
                state.db.upsert_entry(&entry).map_err(|e| e.to_string())?;
                matchers_changed |= stored
                    .as_ref()
                    .is_none_or(|stored| stored.status != entry.status);
            }
            Ok(Some(entry))
        })
        .collect::<Result<Vec<_>, String>>();
    if matchers_changed {
        state.refresh_matchers();
    }
    entries
}

pub async fn get_entry(media_id: i64, state: &AppState) -> Result<Option<ListEntry>, String> {
    let intent = *state.auth_intent.borrow();
    let token = state.anilist.lock().token();
    if token.is_none() {
        return Ok(None);
    }
    let _write = state.entry_lock.lock().await;
    check_write_session(state, &token)?;
    state.check_auth_intent(intent)?;
    let Some(account) = crate::sync_queue::account_id(&state.db) else {
        // Offline pre-adoption sessions still have a local list before Viewer verifies an account ID.
        return state.db.get_entry(media_id).map_err(|e| e.to_string());
    };
    local_entry_updates_locked(state, &[media_id], account).map(|mut entries| entries.remove(0))
}

const MEDIA_GONE: &str = "AniList no longer has this anime. It was likely merged into another entry. Search for it to re-add the correct one.";
const EDITOR_ENTRY_CHANGED: &str =
    "Your AniList entry changed or was removed. Refresh your list and reopen the editor.";
const EDITOR_ENTRY_UNVERIFIED: &str =
    "This entry has no verified AniList ID. Refresh your list and reopen the editor.";
const REMOVAL_CHANGED: &str =
    "The AniList entry changed. Review the pending removal before retrying.";

fn check_editor_account(
    target: Option<&crate::EntryEditTarget>,
    account: i64,
) -> Result<(), String> {
    if target.is_some_and(|target| target.account_id != Some(account)) {
        return Err("Your AniList account changed. Reopen the editor.".into());
    }
    Ok(())
}

/// Reaching the total completes unless another status is chosen.
/// Completed fills progress to the known total.
pub async fn update_entry(
    media_id: i64,
    status: Option<String>,
    progress: Option<i64>,
    score: Option<f64>,
    repeat: Option<i64>,
    state: &AppState,
) -> Result<ListEntry, String> {
    save_entry_inner(state, media_id, status, progress, score, repeat).await
}

pub async fn save_entry_inner(
    state: &AppState,
    media_id: i64,
    status: Option<String>,
    progress: Option<i64>,
    score: Option<f64>,
    repeat: Option<i64>,
) -> Result<ListEntry, String> {
    save_entry_inner_checked(state, media_id, status, progress, score, repeat, None).await
}

impl crate::Core {
    #[allow(clippy::too_many_arguments)]
    pub async fn update_editor_entry(
        &self,
        media_id: i64,
        target: crate::EntryEditTarget,
        status: Option<String>,
        progress: Option<i64>,
        score: Option<f64>,
        repeat: Option<i64>,
        expected_progress: i64,
        displayed_format: Option<String>,
    ) -> Result<ListEntry, String> {
        save_entry_inner_checked_impl(
            &self.state,
            media_id,
            status,
            progress,
            score,
            repeat,
            Some(expected_progress),
            Some(displayed_format),
            Some(EntryWriteTarget::Editor(target)),
        )
        .await
    }

    pub async fn update_discovery_status(
        &self,
        media_id: i64,
        account_id: Option<i64>,
        identity: Option<crate::EntryIdentity>,
        status: String,
    ) -> Result<ListEntry, String> {
        save_entry_inner_checked_impl(
            &self.state,
            media_id,
            Some(status),
            None,
            None,
            None,
            None,
            None,
            Some(EntryWriteTarget::Discovery {
                account_id,
                identity,
            }),
        )
        .await
    }
}

enum EntryWriteTarget {
    Editor(crate::EntryEditTarget),
    Discovery {
        account_id: Option<i64>,
        identity: Option<crate::EntryIdentity>,
    },
}

const DISCOVERY_ENTRY_CHANGED: &str =
    "Your AniList entry changed. Review its status before trying again.";

pub async fn save_entry_inner_checked(
    state: &AppState,
    media_id: i64,
    status: Option<String>,
    progress: Option<i64>,
    score: Option<f64>,
    repeat: Option<i64>,
    expected_progress: Option<i64>,
) -> Result<ListEntry, String> {
    save_entry_inner_checked_impl(
        state,
        media_id,
        status,
        progress,
        score,
        repeat,
        expected_progress,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_entry_inner_checked_impl(
    state: &AppState,
    media_id: i64,
    status: Option<String>,
    progress: Option<i64>,
    score: Option<f64>,
    repeat: Option<i64>,
    expected_progress: Option<i64>,
    displayed_format: Option<Option<String>>,
    target: Option<EntryWriteTarget>,
) -> Result<ListEntry, String> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let mut write = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    if score.is_some_and(|score| score != 0.0) {
        if let Some(displayed) = displayed_format {
            let current = state
                .db
                .cached_user()
                .map_err(|e| e.to_string())?
                .and_then(|user| user.score_format);
            if displayed.is_none() || displayed != current {
                return Err("Score format changed. Re-enter the score before saving.".into());
            }
        }
    }
    let account = entry_account(state, origin)?;
    let mut before =
        crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    let expects_absent = matches!(
        &target,
        Some(EntryWriteTarget::Discovery { identity: None, .. })
    );
    if let Some(EntryWriteTarget::Discovery {
        account_id,
        identity,
    }) = &target
    {
        let matches = match (identity.as_ref(), before.as_ref()) {
            (Some(identity), Some(entry)) => identity.matches(entry),
            (None, None) => true,
            _ => false,
        };
        if *account_id != origin.account_id || !matches {
            return Err(DISCOVERY_ENTRY_CHANGED.into());
        }
    }
    let editor = match &target {
        Some(EntryWriteTarget::Editor(target)) => Some(target),
        _ => None,
    };
    if let Some(target) = editor {
        check_editor_account(Some(target), account)?;
        if target.identity == crate::EntryIdentity::Unverified {
            return Err(EDITOR_ENTRY_UNVERIFIED.into());
        }
        if before
            .as_ref()
            .is_none_or(|entry| !target.identity.matches(entry))
        {
            return Err(EDITOR_ENTRY_CHANGED.into());
        }
        if before.as_ref().is_some_and(|entry| entry.id.is_none())
            && state
                .db
                .pending_change(account, media_id)
                .map_err(|e| e.to_string())?
                .is_none_or(|pending| pending.base.is_some())
        {
            return Err(EDITOR_ENTRY_UNVERIFIED.into());
        }
    }
    if let Some(expected) = expected_progress {
        match before.as_ref() {
            None => return Err("the entry is no longer on your list".into()),
            Some(current) if current.progress != expected => {
                return Err(progress_changed(expected, current.progress));
            }
            Some(_) => {}
        }
    }
    let st = status.as_deref().map(parse_status).transpose()?;
    let status = st.map(|status| status.as_str().to_string());
    if status.is_none() && progress.is_none() && score.is_none() && repeat.is_none() {
        return Err("nothing to update".to_string());
    }
    let mut lookup_error = None;
    let completion_identity = match &target {
        Some(EntryWriteTarget::Discovery { identity, .. }) if st == Some(ListStatus::Completed) => {
            identity.as_ref()
        }
        _ => editor.map(|target| &target.identity),
    };
    if let Some((identity, entry)) = completion_identity.zip(before.as_ref()).filter(|_| {
        progress.is_some() || matches!(st, Some(ListStatus::Completed | ListStatus::Repeating))
    }) {
        let outcome;
        (write, outcome) =
            check_remote_progress(state, origin, &expected_token, write, entry, identity).await?;
        match outcome {
            ControlFlow::Break(current) => {
                crate::sync_queue::publish_from(state, origin, &current);
                if !identity.matches(&current) {
                    return Err(if editor.is_some() {
                        EDITOR_ENTRY_CHANGED
                    } else {
                        DISCOVERY_ENTRY_CHANGED
                    }
                    .into());
                }
                return Err(progress_changed(entry.progress, current.progress));
            }
            ControlFlow::Continue(error) => lookup_error = error,
        }
        before = crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    }
    let total = state
        .db
        .episode_total(media_id)
        .map_err(|e| e.to_string())?;
    let edit = |total: Option<i64>, before: Option<&ListEntry>| {
        let progress = if st == Some(ListStatus::Repeating)
            && progress.is_none()
            && before.is_some_and(|entry| entry.status == "COMPLETED")
        {
            Some(0)
        } else {
            progress
        };
        let (status, repeat) =
            complete_progress_edit(status.clone(), progress, repeat, total, before);
        let progress = progress.map(|p| total.map_or(p.max(0), |t| p.max(0).min(t)));
        (status, progress, repeat)
    };
    let to_patch = |total: Option<i64>, before: Option<&ListEntry>| {
        let total = if matches!(st, Some(ListStatus::Current | ListStatus::Repeating))
            && progress
                .zip(total)
                .is_some_and(|(progress, total)| progress > total)
            && crate::sync_queue::can_recheck_forced_completion(state, media_id)
                .map_err(|e| e.to_string())?
        {
            None
        } else {
            total
        };
        if st != Some(ListStatus::Completed) || total.is_none() {
            crate::sync_queue::validate_progress_edit(state, media_id, progress, total)
                .map_err(|e| e.to_string())?;
        }
        let explicit_completion = (st == Some(ListStatus::Completed)).then(|| {
            let rewatch = before
                .filter(|_| completion_identity.is_some() || progress == total && total.is_some());
            crate::sync_queue::ExplicitCompletion::new(progress, repeat, rewatch)
        });
        let (status, applied_progress, applied_repeat) =
            if let Some(completion) = &explicit_completion {
                validate_entry_values(progress.map(|value| value.max(0)), score, repeat)?;
                let (progress, repeat) = completion.values(total);
                (status.clone(), progress, repeat)
            } else {
                edit(total, before)
            };
        validate_entry_values(applied_progress, score, applied_repeat)?;
        let automatic_completion = (st.is_none() && status.as_deref() == Some("COMPLETED"))
            .then(|| crate::sync_queue::AutomaticCompletion::new(repeat));
        Ok::<_, String>(crate::sync_queue::Patch {
            status,
            progress: applied_progress,
            score,
            repeat: applied_repeat,
            automatic_completion,
            explicit_completion,
            ..Default::default()
        })
    };
    let initial_patch = to_patch(total, before.as_ref())?;
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    // A cache miss may already exist remotely.
    let saved = if let Some(error) = lookup_error {
        queue_after_progress_lookup(
            state,
            origin,
            &expected_token,
            media_id,
            initial_patch,
            before,
            error,
        )?
    } else if before.is_none() {
        let existing = origin
            .account_id
            .map(|account| state.db.pending_change(account, media_id))
            .transpose()
            .map_err(|e| e.to_string())?
            .flatten()
            .filter(|pending| !pending.needs_cleanup_only());
        if expects_absent && existing.is_some() {
            return Err(DISCOVERY_ENTRY_CHANGED.into());
        }
        if let Some(existing) = &existing {
            if existing.deleting {
                return Err(crate::sync_queue::REMOVAL_PENDING.into());
            }
            if existing.missing_media {
                return Err(
                    "This anime was removed from AniList. Resolve its saved change before continuing."
                        .into(),
                );
            }
        }
        drop(write);
        let result = if existing.is_some() && al.verified_account() != origin.account_id {
            // Merge edits into the saved baseline until the token owner is known.
            Ok((None, None))
        } else {
            match crate::sync_queue::verify_write_account(state, origin, &al, account).await {
                Ok(()) => {
                    al.entry_by_media_id_with_episodes(
                        media_id,
                        state.cached_score_format()?.as_deref(),
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        };
        let _write = state.entry_lock.lock().await;
        check_write_origin(state, origin, &expected_token)?;
        match result {
            Ok((remote, episodes)) => {
                crate::sync_queue::cache_reported_episodes(
                    state,
                    origin,
                    &expected_token,
                    media_id,
                    episodes,
                )?;
                let mut entry =
                    remote.map(|remote| crate::sync_queue::remote_entry(media_id, remote));
                if let Some(entry) = entry.as_mut().filter(|_| expects_absent) {
                    let intent = write_origin_guard(state, origin, &expected_token)?;
                    entry.media = state.db.get_media(media_id).map_err(|e| e.to_string())?;
                    state.db.upsert_entry(entry).map_err(|e| e.to_string())?;
                    drop(intent);
                    state.refresh_matchers();
                    crate::sync_queue::publish_from(state, origin, entry);
                    return Err(DISCOVERY_ENTRY_CHANGED.into());
                }
                if let Some(existing) = &existing {
                    let queue_account = origin.account_id.ok_or(AUTH_REPLACED)?;
                    let replaced = crate::sync_queue::cache_entry_replacement(
                        state,
                        origin,
                        &expected_token,
                        queue_account,
                        existing,
                        entry.as_ref(),
                    )?;
                    if replaced
                        || !crate::sync_queue::overlay_allowed(
                            state,
                            queue_account,
                            existing,
                            entry.as_ref(),
                        )
                        .map_err(|e| e.to_string())?
                    {
                        return Err(EDITOR_ENTRY_CHANGED.into());
                    }
                    let projected =
                        crate::sync_queue::projected_entry(state, existing, entry.clone())
                            .map_err(|e| e.to_string())?;
                    let patch = to_patch(episodes.unwrap_or(total), Some(&projected))?;
                    let intent = write_origin_guard(state, origin, &expected_token)?;
                    let (account, pending, _) = crate::sync_queue::prepare_entry(
                        state,
                        media_id,
                        patch,
                        None,
                        entry.as_ref(),
                    )
                    .map_err(|e| e.to_string())?
                    .ok_or(AUTH_REPLACED)?;
                    let saved = crate::sync_queue::commit_pending_projection(
                        state, origin, intent, account, &pending, entry,
                    )?;
                    state.clear_tracking_prompt_if_advanced(origin, &saved);
                    return Ok(saved);
                }
                if let Some(entry) = &entry {
                    let intent = write_origin_guard(state, origin, &expected_token)?;
                    state.db.upsert_entry(entry).map_err(|e| e.to_string())?;
                    drop(intent);
                    state.refresh_matchers();
                }
                save_entry_unlocked(
                    state,
                    origin,
                    media_id,
                    to_patch(episodes.unwrap_or(total), entry.as_ref())?,
                    EntrySave::Manual,
                    _write,
                )
                .await?
                .finish()?
            }
            Err(e) if anilist::media_not_found(&e) => {
                let intent = write_origin_guard(state, origin, &expected_token)?;
                crate::sync_queue::mark_media_missing_from(state, origin, intent, media_id, true)
                    .map_err(|e| e.to_string())?;
                return Err(MEDIA_GONE.to_string());
            }
            Err(e) if anilist::is_retryable(&e) => {
                let patch = if let Some(existing) = &existing {
                    let projected = crate::sync_queue::projected_entry(state, existing, None)
                        .map_err(|e| e.to_string())?;
                    to_patch(total, Some(&projected))?
                } else {
                    initial_patch
                };
                let intent = write_origin_guard(state, origin, &expected_token)?;
                if let Some((account, mut pending, _)) =
                    crate::sync_queue::prepare_entry(state, media_id, patch, None, None)
                        .map_err(|e| e.to_string())?
                {
                    if !pending.conflict {
                        pending.error = Some(e.to_string());
                    }
                    crate::sync_queue::commit_pending_projection(
                        state, origin, intent, account, &pending, None,
                    )?
                } else {
                    return Err(e.to_string());
                }
            }
            Err(e) => return Err(write_err(state, origin, &expected_token, &e)),
        }
    } else {
        save_entry_unlocked(
            state,
            origin,
            media_id,
            initial_patch,
            EntrySave::Manual,
            write,
        )
        .await?
        .finish()?
    };
    state.clear_tracking_prompt_if_advanced(origin, &saved);
    Ok(saved)
}

pub(crate) fn complete_progress_edit(
    status: Option<String>,
    progress: Option<i64>,
    repeat: Option<i64>,
    total: Option<i64>,
    before: Option<&ListEntry>,
) -> (Option<String>, Option<i64>) {
    if status.is_none()
        && progress.is_some_and(|progress| reopens_completed(before, total, progress))
    {
        return (Some("CURRENT".into()), repeat);
    }
    if !progress.is_some_and(|p| at_last_episode(total, p))
        || status
            .as_deref()
            .is_some_and(|s| !s.eq_ignore_ascii_case("COMPLETED"))
    {
        return (status, repeat);
    }
    let repeat = repeat.or_else(|| {
        before
            .filter(|entry| {
                entry.status == "REPEATING" && progress.is_some_and(|p| entry.progress < p)
            })
            .map(|entry| entry.repeat.saturating_add(1).min(1000))
    });
    let status = if before.is_none_or(|entry| entry.status != "COMPLETED") {
        Some("COMPLETED".into())
    } else {
        status
    };
    (status, repeat)
}

pub(crate) fn reopens_completed(
    before: Option<&ListEntry>,
    total: Option<i64>,
    progress: i64,
) -> bool {
    before.is_some_and(|entry| {
        entry.status == "COMPLETED"
            && progress.max(0) < total.filter(|total| *total > 0).unwrap_or(entry.progress)
    })
}

// remote_lock admits one speculative write. Cached reads may project it until settlement.
struct StagedProgress<'a>(&'a AppState);

impl Drop for StagedProgress<'_> {
    fn drop(&mut self) {
        self.0.staged_progress.lock().take();
    }
}

type PlaybackCheck<'a> = &'a (dyn Fn() -> Result<bool, String> + Sync);

enum EntrySave<'a> {
    Manual,
    AutomaticPlayback {
        episode: i64,
        still_matches: PlaybackCheck<'a>,
    },
    Prompt {
        event: &'a crate::Event,
        episode: i64,
        total: Option<i64>,
    },
}

const PROMPT_CHANGED: &str = "Your list changed. Review the playback update again.";

// A failed queue cleanup does not undo an acknowledged entry or its watch history.
pub(crate) struct SaveOutcome<T> {
    pub value: T,
    cleanup: Result<(), String>,
}

impl<T> From<T> for SaveOutcome<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            cleanup: Ok(()),
        }
    }
}

impl<T> SaveOutcome<T> {
    pub fn finish(self) -> Result<T, String> {
        self.cleanup.map(|_| self.value)
    }
}

/// Caller holds remote_lock. Explicit values are sent even when they match the cache.
async fn save_entry_unlocked(
    state: &AppState,
    origin: crate::EventOrigin,
    media_id: i64,
    patch: crate::sync_queue::Patch,
    source: EntrySave<'_>,
    mut write_guard: tokio::sync::MutexGuard<'_, ()>,
) -> Result<SaveOutcome<ListEntry>, String> {
    let playback_episode = match source {
        EntrySave::AutomaticPlayback { episode, .. } | EntrySave::Prompt { episode, .. } => {
            Some(episode)
        }
        EntrySave::Manual => None,
    };
    let allow_adjusted_completion =
        playback_episode.is_none() && patch.automatic_completion.is_none();
    let progress = patch.progress;
    let score = patch.score;
    let mut repeat = patch.repeat;
    validate_entry_values(progress, score, repeat)?;
    let mut st = patch.status.as_deref().map(parse_status).transpose()?;
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let token = al.token();
    check_write_origin(state, origin, &token)?;
    let account = entry_account(state, origin)?;
    let mut before =
        crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    let before_identity = before.as_ref().map(ListEntry::identity);
    let check_playback = || -> Result<(), String> {
        if let EntrySave::AutomaticPlayback { still_matches, .. } = source {
            if !still_matches()? {
                return Err("The matched show or episode changed during playback.".into());
            }
        }
        if let EntrySave::Prompt { event, total, .. } = source {
            if !state.event_is_current(event)
                || state
                    .db
                    .episode_total(media_id)
                    .map_err(|e| e.to_string())?
                    != total
                || crate::sync_queue::current_entry(state, media_id)
                    .map_err(|e| e.to_string())?
                    .is_none_or(|entry| {
                        before_identity
                            .as_ref()
                            .is_none_or(|identity| !identity.matches(&entry))
                            || progress.is_some_and(|target| entry.progress >= target)
                    })
            {
                return Err(PROMPT_CHANGED.into());
            }
        }
        Ok(())
    };
    let prompt_guard = || {
        let EntrySave::Prompt { event, .. } = source else {
            return Ok(None);
        };
        let retained = state.last_tracking_prompt.lock();
        if retained
            .as_ref()
            .is_some_and(|current| same_tracking_prompt(&current.event, event))
        {
            Ok(Some(retained))
        } else {
            Err(PROMPT_CHANGED.to_string())
        }
    };
    let mut staged = crate::sync_queue::prepare_entry_for_local(
        state,
        media_id,
        patch,
        playback_episode,
        before.as_mut(),
    )
    .map_err(|e| e.to_string())?;
    if let Some((account, pending, _)) = staged
        .as_ref()
        .filter(|(_, pending, already_pending)| *already_pending || pending.conflict)
    {
        let _prompt = prompt_guard()?;
        let intent = write_origin_guard(state, origin, &token)?;
        return crate::sync_queue::commit_pending_projection(
            state, origin, intent, *account, pending, before,
        )
        .map(Into::into);
    }
    if playback_episode.is_some() && staged.is_none() {
        return Err("Reconnect to AniList before tracking progress for this account.".into());
    }
    let entry_id = before.as_ref().and_then(|entry| entry.id);
    if let Some((account, pending, _)) = staged.as_ref().filter(|_| score.is_some_and(|s| s != 0.0))
    {
        drop(write_guard);
        let result = crate::sync_queue::check_score_format_detailed(
            state, origin, &al, *account, pending, false,
        )
        .await;
        write_guard = state.entry_lock.lock().await;
        if let Err(error) = result {
            if error.auth_rejected || error.account_changed {
                return Err(error.message);
            }
            if error.format_mismatch || error.retryable {
                let intent = write_origin_guard(state, origin, &token)?;
                let mut pending = pending.clone();
                pending.conflict = error.format_mismatch;
                pending.error = Some(error.message.clone());
                return crate::sync_queue::commit_pending_projection(
                    state, origin, intent, *account, &pending, before,
                )
                .map(Into::into);
            }
            return Err(error.message);
        }
        check_write_origin(state, origin, &token)?;
    }
    let verified = if state.anilist.lock().verified_account() != Some(account) {
        drop(write_guard);
        let result = crate::sync_queue::verify_write_account(state, origin, &al, account).await;
        write_guard = state.entry_lock.lock().await;
        check_write_origin(state, origin, &token)?;
        if result.is_ok() || result.as_ref().is_err_and(anilist::is_retryable) {
            check_playback()?;
        }
        result
    } else {
        Ok(())
    };
    let score_format = state.cached_score_format()?;
    let preflight = if let Err(error) = verified {
        Err(error)
    } else if let Some((account, pending, _)) =
        staged.as_mut().filter(|_| playback_episode.is_some())
    {
        drop(write_guard);
        let result = al
            .entry_by_media_id_with_episodes(media_id, score_format.as_deref())
            .await;
        write_guard = state.entry_lock.lock().await;
        check_write_origin(state, origin, &token)?;
        if !result.as_ref().is_err_and(anilist::is_auth_rejection) {
            check_playback()?;
        }
        match result {
            Ok((remote, total)) => {
                crate::sync_queue::cache_reported_episodes(state, origin, &token, media_id, total)?;
                if total.is_some() && matches!(source, EntrySave::AutomaticPlayback { .. }) {
                    check_playback()?;
                }
                if let (EntrySave::Prompt { episode, .. }, Some(fresh_total)) = (&source, total) {
                    let target =
                        progress_for_total(before.as_ref(), fresh_total, *episode).progress;
                    if progress != Some(target) {
                        return Err(PROMPT_CHANGED.into());
                    }
                }
                if !pending.refresh_playback_total(state, total.flatten())? {
                    return Err(EPISODE_EXCEEDS_TOTAL.into());
                }
                st = pending
                    .patch
                    .status
                    .as_deref()
                    .map(parse_status)
                    .transpose()?;
                repeat = pending.patch.repeat;
                let snapshot = remote
                    .as_ref()
                    .map(|entry| crate::sync_queue::remote_entry(media_id, entry.clone()));
                if snapshot
                    .as_ref()
                    .is_some_and(|entry| crate::sync_queue::already_applied(pending, entry))
                {
                    Ok(remote)
                } else if crate::sync_queue::conflict_in_format(
                    pending,
                    snapshot.as_ref(),
                    score_format.as_deref(),
                ) {
                    let _prompt = prompt_guard()?;
                    let intent = write_origin_guard(state, origin, &token)?;
                    let mut pending = pending.clone();
                    pending.conflict = true;
                    pending.error = Some("AniList changed before this playback update. Choose which version to keep.".into());
                    return crate::sync_queue::commit_pending_projection(
                        state, origin, intent, *account, &pending, before,
                    )
                    .map(Into::into);
                } else {
                    Ok(None)
                }
            }
            Err(error) if anilist::media_not_found(&error) => {
                let intent = write_origin_guard(state, origin, &token)?;
                crate::sync_queue::commit_missing_media(
                    state,
                    origin,
                    intent,
                    media_id,
                    Some((*account, pending.clone())),
                    false,
                )
                .map_err(|e| e.to_string())?;
                return Err(MEDIA_GONE.to_string());
            }
            Err(error) => Err(error),
        }
    } else {
        Ok(None)
    };
    let dispatched = matches!(preflight, Ok(None));
    let prompt = if dispatched { prompt_guard()? } else { None };
    let intent = write_origin_guard(state, origin, &token)?;
    let _staged = if let Some((account, pending, _)) = staged.as_ref().filter(|_| dispatched) {
        state
            .db
            .put_pending(*account, pending)
            .map_err(|e| e.to_string())?;
        *state.staged_progress.lock() = Some((media_id, before.as_ref().map_or(0, |e| e.progress)));
        Some(StagedProgress(state))
    } else {
        None
    };
    drop(intent);
    drop(prompt);
    drop(write_guard);
    let saved = match preflight {
        Err(error) => Err(error),
        Ok(Some(saved)) => Ok((saved, None)),
        Ok(None) => {
            al.save_entry(
                media_id,
                entry_id,
                st,
                progress,
                score,
                repeat,
                score_format.as_deref(),
                allow_adjusted_completion,
            )
            .await
        }
    };
    if crate::sync_queue::prepare_score_confirmation(state, origin, &token, media_id, score, &saved)
        .await?
    {
        if let Some((account, pending, _)) = staged.as_ref() {
            let refused = saved
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<anilist::IncompatibleEntryWrite>())
                .map(|rejected| {
                    let mut refused = pending.clone();
                    refused.record_incompatible_write(rejected.clone(), None);
                    refused
                });
            let checked = refused.as_ref().unwrap_or(pending);
            if let Err(error) = crate::sync_queue::check_score_format_detailed(
                state, origin, &al, *account, checked, dispatched,
            )
            .await
            {
                let _write = state.entry_lock.lock().await;
                if error.auth_rejected {
                    return Err(error.message);
                }
                if error.account_changed {
                    let intent = write_origin_guard(state, origin, &token).ok();
                    let notify = refused.is_some() || dispatched;
                    if let Some(refused) = refused {
                        state
                            .db
                            .put_pending(*account, &refused)
                            .map_err(|e| e.to_string())?;
                    }
                    if let Some(intent) = intent.filter(|_| notify) {
                        drop(intent);
                        state.emit_from(
                            origin,
                            crate::EventKind::PendingChanged(Some(vec![media_id])),
                        );
                    }
                    return Err(error.message);
                }
                let intent = match write_origin_guard(state, origin, &token) {
                    Ok(intent) => intent,
                    Err(origin_error) => {
                        if let Some(mut refused) = refused {
                            if error.format_mismatch {
                                refused.error = Some(error.message);
                            }
                            state
                                .db
                                .put_pending(*account, &refused)
                                .map_err(|e| e.to_string())?;
                        }
                        return Err(origin_error);
                    }
                };
                let pending = if let Some(mut refused) = refused {
                    if error.format_mismatch {
                        refused.error = Some(error.message.clone());
                    } else {
                        refused.record_retry_error(&error.message);
                    }
                    refused
                } else {
                    let mut pending = pending.clone();
                    pending.conflict = error.format_mismatch || !error.retryable;
                    pending.error = Some(error.message.clone());
                    pending
                };
                if error.format_mismatch || error.retryable {
                    return match crate::sync_queue::commit_pending_projection(
                        state, origin, intent, *account, &pending, before,
                    ) {
                        Ok(entry) => Ok(entry.into()),
                        Err(commit_error) if pending.conflict || dispatched => {
                            if let Err(pending_err) = state.db.put_pending(*account, &pending) {
                                let label = if pending.conflict {
                                    "failed to mark pending change conflicted"
                                } else {
                                    "failed to record pending change error"
                                };
                                return Err(format!("{commit_error}; {label}: {pending_err}"));
                            }
                            state.emit_from(
                                origin,
                                crate::EventKind::PendingChanged(Some(vec![media_id])),
                            );
                            Err(commit_error)
                        }
                        Err(commit_error) => Err(commit_error),
                    };
                }
                state
                    .db
                    .put_pending(*account, &pending)
                    .map_err(|e| e.to_string())?;
                drop(intent);
                state.emit_from(
                    origin,
                    crate::EventKind::PendingChanged(Some(vec![media_id])),
                );
                return Err(error.message);
            }
        }
    }
    let _write = state.entry_lock.lock().await;
    if let Err(e) = &saved {
        let staged_write = staged.as_mut().filter(|_| dispatched);
        if anilist::is_auth_rejection(e) {
            let unconfirmed = e.is::<anilist::UnconfirmedEntryWrite>();
            let mut staged_write = staged_write;
            let rejection = clear_rejected_session_after(state, origin, &token, || {
                let Some((account, pending, _)) = staged_write.as_deref_mut() else {
                    return Ok(());
                };
                if unconfirmed {
                    pending.error = Some(SESSION_EXPIRED.into());
                    state
                        .db
                        .put_pending(*account, pending)
                        .map_err(|e| e.to_string())
                } else {
                    remove_rejected_pending(state, *account, pending, SESSION_EXPIRED)
                }
            });
            if let Some((settlement, failure)) = rejection {
                settlement?;
                return Err(failure.message().into());
            }
            if let Some((account, pending, _)) = staged_write.filter(|_| !unconfirmed) {
                restore_rejected_entry(state, *account, pending, &e.to_string(), origin)
                    .map_err(|e| e.to_string())?;
            }
            return Err(AUTH_REPLACED.into());
        }
        // Auth intents can advance here, but replacing the session still needs both locks.
        if let Some((account, pending, _)) = staged_write {
            let rejected = e.downcast_ref::<anilist::IncompatibleEntryWrite>();
            let missing_entry = entry_id.is_some() && anilist::media_not_found(e);
            let missing_media = entry_id.is_none() && anilist::media_not_found(e);
            if let Some(rejected) = rejected {
                pending.record_incompatible_write(rejected.clone(), None);
            } else if missing_entry {
                pending.conflict = true;
                pending.error = Some(
                    "Your AniList entry changed or was removed. Choose which version to keep."
                        .into(),
                );
            } else if missing_media {
                match write_origin_guard(state, origin, &token) {
                    Ok(intent) => {
                        match state.db.commit_media_removal(Some(media_id), |tx| {
                            tx.execute(
                                "DELETE FROM pending_change WHERE account_id = ? AND media_id = ?",
                                [*account, media_id],
                            )?;
                            tx.execute("DELETE FROM list_entry WHERE media_id = ?", [media_id])?;
                            Ok(())
                        }) {
                            Ok(()) => {
                                drop(intent);
                                state.clear_tracking_prompt_for_media(origin, media_id);
                                state.refresh_matchers();
                                state.emit_from(
                                    origin,
                                    crate::EventKind::PendingChanged(Some(vec![media_id])),
                                );
                                return Err(MEDIA_GONE.to_string());
                            }
                            Err(removal_err) => {
                                pending.mark_media_missing();
                                let fallback_err = match state.db.durable_write(|tx| {
                                    Db::write_pending(tx, *account, pending)?;
                                    tx.execute(
                                        "DELETE FROM list_entry WHERE media_id = ?",
                                        [media_id],
                                    )?;
                                    Ok(())
                                }) {
                                    Ok(()) => None,
                                    Err(_) => state.db.put_pending(*account, pending).err(),
                                };
                                drop(intent);
                                state.clear_tracking_prompt_for_media(origin, media_id);
                                state.refresh_matchers();
                                state.emit_from(
                                    origin,
                                    crate::EventKind::PendingChanged(Some(vec![media_id])),
                                );
                                if let Some(conflict_err) = fallback_err {
                                    return Err(format!(
                                        "{removal_err}; failed to mark pending change missing: {conflict_err}"
                                    ));
                                }
                                return Err(removal_err.to_string());
                            }
                        }
                    }
                    Err(error) => {
                        restore_rejected_entry(state, *account, pending, &e.to_string(), origin)
                            .map_err(|e| e.to_string())?;
                        return Err(error);
                    }
                }
            } else if !anilist::is_retryable(e) && !e.is::<anilist::UnconfirmedEntryWrite>() {
                restore_rejected_entry(state, *account, pending, &e.to_string(), origin)
                    .map_err(|e| e.to_string())?;
            }
            if rejected.is_some() || missing_entry {
                match write_origin_guard(state, origin, &token) {
                    Ok(intent) => {
                        let mut episodes_changed = false;
                        let cache_err = match rejected.and_then(|r| r.total) {
                            Some(total) => match state.db.cache_episode_total(media_id, total) {
                                Ok(changed) => {
                                    episodes_changed = changed;
                                    None
                                }
                                Err(error) => Some(error),
                            },
                            None => None,
                        };
                        let error = if let Some(error) = cache_err {
                            if let Err(conflict_err) = state.db.put_pending(*account, pending) {
                                return Err(format!(
                                    "{error}; failed to mark pending change conflicted: {conflict_err}"
                                ));
                            }
                            drop(intent);
                            error.to_string()
                        } else {
                            match crate::sync_queue::commit_pending_projection(
                                state, origin, intent, *account, pending, before,
                            ) {
                                Ok(entry) => return Ok(entry.into()),
                                Err(error) => {
                                    let fallback = state.db.put_pending(*account, pending);
                                    if episodes_changed {
                                        state.refresh_matchers();
                                    }
                                    if let Err(conflict_err) = fallback {
                                        return Err(format!(
                                            "{error}; failed to mark pending change conflicted: {conflict_err}"
                                        ));
                                    }
                                    error
                                }
                            }
                        };
                        state.emit_from(
                            origin,
                            crate::EventKind::PendingChanged(Some(vec![media_id])),
                        );
                        return Err(error);
                    }
                    Err(error) => {
                        state
                            .db
                            .put_pending(*account, pending)
                            .map_err(|e| e.to_string())?;
                        return Err(error);
                    }
                }
            }
        }
    }
    let (saved, confirmed_total) = match saved {
        Ok(s) => s,
        Err(e) => {
            check_write_origin(state, origin, &token)?;
            if e.is::<anilist::IncompatibleEntryWrite>() {
                let rejected = e.downcast::<anilist::IncompatibleEntryWrite>().unwrap();
                crate::sync_queue::cache_reported_episodes(
                    state,
                    origin,
                    &token,
                    media_id,
                    rejected.total,
                )?;
                return Err(rejected.to_string());
            }
            if entry_id.is_some() && anilist::media_not_found(&e) {
                let error =
                    "Your AniList entry changed or was removed. Choose which version to keep.";
                return Err(error.into());
            }
            if anilist::media_not_found(&e) {
                let intent = write_origin_guard(state, origin, &token)?;
                crate::sync_queue::commit_missing_media(
                    state, origin, intent, media_id, None, true,
                )
                .map_err(|e| e.to_string())?;
                return Err(MEDIA_GONE.to_string());
            }
            let unconfirmed_episodes = e
                .downcast_ref::<anilist::UnconfirmedEntryWrite>()
                .and_then(|unconfirmed| unconfirmed.0);
            if let Some((account, mut pending, _)) = staged {
                if anilist::is_retryable(&e) {
                    let _prompt = if dispatched {
                        None
                    } else {
                        check_playback()?;
                        prompt_guard()?
                    };
                    let intent = write_origin_guard(state, origin, &token)?;
                    pending.error = Some(e.to_string());
                    let mut episodes_changed = false;
                    let cache_err = match unconfirmed_episodes {
                        Some(total) => match state.db.cache_episode_total(media_id, total) {
                            Ok(changed) => {
                                episodes_changed = changed;
                                None
                            }
                            Err(error) => Some(error.to_string()),
                        },
                        None => None,
                    };
                    if let Some(error) = cache_err {
                        if dispatched {
                            if let Err(pending_err) = state.db.put_pending(account, &pending) {
                                return Err(format!(
                                    "{error}; failed to record pending change error: {pending_err}"
                                ));
                            }
                            drop(intent);
                            state.emit_from(
                                origin,
                                crate::EventKind::PendingChanged(Some(vec![media_id])),
                            );
                        }
                        return Err(error);
                    }
                    return match crate::sync_queue::commit_pending_projection(
                        state, origin, intent, account, &pending, before,
                    ) {
                        Ok(entry) => Ok(entry.into()),
                        Err(commit_error) if dispatched => {
                            let fallback = state.db.put_pending(account, &pending);
                            if episodes_changed {
                                state.refresh_matchers();
                            }
                            if let Err(pending_err) = fallback {
                                return Err(format!(
                                    "{commit_error}; failed to record pending change error: {pending_err}"
                                ));
                            }
                            state.emit_from(
                                origin,
                                crate::EventKind::PendingChanged(Some(vec![media_id])),
                            );
                            Err(commit_error)
                        }
                        Err(commit_error) => {
                            if episodes_changed {
                                state.refresh_matchers();
                            }
                            Err(commit_error)
                        }
                    };
                }
            }
            if let Some(unconfirmed) = e.downcast_ref::<anilist::UnconfirmedEntryWrite>() {
                crate::sync_queue::cache_reported_episodes(
                    state,
                    origin,
                    &token,
                    media_id,
                    unconfirmed.0,
                )?;
            }
            return Err(e.to_string());
        }
    };
    let mut entry = ListEntry {
        id: Some(saved.id),
        media_id,
        status: saved.status,
        progress: saved.progress,
        score: saved.score,
        repeat: saved.repeat,
        updated_at: Some(
            saved
                .updated_at
                .unwrap_or_else(|| chrono::Utc::now().timestamp()),
        ),
        media: None,
        queued_creation: if dispatched && entry_id.is_none() {
            staged
                .as_ref()
                .and_then(|(_, pending, _)| pending.patch.creation_key.clone())
        } else {
            None
        },
    };
    // Settle a confirmed write before a waiting auth change takes remote_lock.
    let origin_result = write_origin_guard(state, origin, &token);
    if let Err(origin_error) = &origin_result {
        if !dispatched {
            return Err(origin_error.clone());
        }
        if !write_session_account_matches(state, origin, &token) {
            if let Some((account, _, _)) = staged {
                if let Err(error) = state.db.remove_pending(account, media_id) {
                    state
                        .db
                        .mark_acknowledged_pending(account, &entry)
                        .map_err(|e| e.to_string())?;
                    return Err(error.to_string());
                }
            }
            return Err(origin_error.clone());
        }
    }
    // A cached read can apply the staged status during the request.
    let replaced = state.db.get_entry(media_id).ok().flatten();
    state
        .db
        .cache_acknowledged_entry(
            staged.as_ref().map(|(account, _, _)| *account),
            &mut entry,
            confirmed_total,
        )
        .map_err(|e| e.to_string())?;
    entry.media = state.db.get_media(media_id).map_err(|e| e.to_string())?;
    let acknowledgement = staged.map_or(Ok(()), |(account, _, _)| {
        state.db.remove_pending(account, media_id)
    });
    match origin_result {
        Ok(intent) => {
            drop(intent);
            if acknowledgement.is_err()
                || confirmed_total.is_some()
                || replaced.as_ref().map(|row| row.status.as_str()) != Some(entry.status.as_str())
            {
                state.refresh_matchers();
            }
            if acknowledgement.is_err() {
                crate::sync_queue::publish_from(state, origin, &entry);
                state.emit_from(
                    origin,
                    crate::EventKind::PendingChanged(Some(vec![media_id])),
                );
            }
            Ok(SaveOutcome {
                value: entry,
                cleanup: acknowledgement.map_err(|e| e.to_string()),
            })
        }
        Err(origin_error) => {
            state.refresh_matchers();
            acknowledgement.map_err(|e| e.to_string())?;
            Err(origin_error)
        }
    }
}

fn remove_rejected_pending(
    state: &AppState,
    account: i64,
    pending: &mut crate::sync_queue::Pending,
    rejection: &str,
) -> Result<(), String> {
    if let Err(ack_err) = state.db.remove_pending(account, pending.media_id) {
        pending.conflict = true;
        pending.error = Some(rejection.to_owned());
        if let Err(put_err) = state.db.put_pending(account, pending) {
            return Err(format!(
                "{ack_err}; failed to mark pending change conflicted: {put_err}"
            ));
        }
        return Err(ack_err.to_string());
    }
    Ok(())
}

fn restore_rejected_entry(
    state: &AppState,
    account: i64,
    pending: &crate::sync_queue::Pending,
    rejection: &str,
    origin: crate::EventOrigin,
) -> anyhow::Result<()> {
    if crate::sync_queue::account_id(&state.db) != Some(account) {
        let mut retained = pending.clone();
        return remove_rejected_pending(state, account, &mut retained, rejection)
            .map_err(anyhow::Error::msg);
    }
    match state.db.restore_and_remove_pending(
        account,
        pending.media_id,
        pending.base.as_ref(),
        None,
    ) {
        Ok(()) => {
            state.refresh_matchers();
            state.emit_from(origin, crate::EventKind::PendingChanged(None));
            Ok(())
        }
        Err(rollback_err) => {
            // Mark retained rejections conflicted so background sync cannot replay them.
            let mut retained = pending.clone();
            retained.conflict = true;
            retained.error = Some(rejection.to_string());
            let conflict_err = state.db.put_pending(account, &retained).err();
            state.refresh_matchers();
            state.emit_from(
                origin,
                crate::EventKind::PendingChanged(Some(vec![pending.media_id])),
            );
            if let Some(conflict_err) = conflict_err {
                return Err(anyhow::anyhow!(
                    "{rollback_err}; failed to mark pending change conflicted: {conflict_err}"
                ));
            }
            Err(rollback_err)
        }
    }
}

fn validate_entry_values(
    progress: Option<i64>,
    score: Option<f64>,
    repeat: Option<i64>,
) -> Result<(), String> {
    if progress.is_some_and(|value| !(0..=i32::MAX as i64).contains(&value)) {
        return Err("Progress must be between 0 and 2147483647".into());
    }
    if score.is_some_and(|value| !value.is_finite() || !(0.0..=100.0).contains(&value)) {
        return Err("Score must be between 0 and 100".into());
    }
    if repeat.is_some_and(|value| !(0..=1000).contains(&value)) {
        return Err("Rewatches must be between 0 and 1000".into());
    }
    Ok(())
}

/// If expected no longer matches, skip the write and return the current entry.
pub async fn set_progress(
    media_id: i64,
    progress: i64,
    expected: Option<i64>,
    state: &AppState,
) -> Result<ListEntry, String> {
    let (outcome, origin) =
        set_progress_inner_with_origin(state, media_id, progress, expected, None).await?;
    let (ControlFlow::Continue(entry) | ControlFlow::Break(entry)) = outcome;
    crate::sync_queue::publish_from(state, origin, &entry);
    Ok(entry)
}

fn progress_changed(expected: i64, actual: i64) -> String {
    format!("Progress changed from {expected} to {actual}. Review this entry before saving.")
}

/// Caller holds remote_lock through the lookup and save.
async fn check_remote_progress<'a>(
    state: &'a AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    mut write: tokio::sync::MutexGuard<'a, ()>,
    entry: &ListEntry,
    identity: &crate::EntryIdentity,
) -> Result<
    (
        tokio::sync::MutexGuard<'a, ()>,
        ControlFlow<ListEntry, Option<String>>,
    ),
    String,
> {
    let media_id = entry.media_id;
    let Some(account) = origin.account_id else {
        return Ok((write, ControlFlow::Continue(None)));
    };
    // Existing queued edits check their baseline on replay.
    if state
        .db
        .pending_change(account, media_id)
        .map_err(|e| e.to_string())?
        .is_some_and(|pending| !pending.needs_cleanup_only())
    {
        return Ok((write, ControlFlow::Continue(None)));
    }
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let format = state.cached_score_format()?;
    drop(write);
    let result = match crate::sync_queue::verify_write_account(state, origin, &al, account).await {
        Ok(()) => {
            al.entry_by_media_id_with_episodes(media_id, format.as_deref())
                .await
        }
        Err(error) => Err(error),
    };
    write = state.entry_lock.lock().await;
    check_write_origin(state, origin, token)?;
    let current = crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    match current {
        None => return Err("the entry is no longer on your list".into()),
        Some(current) if !identity.matches(&current) || current.progress != entry.progress => {
            return Ok((write, ControlFlow::Break(current)));
        }
        Some(_) => {}
    }
    if state
        .db
        .pending_change(account, media_id)
        .map_err(|e| e.to_string())?
        .is_some_and(|pending| !pending.needs_cleanup_only())
    {
        return Err("Your AniList entry changed. Review before saving.".into());
    }
    let (remote, total) = match result {
        Ok(pair) => pair,
        Err(error) if anilist::media_not_found(&error) => {
            let intent = write_origin_guard(state, origin, token)?;
            crate::sync_queue::mark_media_missing_from(state, origin, intent, media_id, true)
                .map_err(|e| e.to_string())?;
            return Err(MEDIA_GONE.into());
        }
        Err(error) if anilist::is_retryable(&error) => {
            return Ok((write, ControlFlow::Continue(Some(error.to_string()))));
        }
        Err(error) => return Err(write_err(state, origin, token, &error)),
    };
    let remote = remote.map(|saved| {
        let mut remote = crate::sync_queue::remote_entry(media_id, saved);
        if remote.id == entry.id {
            remote.queued_creation.clone_from(&entry.queued_creation);
        }
        remote
    });
    let intent = write_origin_guard(state, origin, token)?;
    state
        .db
        .durable_write_with_episode_total(media_id, total, |tx| match &remote {
            Some(entry) => Db::write_entry(tx, entry),
            None => Db::delete_entry_from(tx, media_id),
        })
        .map_err(|e| e.to_string())?;
    drop(intent);
    state.refresh_matchers();
    let Some(mut remote) = remote else {
        state.clear_tracking_prompt_for_media(origin, media_id);
        state.emit_from(
            origin,
            crate::EventKind::PendingChanged(Some(vec![media_id])),
        );
        return Err("the entry is no longer on your list".into());
    };
    if !identity.matches(&remote) || remote.progress != entry.progress {
        remote.media = state.db.get_media(media_id).map_err(|e| e.to_string())?;
        state.clear_tracking_prompt_if_advanced(origin, &remote);
        return Ok((write, ControlFlow::Break(remote)));
    }
    Ok((write, ControlFlow::Continue(None)))
}

fn queue_after_progress_lookup(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    media_id: i64,
    patch: crate::sync_queue::Patch,
    entry: Option<ListEntry>,
    error: String,
) -> Result<ListEntry, String> {
    let intent = write_origin_guard(state, origin, token)?;
    let (account, mut pending, _) =
        crate::sync_queue::prepare_entry(state, media_id, patch, None, entry.as_ref())
            .map_err(|e| e.to_string())?
            .ok_or(AUTH_REPLACED)?;
    if !pending.conflict {
        pending.error = Some(error);
    }
    crate::sync_queue::commit_pending_projection(state, origin, intent, account, &pending, entry)
}

impl crate::Core {
    /// A baseline conflict breaks with the current entry and skips the write.
    pub async fn set_list_progress(
        &self,
        media_id: i64,
        progress: i64,
        expected: i64,
        account_id: Option<i64>,
        identity: crate::EntryIdentity,
    ) -> Result<ControlFlow<ListEntry, ListEntry>, String> {
        let (outcome, origin) = set_progress_inner_with_origin(
            &self.state,
            media_id,
            progress,
            Some(expected),
            Some((account_id, identity)),
        )
        .await?;
        if let ControlFlow::Continue(entry) = &outcome {
            crate::sync_queue::publish_from(&self.state, origin, entry);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
pub async fn set_progress_inner(
    state: &AppState,
    media_id: i64,
    progress: i64,
    expected: Option<i64>,
) -> Result<ListEntry, String> {
    set_progress_inner_with_origin(state, media_id, progress, expected, None)
        .await
        .map(|(ControlFlow::Continue(entry) | ControlFlow::Break(entry), _)| entry)
}

async fn set_progress_inner_with_origin(
    state: &AppState,
    media_id: i64,
    progress: i64,
    expected: Option<i64>,
    target: Option<(Option<i64>, crate::EntryIdentity)>,
) -> Result<(ControlFlow<ListEntry, ListEntry>, crate::EventOrigin), String> {
    let (saved, origin) =
        save_progress_with_cleanup(state, media_id, progress, expected, target).await?;
    Ok((saved.finish()?, origin))
}

pub(crate) async fn save_progress_with_cleanup(
    state: &AppState,
    media_id: i64,
    progress: i64,
    expected: Option<i64>,
    target: Option<(Option<i64>, crate::EntryIdentity)>,
) -> Result<
    (
        SaveOutcome<ControlFlow<ListEntry, ListEntry>>,
        crate::EventOrigin,
    ),
    String,
> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let mut write = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    let cur = crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    // A missing row was deleted. Never recreate it from a buffered edit.
    let Some(entry) = cur else {
        return Err("the entry is no longer on your list".to_string());
    };
    if let Some((account_id, identity)) = &target {
        if *account_id != origin.account_id || !identity.matches(&entry) {
            return Err("Your AniList entry changed. Review before saving.".into());
        }
    }
    if let Some(exp) = expected {
        if entry.progress != exp {
            let mut entry = entry;
            entry.media = state.db.get_media(media_id).map_err(|e| e.to_string())?;
            return Ok((ControlFlow::Break(entry).into(), origin));
        }
    }
    let lookup_error = if let Some((_, identity)) = target.as_ref() {
        let outcome;
        (write, outcome) =
            check_remote_progress(state, origin, &expected_token, write, &entry, identity).await?;
        match outcome {
            ControlFlow::Break(current) => return Ok((ControlFlow::Break(current).into(), origin)),
            ControlFlow::Continue(error) => error,
        }
    } else {
        None
    };
    let w = compute_set_progress(state, media_id, progress)?;
    crate::sync_queue::validate_progress_edit(state, media_id, Some(progress), Some(w.progress))
        .map_err(|e| e.to_string())?;
    let automatic_completion = (w.send_status && w.status == "COMPLETED")
        .then(|| crate::sync_queue::AutomaticCompletion::new(None));
    let patch = crate::sync_queue::Patch {
        status: w.send_status.then_some(w.status),
        progress: Some(w.progress),
        repeat: w.send_repeat.then_some(w.repeat),
        automatic_completion,
        ..Default::default()
    };
    validate_entry_values(patch.progress, patch.score, patch.repeat)?;
    let entry = if let Some(error) = lookup_error {
        queue_after_progress_lookup(
            state,
            origin,
            &expected_token,
            media_id,
            patch,
            Some(entry),
            error,
        )?
        .into()
    } else {
        save_entry_unlocked(state, origin, media_id, patch, EntrySave::Manual, write).await?
    };
    state.clear_tracking_prompt_if_advanced(origin, &entry.value);
    Ok((
        SaveOutcome {
            value: ControlFlow::Continue(entry.value),
            cleanup: entry.cleanup,
        },
        origin,
    ))
}

pub(crate) async fn confirm_tracking_prompt(
    event: crate::Event,
    displayed_target: i64,
    state: &AppState,
) -> Result<(), String> {
    let prompt = match &event.kind {
        crate::EventKind::TrackingPrompt(prompt) | crate::EventKind::TrackingAsk(prompt) => {
            prompt.clone()
        }
        _ => return Err("Playback prompt is no longer current.".into()),
    };
    if !state.event_is_current(&event) {
        return Err("Playback prompt is no longer current.".into());
    }
    let origin = crate::EventOrigin {
        generation: event.generation,
        account_id: event.account_id,
    };
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let _write = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    if !state.event_is_current(&event) {
        return Err("Playback prompt is no longer current.".into());
    }
    let (offered_identity, watched) = {
        let retained = state.last_tracking_prompt.lock();
        let Some(retained) = retained
            .as_ref()
            .filter(|retained| same_tracking_prompt(&retained.event, &event))
        else {
            return Err("Playback prompt is no longer current.".into());
        };
        (retained.entry_identity.clone(), retained.watched.clone())
    };
    let entry = crate::sync_queue::current_entry(state, prompt.media_id)
        .map_err(|e| e.to_string())?
        .filter(|entry| entry.progress < prompt.episode && prompt.progress < prompt.episode);
    let Some(entry) = entry else {
        state.take_tracking_prompt(&event);
        return Ok(());
    };
    if offered_identity
        .as_ref()
        .is_none_or(|identity| !identity.matches(&entry))
    {
        state.take_tracking_prompt(&event);
        return Err(PROMPT_CHANGED.into());
    }
    let total = state
        .db
        .episode_total(prompt.media_id)
        .map_err(|e| e.to_string())?;
    let w = progress_for_total(Some(&entry), total, prompt.episode);
    if w.progress != displayed_target {
        return Err(PROMPT_CHANGED.into());
    }
    if w.progress <= entry.progress {
        state.take_tracking_prompt(&event);
        return Ok(());
    }
    crate::sync_queue::validate_progress_edit(
        state,
        prompt.media_id,
        Some(prompt.episode),
        Some(w.progress),
    )
    .map_err(|e| e.to_string())?;
    let saved = save_entry_unlocked(
        state,
        origin,
        prompt.media_id,
        crate::sync_queue::Patch {
            status: w.send_status.then_some(w.status),
            progress: Some(w.progress),
            repeat: w.send_repeat.then_some(w.repeat),
            ..Default::default()
        },
        EntrySave::Prompt {
            event: &event,
            episode: prompt.episode,
            total,
        },
        _write,
    )
    .await?;
    if let Some(watched) = watched.filter(|_| saved.value.progress >= prompt.episode) {
        let _write = state.entry_lock.lock().await;
        if let Some(watched) = watched.lock().as_ref() {
            watched.record(state, origin);
        }
    }
    state.take_tracking_prompt(&event);
    crate::sync_queue::publish_from(state, origin, &saved.finish()?);
    Ok(())
}

#[cfg(test)]
pub(crate) async fn watcher_set_progress(
    state: &AppState,
    media_id: i64,
    episode: i64,
    expected_token: Option<&str>,
) -> Result<Option<ListEntry>, String> {
    let Some(entry) =
        crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    watcher_set_progress_from(
        state,
        state.origin(),
        media_id,
        episode,
        expected_token,
        &entry.identity(),
        &|| Ok(true),
    )
    .await
    .and_then(|outcome| match outcome {
        WatcherProgress::Saved(entry) => entry.finish().map(Some),
        _ => Ok(None),
    })
}

pub(crate) enum WatcherProgress {
    Rejected,
    AlreadyReached(ListEntry),
    Saved(SaveOutcome<ListEntry>),
}

pub(crate) async fn watcher_set_progress_from(
    state: &AppState,
    origin: crate::EventOrigin,
    media_id: i64,
    episode: i64,
    expected_token: Option<&str>,
    identity: &crate::EntryIdentity,
    still_matches: PlaybackCheck<'_>,
) -> Result<WatcherProgress, String> {
    let _remote = state.remote_lock.lock().await;
    if !state.origin_is_current(origin) {
        return Ok(WatcherProgress::Rejected);
    }
    let _write = state.entry_lock.lock().await;
    if expected_token.is_none()
        || state.anilist.lock().token().as_deref() != expected_token
        || !state.origin_is_current(origin)
        || !still_matches()?
    {
        return Ok(WatcherProgress::Rejected);
    }
    let Some(cur) = crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?
    else {
        return Ok(WatcherProgress::Rejected);
    };
    if !identity.matches(&cur) {
        return Ok(WatcherProgress::Rejected);
    }
    if episode <= cur.progress {
        return Ok(WatcherProgress::AlreadyReached(cur));
    }
    if state
        .db
        .episode_total(media_id)
        .map_err(|e| e.to_string())?
        .is_some_and(|total| episode > total)
    {
        return Err(EPISODE_EXCEEDS_TOTAL.into());
    }
    let w = compute_set_progress(state, media_id, episode)?;
    let entry = save_entry_unlocked(
        state,
        origin,
        media_id,
        crate::sync_queue::Patch {
            status: w.send_status.then_some(w.status),
            progress: Some(w.progress),
            repeat: w.send_repeat.then_some(w.repeat),
            ..Default::default()
        },
        EntrySave::AutomaticPlayback {
            episode,
            still_matches,
        },
        _write,
    )
    .await?;
    state.clear_tracking_prompt_if_advanced(origin, &entry.value);
    Ok(WatcherProgress::Saved(entry))
}

pub(crate) fn playback_fields(
    base: &ListEntry,
    total: Option<i64>,
    episode: i64,
) -> (Option<String>, Option<i64>) {
    let revised = progress_for_total(Some(base), total, episode);
    (
        revised.send_status.then_some(revised.status),
        revised.send_repeat.then_some(revised.repeat),
    )
}

pub(crate) const EPISODE_EXCEEDS_TOTAL: &str =
    "Detected episode exceeds this show’s total. Adjust its episode offset in Library.";

/// Send status and repeat only when changed to preserve edits made outside Kurisu.
struct ProgressWrite {
    status: String,
    progress: i64,
    repeat: i64,
    send_status: bool,
    send_repeat: bool,
}

fn at_last_episode(total: Option<i64>, progress: i64) -> bool {
    total == Some(progress) && progress > 0
}

/// Caller must hold entry_lock. Overshooting the total clamps progress without completing.
fn compute_set_progress(
    state: &AppState,
    media_id: i64,
    progress: i64,
) -> Result<ProgressWrite, String> {
    let cur = crate::sync_queue::current_entry(state, media_id).map_err(|e| e.to_string())?;
    let total = state
        .db
        .episode_total(media_id)
        .map_err(|e| e.to_string())?;
    Ok(progress_for_total(cur.as_ref(), total, progress))
}

fn progress_for_total(cur: Option<&ListEntry>, total: Option<i64>, progress: i64) -> ProgressWrite {
    let requested = progress.max(0);
    let overshot = total.is_some_and(|t| requested > t);
    let mut progress = requested;
    if let Some(t) = total {
        progress = progress.min(t);
    }
    let prev_status = cur.map(|e| e.status.as_str()).unwrap_or("");
    let prev_progress = cur.map(|e| e.progress).unwrap_or(0);
    let prev_repeat = cur.map(|e| e.repeat).unwrap_or(0);
    let at_end = at_last_episode(total, progress);
    let (status, repeat) = if overshot {
        (prev_status, prev_repeat)
    } else if at_end && prev_status == "REPEATING" && prev_progress < progress {
        (
            ListStatus::Completed.as_str(),
            prev_repeat.saturating_add(1).min(1000),
        )
    } else if at_end {
        (ListStatus::Completed.as_str(), prev_repeat)
    } else if prev_status.is_empty()
        || reopens_completed(cur, total, progress)
        || (progress > 0 && prev_status == "PLANNING")
    {
        (ListStatus::Current.as_str(), prev_repeat)
    } else {
        (prev_status, prev_repeat)
    };
    let status = if status.is_empty() {
        ListStatus::Current.as_str()
    } else {
        status
    };
    ProgressWrite {
        status: status.to_string(),
        progress,
        repeat,
        send_status: status != prev_status,
        send_repeat: repeat != prev_repeat,
    }
}

#[cfg(test)]
async fn delete_entry_cmd(media_id: i64, state: &AppState) -> Result<(), String> {
    delete_entry_target(media_id, None, state).await
}

impl crate::Core {
    pub async fn delete_editor_entry(
        &self,
        media_id: i64,
        target: crate::EntryEditTarget,
    ) -> Result<(), String> {
        delete_entry_target(media_id, Some(target), &self.state).await
    }
}

async fn delete_entry_target(
    media_id: i64,
    target: Option<crate::EntryEditTarget>,
    state: &AppState,
) -> Result<(), String> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let _write = state.entry_lock.lock().await;
    require_write_session(state, &expected_token)?;
    if !state.origin_is_current(origin) {
        return Err("Account changed".into());
    }
    drop(_write);
    delete_entry_with_target(media_id, true, state, origin, target, None)
        .await
        .map_err(String::from)
}

/// Caller holds remote_lock through deletion and durable acknowledgement.
pub(crate) async fn delete_entry_unlocked(
    pending: &crate::sync_queue::Pending,
    explicit: bool,
    state: &AppState,
    origin: crate::EventOrigin,
) -> Result<(), crate::sync_queue::EntryFlushError> {
    delete_entry_with_target(
        pending.media_id,
        explicit,
        state,
        origin,
        None,
        Some(pending),
    )
    .await
}

async fn delete_entry_with_target(
    media_id: i64,
    explicit: bool,
    state: &AppState,
    origin: crate::EventOrigin,
    target: Option<crate::EntryEditTarget>,
    retry: Option<&crate::sync_queue::Pending>,
) -> Result<(), crate::sync_queue::EntryFlushError> {
    use crate::sync_queue::EntryFlushError;

    let mut write_guard = state.entry_lock.lock().await;
    if !state.origin_is_current(origin) {
        return Err(EntryFlushError::Batch("Account changed".into()));
    }
    if !state.anilist.lock().has_token() {
        return Err(EntryFlushError::Batch("not authenticated".into()));
    }
    let owner = entry_account(state, origin)?;
    check_editor_account(target.as_ref(), owner)?;
    let entry = state.db.get_entry(media_id).map_err(|e| e.to_string())?;
    let account = origin.account_id;
    let queued = account
        .map(|account| state.db.pending_change(account, media_id))
        .transpose()
        .map_err(|e| e.to_string())?
        .flatten();
    if let Some(expected) = retry {
        if queued.as_ref().is_none_or(|current| {
            !current.deleting
                || current.deletion_id != expected.deletion_id
                || current.conflict != expected.conflict
        }) {
            return Err(REMOVAL_CHANGED.to_string().into());
        }
    }
    let editor_id = match target.as_ref().map(|target| &target.identity) {
        Some(crate::EntryIdentity::Unverified) => {
            return Err(EDITOR_ENTRY_UNVERIFIED.to_string().into())
        }
        Some(identity @ crate::EntryIdentity::Remote(id))
            if entry.as_ref().is_none_or(|entry| identity.matches(entry)) =>
        {
            Some(*id)
        }
        Some(identity @ crate::EntryIdentity::Queued(key)) => match entry.as_ref() {
            Some(entry) if identity.matches(entry) && entry.id.is_some() => entry.id,
            Some(entry)
                if identity.matches(entry)
                    && queued.as_ref().is_some_and(|pending| {
                        pending.base.is_none()
                            && pending.deletion_id.is_none()
                            && pending.patch.creation_key.as_ref() == Some(key)
                    }) =>
            {
                None
            }
            _ => return Err(EDITOR_ENTRY_CHANGED.to_string().into()),
        },
        Some(_) => return Err(EDITOR_ENTRY_CHANGED.to_string().into()),
        None => None,
    };
    if let (Some(account), Some(queued)) = (account, &queued) {
        if (retry.is_some() || target.is_some())
            && !crate::sync_queue::overlay_allowed(state, account, queued, entry.as_ref())
                .map_err(|e| e.to_string())?
        {
            return if explicit && retry.is_some() {
                Err(REMOVAL_CHANGED.to_string().into())
            } else if explicit {
                Err(EDITOR_ENTRY_CHANGED.to_string().into())
            } else {
                Ok(())
            };
        }
    }
    let mut deletion = queued.clone().unwrap_or(crate::sync_queue::Pending {
        media_id,
        deleting: false,
        deletion_id: None,
        base: entry.clone(),
        patch: Default::default(),
        error: None,
        conflict: false,
        missing_media: false,
        score_format: None,
        playback: false,
        base_score_format: None,
        rejected_progress: None,
        retry_error: None,
        rejected_total: None,
    });
    deletion.deleting = true;
    deletion.conflict = false;
    deletion.error = None;
    deletion.retry_error = None;
    if target.is_some() {
        deletion.deletion_id = editor_id;
    } else if retry.is_none() {
        deletion.deletion_id = entry
            .as_ref()
            .and_then(|entry| entry.id)
            .or(deletion.deletion_id);
    }
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    let token = al.token();
    if explicit {
        drop(write_guard);
        crate::sync_queue::confirm_write_account(state, origin, &al, owner).await?;
        write_guard = state.entry_lock.lock().await;
        check_write_origin(state, origin, &token)?;
    }
    let restore_previous = |account| match &queued {
        Some(previous) => state.db.put_pending(account, previous),
        None => state.db.remove_pending(account, media_id),
    };
    let mut staged = false;
    let mut staged_absence = false;
    let mut confirmed_removed = false;
    let mut retain_failure = false;
    let mut unsent = false;
    let mut could_have_deleted = false;
    let mut replacement = None;
    let score_format = state.cached_score_format()?;
    let mut record_delete = |result: anyhow::Result<bool>| {
        match &result {
            Ok(deleted) => could_have_deleted |= deleted,
            Err(error) => {
                unsent = error.is::<anilist::UnsentRequest>();
                could_have_deleted |= !unsent && anilist::is_retryable(error);
            }
        }
        result
    };
    let result = async {
        let mut write = write_guard;
        let original_target = deletion.deletion_id;
        let verify_absent_cache = target.is_some() && entry.is_none();
        let lookup = if let Some(id) = deletion.deletion_id.filter(|_| !verify_absent_cache) {
            Ok(Some(id))
        } else if explicit || entry.is_some() || queued.is_some() {
            drop(write);
            let result = al
                .entry_by_media_id(media_id, score_format.as_deref())
                .await;
            write = state.entry_lock.lock().await;
            check_write_origin(state, origin, &token).map_err(anyhow::Error::msg)?;
            match result {
                Ok(Some(remote)) if target.is_some() && editor_id != Some(remote.id) => {
                    anyhow::bail!(EDITOR_ENTRY_CHANGED);
                }
                Ok(Some(remote)) if retry.is_some() => {
                    replacement = Some(remote);
                    anyhow::bail!(EDITOR_ENTRY_CHANGED);
                }
                Ok(Some(remote)) => {
                    deletion.deletion_id = Some(remote.id);
                    Ok(Some(remote.id))
                }
                Ok(None) => {
                    confirmed_removed = true;
                    Ok(None)
                }
                Err(e) if anilist::media_not_found(&e) => {
                    confirmed_removed = true;
                    Ok(None)
                }
                Err(e) => Err(e),
            }
        } else {
            Ok(None)
        };
        let id = lookup.inspect_err(|_| {
            retain_failure = true;
        })?;
        let Some(id) = id else {
            if let Some(account) = account.filter(|_| {
                queued
                    .as_ref()
                    .is_some_and(|pending| !pending.deleting && !pending.needs_cleanup_only())
            }) {
                let _intent =
                    write_origin_guard(state, origin, &token).map_err(anyhow::Error::msg)?;
                state.db.put_pending(account, &deletion)?;
                staged_absence = true;
            }
            return Ok(());
        };
        let intent = write_origin_guard(state, origin, &token).map_err(anyhow::Error::msg)?;
        if let Some(account) = account {
            // Supersede old add intent before a request can have a remote effect.
            if let Err(error) = state.db.put_pending(account, &deletion) {
                if deletion.deletion_id != original_target {
                    deletion.deletion_id = original_target;
                    retain_failure = true;
                }
                return Err(error);
            }
            staged = true;
        }
        drop(intent);
        if staged {
            state.emit_from(
                origin,
                crate::EventKind::PendingChanged(Some(vec![media_id])),
            );
        }
        drop(write);
        if record_delete(al.delete_entry(id).await)? {
            confirmed_removed = true;
        } else {
            let result = al
                .entry_by_media_id(media_id, score_format.as_deref())
                .await;
            match result {
                Ok(Some(live)) => {
                    if live.id != id {
                        replacement = Some(live);
                        anyhow::bail!(EDITOR_ENTRY_CHANGED);
                    }
                    check_write_origin(state, origin, &token).map_err(anyhow::Error::msg)?;
                    if !record_delete(al.delete_entry(id).await)? {
                        anyhow::bail!("AniList did not confirm removal. Try again.");
                    }
                    confirmed_removed = true;
                }
                Ok(None) => {
                    confirmed_removed = true;
                }
                Err(e) if anilist::media_not_found(&e) => {
                    confirmed_removed = true;
                }
                Err(e) => return Err(e),
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let _write = state.entry_lock.lock().await;
    if let Err(error) = result {
        if let (Some(account), Some(remote)) = (account, replacement) {
            let entry = crate::sync_queue::remote_entry(media_id, remote);
            crate::sync_queue::cache_entry_replacement(
                state,
                origin,
                &token,
                account,
                &deletion,
                Some(&entry),
            )?;
            return Err(REMOVAL_CHANGED.to_string().into());
        }
        let auth_rejected = anilist::is_auth_rejection(&error);
        let mut settle = |replaced: bool| {
            let Some(account) = account.filter(|_| staged || retain_failure && !replaced) else {
                return Ok(false);
            };
            if auth_rejected && !replaced && !could_have_deleted {
                if let Some(previous) = queued.as_ref().filter(|pending| pending.deleting) {
                    let mut retained = previous.clone();
                    retained.record_retry_error(SESSION_EXPIRED);
                    state.db.put_pending(account, &retained)?;
                    return Ok(true);
                }
                if staged {
                    restore_previous(account).or_else(|restore_error| {
                        deletion.conflict = true;
                        deletion.error = Some(SESSION_EXPIRED.into());
                        state.db.put_pending(account, &deletion)?;
                        Err(restore_error)
                    })?;
                    return Ok(true);
                }
                return Ok(false);
            }
            if staged && (unsent || replaced && !could_have_deleted) {
                restore_previous(account).or_else(|restore_error| {
                    deletion.conflict = true;
                    deletion.error = Some(error.to_string());
                    state.db.put_pending(account, &deletion)?;
                    Err(restore_error)
                })?;
            } else {
                deletion.conflict = true;
                deletion.error = Some(format!("{} {error}", crate::sync_queue::REMOVAL_REVIEW));
                state.db.put_pending_with_retry_position(
                    account,
                    &deletion,
                    !explicit && !replaced && anilist::is_entry_retry_error(&error),
                )?;
            }
            Ok(true)
        };
        let (settlement, failure) = if auth_rejected {
            match clear_rejected_session_after(state, origin, &token, || settle(false)) {
                Some((result, failure)) => (result, failure.message().to_string().into()),
                None => (settle(true), EntryFlushError::Batch(AUTH_REPLACED.into())),
            }
        } else {
            let intent = write_origin_guard(state, origin, &token);
            let result = settle(intent.is_err());
            let failure = match intent {
                Ok(_) => EntryFlushError::from_remote(&error, error.to_string()),
                Err(error) => error.into(),
            };
            (result, failure)
        };
        if settlement.map_err(|e: anyhow::Error| e.to_string())? {
            state.emit_from(
                origin,
                crate::EventKind::PendingChanged(Some(vec![media_id])),
            );
        }
        return Err(failure);
    }
    let origin_result = write_origin_guard(state, origin, &token);
    if let Err(origin_error) = &origin_result {
        if !confirmed_removed {
            return Err(origin_error.clone().into());
        }
        // Settle a confirmed removal before a waiting auth change takes remote_lock.
        if !write_session_account_matches(state, origin, &token) {
            if let Some(account) = account {
                state
                    .db
                    .remove_pending(account, media_id)
                    .map_err(|e| e.to_string())?;
            }
            return Err(origin_error.clone().into());
        }
    }
    if let Err(error) = state.db.durable_write(|tx| {
        Db::delete_entry_from(tx, media_id)?;
        if let Some(account) = account {
            Db::delete_pending_from(tx, account, media_id)?;
        }
        Ok(())
    }) {
        if staged_absence {
            if let Ok(intent) = origin_result {
                drop(intent);
                state.emit_from(
                    origin,
                    crate::EventKind::PendingChanged(Some(vec![media_id])),
                );
            }
        }
        return Err(error.to_string().into());
    }
    match origin_result {
        Ok(intent) => {
            drop(intent);
            state.clear_tracking_prompt_for_media(origin, media_id);
            state.refresh_matchers();
            state.emit_from(
                origin,
                crate::EventKind::PendingChanged(Some(vec![media_id])),
            );
            Ok(())
        }
        Err(origin_error) => {
            state.refresh_matchers();
            Err(origin_error.into())
        }
    }
}

pub async fn get_library_folders(state: &AppState) -> Result<Vec<String>, String> {
    get_library_folders_inner(state).await
}

async fn library_db_work<T: Send + 'static>(
    db: Arc<Db>,
    work: impl FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || work(&db))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

async fn library_write<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(&Db, Option<Arc<Vec<recognize::Matcher>>>) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    let intent = *state.auth_intent.borrow();
    let expected_token = state.anilist.lock().token();
    let entry = state.entry_lock.clone().lock_owned().await;
    state.check_auth_intent(intent)?;
    check_write_session(state, &expected_token)?;
    let matchers = expected_token.map(|_| state.matchers.lock().clone());
    let db = state.db.clone();
    persist(entry, None, move || {
        work(&db, matchers).map_err(|e| e.to_string())
    })
    .await
}

async fn get_library_folders_inner(state: &AppState) -> Result<Vec<String>, String> {
    library_db_work(state.db.clone(), library::get_folders).await
}

pub async fn add_library_folder(path: String, state: &AppState) -> Result<Vec<String>, String> {
    add_library_folder_inner(path, state).await
}

async fn add_library_folder_inner(path: String, state: &AppState) -> Result<Vec<String>, String> {
    library_write(state, move |db, _| library::add_folder(db, &path)).await
}

pub async fn remove_library_folder(path: String, state: &AppState) -> Result<Vec<String>, String> {
    remove_library_folder_inner(path, state).await
}

async fn remove_library_folder_inner(
    path: String,
    state: &AppState,
) -> Result<Vec<String>, String> {
    library_write(state, move |db, _| library::remove_folder(db, &path)).await
}

pub async fn scan_library(state: &AppState) -> Result<LibraryScan, String> {
    scan_library_inner(state, || {}).await
}

async fn scan_library_inner(
    state: &AppState,
    checkpoint: impl Fn() + Send + 'static,
) -> Result<LibraryScan, String> {
    let intent = *state.auth_intent.borrow();
    let expected_token = state.anilist.lock().token();
    let (folders, bindings, account, matchers) = {
        let _entry = state.entry_lock.lock().await;
        state.check_auth_intent(intent)?;
        check_write_session(state, &expected_token)?;
        let (folders, bindings, account) = library_db_work(state.db.clone(), |db| {
            Ok((
                library::get_folders(db)?,
                library::get_bindings(db)?,
                crate::sync_queue::account_id(db),
            ))
        })
        .await?;
        (folders, bindings, account, state.matchers.lock().clone())
    };
    let cache = state.library_cache.clone();
    let db = state.db.clone();
    let (owner, _lifetime) = tokio::sync::oneshot::channel::<()>();
    let (scan, updated, current_account) = tokio::task::spawn_blocking(move || {
        if owner.is_closed() {
            return None;
        }
        let mut updated = cache.lock().clone();
        let scan = updated.scan_cancellable(&folders, &matchers, &bindings, &|| {
            checkpoint();
            owner.is_closed()
        })?;
        Some((scan, updated, crate::sync_queue::account_id(&db)))
    })
    .await
    .map_err(|e| e.to_string())?
    .ok_or("Library scan cancelled")?;
    state.check_auth_intent(intent)?;
    check_write_session(state, &expected_token)?;
    if current_account != account {
        return Err("Your AniList account changed. Try again.".into());
    }
    *state.library_cache.lock() = updated;
    Ok(scan)
}

pub async fn bind_library_path(
    path: String,
    media_id: i64,
    episode_offset: Option<i64>,
    scope: library::LibraryBindingScope,
    state: &AppState,
) -> Result<(), String> {
    bind_library_path_checked(path, media_id, episode_offset, scope, None, state).await
}

pub(crate) async fn bind_library_path_checked(
    path: String,
    media_id: i64,
    episode_offset: Option<i64>,
    scope: library::LibraryBindingScope,
    expected_owner: Option<i64>,
    state: &AppState,
) -> Result<(), String> {
    library_write(state, move |db, matchers| {
        let Some(matchers) = matchers else {
            return Err(anyhow::anyhow!("only shows on your list can be linked"));
        };
        if db.get_entry(media_id)?.is_none() {
            return Err(anyhow::anyhow!("only shows on your list can be linked"));
        }
        if !matchers.iter().any(|matcher| matcher.media_id == media_id) {
            return Err(anyhow::anyhow!(
                "Show details are unavailable. Refresh your list and try again."
            ));
        }
        library::bind_scoped_path(
            db,
            &path,
            scope,
            media_id,
            episode_offset.unwrap_or(0),
            expected_owner,
        )
    })
    .await
}

pub async fn library_binding_for(path: String, state: &AppState) -> Result<Option<i64>, String> {
    library_binding_for_inner(path, state).await
}

async fn library_binding_for_inner(path: String, state: &AppState) -> Result<Option<i64>, String> {
    library_db_work(state.db.clone(), move |db| {
        library::binding_for_exact(db, &path).map(|binding| binding.map(|b| b.media_id))
    })
    .await
}

pub async fn library_binding_details(
    path: String,
    state: &AppState,
) -> Result<Option<library::LibraryBinding>, String> {
    library_binding_details_inner(path, state).await
}

async fn library_binding_details_inner(
    path: String,
    state: &AppState,
) -> Result<Option<library::LibraryBinding>, String> {
    let expected_token = state.anilist.lock().token();
    let _write = state.entry_lock.lock().await;
    check_write_session(state, &expected_token)?;
    if expected_token.is_none() {
        return Ok(None);
    }
    let matchers = state.matchers.lock().clone();
    library_db_work(state.db.clone(), move |db| {
        library::effective_binding(db, &path, &matchers)
    })
    .await
}

pub async fn get_watch_history(
    limit: Option<i64>,
    before: Option<i64>,
    state: &AppState,
) -> Result<Vec<crate::sync_queue::WatchHistoryItem>, String> {
    get_watch_history_inner(limit, before, state).await
}

async fn get_watch_history_inner(
    limit: Option<i64>,
    before: Option<i64>,
    state: &AppState,
) -> Result<Vec<crate::sync_queue::WatchHistoryItem>, String> {
    let expected_token = state.anilist.lock().token();
    let _write = state.entry_lock.lock().await;
    check_write_session(state, &expected_token)?;
    if expected_token.is_none() {
        return Ok(vec![]);
    }
    library_db_work(state.db.clone(), move |db| {
        let Some(account) = crate::sync_queue::account_id(db) else {
            return Ok(vec![]);
        };
        db.watch_history(account, limit.unwrap_or(50).clamp(1, 100), before)
    })
    .await
}

pub async fn unbind_library_media(media_id: i64, state: &AppState) -> Result<(), String> {
    unbind_library_media_inner(media_id, state).await
}

async fn unbind_library_media_inner(media_id: i64, state: &AppState) -> Result<(), String> {
    library_write(state, move |db, _| library::unbind_media(db, media_id)).await
}

#[cfg(test)]
#[path = "library_command_tests.rs"]
mod library_command_tests;

pub fn get_rss_feeds(state: &AppState) -> Result<Vec<String>, String> {
    rss::get_feeds(&state.db).map_err(|e| e.to_string())
}

pub fn add_rss_feed(url: String, state: &AppState) -> Result<Vec<String>, String> {
    rss::add_feed(&state.db, &url).map_err(|e| e.to_string())
}

pub fn remove_rss_feed(url: String, state: &AppState) -> Result<Vec<String>, String> {
    rss::remove_feed(&state.db, &url).map_err(|e| e.to_string())
}

pub async fn fetch_torrents(state: &AppState) -> Result<TorrentFetch, String> {
    let read = rss::read_feeds(&state.db).map_err(|e| e.to_string())?;
    if read.feeds.is_empty() {
        return Ok(TorrentFetch::default());
    }
    let fetched = rss::fetch_all(&read.feeds)
        .await
        .map_err(|e| e.to_string())?;
    let failures = fetched.failures;
    let raw = fetched.items;
    let seen = crate::show_torrents::Seen::read(&state.db).map_err(|e| e.to_string())?;
    let (matchers, progress_by_id, total_by_id) = {
        let _guard = state.entry_lock.lock().await;
        let matchers = if state.anilist.lock().has_token() {
            state.matchers.lock().clone()
        } else {
            Arc::new(Vec::new())
        };
        let (progress_by_id, total_by_id): (
            std::collections::HashMap<i64, i64>,
            std::collections::HashMap<i64, Option<i64>>,
        ) = if matchers.is_empty() {
            (Default::default(), Default::default())
        } else {
            let list = state.db.entries_with_media().map_err(|e| e.to_string())?;
            let p = list.iter().map(|e| (e.media_id, e.progress)).collect();
            let t = list
                .into_iter()
                .map(|e| (e.media_id, e.media.as_ref().and_then(|m| m.episodes)))
                .collect();
            (p, t)
        };
        (matchers, progress_by_id, total_by_id)
    };
    let mut items: Vec<TorrentItem> = raw
        .into_iter()
        .map(|r| {
            let (matched, episode) = crate::show_torrents::match_feed(&matchers, &r.title);
            let (progress, total) = match matched {
                Some(m) => (
                    progress_by_id.get(&m.media_id).copied(),
                    total_by_id.get(&m.media_id).copied().flatten(),
                ),
                None => (None, None),
            };
            let was_seen = crate::show_torrents::was_seen(&r, &seen);
            // Episodes beyond the total may belong to another season, so hide new flags.
            let within_total = match (episode, total) {
                (Some(ep), Some(t)) => ep <= t,
                _ => true,
            };
            let is_new = !was_seen
                && within_total
                && matches!((episode, progress), (Some(ep), Some(p)) if ep > p);
            TorrentItem {
                media_id: matched.map(|m| m.media_id),
                matched: matched.map(|m| m.display.clone()),
                episode,
                is_new,
                seen: was_seen,
                ..crate::show_torrents::torrent_item(r)
            }
        })
        .collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.published.unwrap_or(0)));
    // A partial feed snapshot cannot establish that an old release is gone.
    if failures.is_empty() {
        let _ = read.prune_seen(&seen.carried_guids(&items));
    }
    Ok(TorrentFetch { items, failures })
}

#[cfg(test)]
#[tokio::test]
async fn rss_refresh_keeps_legacy_hashless_links_across_url_spelling_changes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let canonical = "https://example.org/a";
    let alternate = "https://EXAMPLE.org:443/a";
    let distinct = "https://example.org/b";
    for (stored, current) in [(alternate, canonical), (canonical, alternate)] {
        let state = tests::test_state();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let feed = format!("http://{}/feed", server.local_addr().unwrap());
        state
            .db
            .set_setting("rss_feeds", &serde_json::json!([feed]).to_string())
            .unwrap();
        let previous = format!("nyaa-show\u{1}{stored}");
        for guid in [
            previous.as_str(),
            "nyaa-show\u{1}https://example.org/expired",
        ] {
            state
                .db
                .0
                .lock()
                .execute("INSERT INTO rss_seen VALUES (?,0)", [guid])
                .unwrap();
        }
        let serve = async {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let items = [current, stored, distinct]
                .map(|url| {
                    format!("<item><guid>same</guid><title>Show</title><link>{url}</link></item>")
                })
                .join("");
            let body = format!("<rss><channel>{items}</channel></rss>");
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(fetch_torrents(&state), serve)
        })
        .await
        .unwrap();
        let items = result.unwrap().items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].link, current);
        assert!(items[0].seen);
        assert_eq!(items[1].link, distinct);
        assert!(!items[1].seen);
        assert_eq!(state.db.rss_seen_set().unwrap(), [previous].into());
    }
}

#[cfg(test)]
#[tokio::test]
async fn rss_refresh_does_not_prune_seen_marks_after_feed_configuration_is_restored() {
    assert_rss_refresh_keeps_seen_marks_after_feed_edits(true).await;
}

#[cfg(test)]
async fn assert_rss_refresh_keeps_seen_marks_after_feed_edits(restore: bool) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let state = Arc::new(tests::test_state());
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let original_feed = format!("http://{address}/original");
    let added_feed = format!("http://{address}/added");
    state
        .db
        .set_setting("rss_feeds", &serde_json::json!([original_feed]).to_string())
        .unwrap();
    let seen_feed = if restore { &original_feed } else { &added_feed };
    let seen_guid = format!("{seen_feed}\u{1}episode");
    state
        .db
        .0
        .lock()
        .execute("INSERT INTO rss_seen VALUES (?,0)", [&seen_guid])
        .unwrap();

    let worker = state.clone();
    let refresh = tokio::spawn(async move { fetch_torrents(&worker).await.unwrap() });
    let (socket, _) = server.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
        line.clear();
    }
    if restore {
        assert!(remove_rss_feed(original_feed.clone(), &state)
            .unwrap()
            .is_empty());
        assert_eq!(
            add_rss_feed(original_feed.clone(), &state).unwrap(),
            vec![original_feed]
        );
    } else {
        assert_eq!(
            add_rss_feed(added_feed.clone(), &state).unwrap(),
            vec![original_feed, added_feed]
        );
    }
    let body = "<rss><channel/></rss>";
    socket
        .get_mut()
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert!(refresh.await.unwrap().failures.is_empty());
    assert!(state.db.rss_seen_set().unwrap().contains(&seen_guid));
}

pub fn mark_torrents_seen(guids: Vec<String>, state: &AppState) -> Result<(), String> {
    state.db.mark_rss_seen(&guids).map_err(|e| e.to_string())
}

pub async fn search_torrents(
    query: String,
    category: Option<String>,
    filter: Option<String>,
    state: &AppState,
) -> Result<Vec<TorrentItem>, String> {
    let query = query.trim().to_string();
    if query.is_empty() || query.chars().count() > 200 {
        return Err("empty or overlong search query".to_string());
    }
    let raw = rss::search(
        &query,
        category.as_deref().unwrap_or("1_0"),
        filter.as_deref().unwrap_or("0"),
    )
    .await
    .map_err(|e| e.to_string())?;
    let seen = crate::show_torrents::Seen::read(&state.db).map_err(|e| e.to_string())?;
    Ok(crate::show_torrents::search_results(raw, &seen))
}

pub async fn find_show_torrents(
    media_id: i64,
    category: Option<String>,
    filter: Option<String>,
    state: &AppState,
) -> Result<ShowTorrents, String> {
    let (entry, matchers) = {
        let _guard = state.entry_lock.lock().await;
        if !state.anilist.lock().has_token() {
            return Err("This show is no longer on your list".to_string());
        }
        let entry = state
            .db
            .get_entry(media_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "This show is no longer on your list".to_string())?;
        (entry, state.matchers.lock().clone())
    };
    let mut result = crate::show_torrents::find(
        &entry,
        &matchers,
        category.as_deref().unwrap_or("1_0"),
        filter.as_deref().unwrap_or("0"),
    )
    .await
    .map_err(|e| e.to_string())?;
    let seen = crate::show_torrents::Seen::read(&state.db).map_err(|e| e.to_string())?;
    crate::show_torrents::restore_seen(&mut result, &seen);
    Ok(result)
}

fn cached_feature_user(state: &AppState) -> Result<User, String> {
    if !state.anilist.lock().has_token() {
        return Err("not authenticated".into());
    }
    state
        .user
        .lock()
        .clone()
        .filter(|user| anilist::valid_account_id(user.id))
        .or_else(|| state.db.cached_user().ok().flatten())
        .ok_or_else(|| "Reconnect to AniList to load your account profile".into())
}

pub async fn get_user_stats(state: &AppState) -> Result<UserStats, String> {
    get_user_stats_inner(state).await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedUserStats {
    #[serde(default)]
    owner_id: Option<i64>,
    #[serde(flatten)]
    stats: UserStats,
}

async fn get_user_stats_inner(state: &AppState) -> Result<UserStats, String> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    let user = cached_feature_user(state)?;
    check_read_account(state, user.id, &expected_token, origin.generation)?;
    let key = format!("user_stats:{}", user.id);
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    drop(_guard);
    let result = al.user_statistics(user.id).await;
    let _remote = if result.as_ref().is_err_and(anilist::is_auth_rejection) {
        Some(state.remote_lock.lock().await)
    } else {
        None
    };
    let _guard = state.entry_lock.lock().await;
    check_read_account(state, user.id, &expected_token, origin.generation)?;
    match result {
        Ok(mut stats) => {
            stats.cached_at = Some(chrono::Utc::now().timestamp());
            if let Ok(value) = serde_json::to_string(&CachedUserStats {
                owner_id: Some(user.id),
                stats: stats.clone(),
            }) {
                let _ = state.db.set_setting(&key, &value);
            }
            Ok(stats)
        }
        Err(e) if anilist::is_auth_rejection(&e) => {
            Err(write_err(state, origin, &expected_token, &e))
        }
        Err(e) => {
            let cached = state
                .db
                .get_setting(&key)
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_str::<CachedUserStats>(&v).ok())
                .filter(|cached| cached.owner_id.is_none_or(|id| id == user.id));
            match cached {
                Some(mut cached) => {
                    cached.stats.warning = Some(if cached.owner_id.is_none() {
                        format!(
                            "{e}. Cached statistics ownership has not been verified. Refresh when AniList is available."
                        )
                    } else {
                        e.to_string()
                    });
                    Ok(cached.stats)
                }
                None => Err(e.to_string()),
            }
        }
    }
}

pub async fn get_notifications_page(
    page: i64,
    state: &AppState,
) -> Result<NotificationPage, String> {
    get_notifications_page_inner(page, state).await
}

async fn notification_client(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
) -> Result<AniList, String> {
    let entry = state.entry_lock.lock().await;
    check_write_origin(state, origin, token)?;
    let account = entry_account(state, origin)?;
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    drop(entry);
    if al.verified_account() != Some(account) {
        let _remote = state.remote_lock.lock().await;
        crate::sync_queue::confirm_write_account(state, origin, &al, account).await?;
    }
    Ok(al)
}

async fn get_notifications_page_inner(
    page: i64,
    state: &AppState,
) -> Result<NotificationPage, String> {
    if !(1..=10000).contains(&page) {
        return Err("invalid page".into());
    }
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let al = notification_client(state, origin, &expected_token).await?;
    let result = al.notifications_page(page).await;
    let _remote = if result.as_ref().is_err_and(anilist::is_auth_rejection) {
        Some(state.remote_lock.lock().await)
    } else {
        None
    };
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    result.map_err(|e| write_err(state, origin, &expected_token, &e))
}

pub async fn mark_notifications_read(state: &AppState) -> Result<(), String> {
    mark_notifications_read_inner(state).await
}

async fn mark_notifications_read_inner(state: &AppState) -> Result<(), String> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let al = notification_client(state, origin, &expected_token).await?;
    let result = al.mark_notifications_read().await;
    let _remote = if result.as_ref().is_err_and(anilist::is_auth_rejection) {
        Some(state.remote_lock.lock().await)
    } else {
        None
    };
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    result.map_err(|e| write_err(state, origin, &expected_token, &e))
}

#[cfg(test)]
async fn get_entry_details(media_id: i64, state: &AppState) -> Result<EntryDetails, String> {
    get_entry_details_target(media_id, None, state).await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedEntryDetails {
    entry_id: i64,
    #[serde(flatten)]
    details: EntryDetails,
}

const ENTRY_DETAILS_MISSING: &str = "This show has no saved AniList entry yet";

fn read_cached_entry_details(db: &Db, key: &str) -> Option<CachedEntryDetails> {
    serde_json::from_str(&db.get_setting(key).ok().flatten()?).ok()
}

fn write_entry_details_cache(db: &Db, key: &str, value: &str) -> anyhow::Result<()> {
    db.durable_write(|tx| {
        let written = tx.execute(
            "INSERT OR REPLACE INTO settings (key,value) VALUES (?,?)",
            [key, value],
        )?;
        anyhow::ensure!(written == 1, "entry details cache was not written");
        Ok(())
    })
}

fn invalidate_entry_details(db: &Db, key: &str) -> Result<(), String> {
    db.durable_write(|tx| Db::delete_setting_from(tx, key))
        .or_else(|_| write_entry_details_cache(db, key, "null"))
        .map_err(|e| format!("Could not invalidate saved entry details: {e}"))
}

fn cache_entry_details(
    db: &Db,
    account: i64,
    media_id: i64,
    entry_id: i64,
    details: &EntryDetails,
) {
    if let Ok(value) = serde_json::to_string(&CachedEntryDetails {
        entry_id,
        details: details.clone(),
    }) {
        let key = format!("entry_details:{account}:{media_id}");
        if let Err(error) = write_entry_details_cache(db, &key, &value) {
            log::warn!("Could not cache entry details: {error}");
            if read_cached_entry_details(db, &key).is_some_and(|cached| cached.entry_id != entry_id)
            {
                if let Err(error) = invalidate_entry_details(db, &key) {
                    log::warn!("{error}");
                }
            }
        }
    }
}

impl crate::Core {
    pub async fn get_editor_entry_details(
        &self,
        media_id: i64,
        target: crate::EntryEditTarget,
    ) -> Result<EntryDetails, String> {
        get_entry_details_target(media_id, Some(target), &self.state).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_editor_entry_details(
        &self,
        media_id: i64,
        target: crate::EntryEditTarget,
        notes: Option<String>,
        started_at: Option<FuzzyDate>,
        completed_at: Option<FuzzyDate>,
        custom_lists: Option<crate::CustomListEdits>,
    ) -> Result<EntryDetails, String> {
        update_entry_details_target(
            media_id,
            notes,
            started_at,
            completed_at,
            custom_lists,
            Some(target),
            &self.state,
        )
        .await
    }
}

fn check_editor_details_target(
    state: &AppState,
    media_id: i64,
    account: i64,
    target: Option<&crate::EntryEditTarget>,
) -> Result<Option<i64>, String> {
    check_editor_account(target, account)?;
    if let Some(target) = target {
        let entry = state.db.get_entry(media_id).map_err(|e| e.to_string())?;
        match (&target.identity, entry.as_ref()) {
            (crate::EntryIdentity::Remote(id), entry)
                if entry.is_none_or(|entry| target.identity.matches(entry)) =>
            {
                return Ok(Some(*id))
            }
            (crate::EntryIdentity::Queued(_), Some(entry)) if target.identity.matches(entry) => {
                return entry
                    .id
                    .map(Some)
                    .ok_or_else(|| EDITOR_ENTRY_UNVERIFIED.into());
            }
            (crate::EntryIdentity::Unverified, _) => return Err(EDITOR_ENTRY_UNVERIFIED.into()),
            _ => return Err(EDITOR_ENTRY_CHANGED.into()),
        }
    }
    Ok(None)
}

async fn get_entry_details_target(
    media_id: i64,
    target: Option<crate::EntryEditTarget>,
    state: &AppState,
) -> Result<EntryDetails, String> {
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    let user = cached_feature_user(state)?;
    let editor_id = check_editor_details_target(state, media_id, user.id, target.as_ref())?;
    let key = format!("entry_details:{}:{media_id}", user.id);
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    drop(_guard);
    let result = match crate::sync_queue::verify_write_account(state, origin, &al, user.id).await {
        Ok(()) => al.entry_details_with_id(media_id).await,
        Err(e) if anilist::is_retryable(&e) || anilist::is_auth_rejection(&e) => Err(e),
        Err(e) => return Err(e.to_string()),
    };
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    match result {
        Ok(Some((entry_id, mut details))) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            details.cached_at = Some(chrono::Utc::now().timestamp());
            cache_entry_details(&state.db, user.id, media_id, entry_id, &details);
            if editor_id.is_some_and(|id| id != entry_id) {
                return Err(EDITOR_ENTRY_CHANGED.into());
            }
            Ok(details)
        }
        Ok(None) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            invalidate_entry_details(&state.db, &key)?;
            Err(ENTRY_DETAILS_MISSING.into())
        }
        Err(e) if anilist::media_not_found(&e) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            invalidate_entry_details(&state.db, &key)?;
            Err(e.to_string())
        }
        Err(e) if anilist::is_auth_rejection(&e) => {
            Err(write_err(state, origin, &expected_token, &e))
        }
        Err(e) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            if origin.account_id != Some(user.id) {
                return Err(e.to_string());
            }
            let entry_id = state
                .db
                .get_entry(media_id)
                .ok()
                .flatten()
                .and_then(|entry| entry.id)
                .ok_or_else(|| e.to_string())?;
            if editor_id.is_some_and(|id| id != entry_id) {
                return Err(EDITOR_ENTRY_CHANGED.into());
            }
            let cached = read_cached_entry_details(&state.db, &key)
                .filter(|cached| cached.entry_id == entry_id);
            match cached {
                Some(CachedEntryDetails { mut details, .. }) => {
                    details.warning = Some(e.to_string());
                    Ok(details)
                }
                None => Err(e.to_string()),
            }
        }
    }
}

fn validate_entry_date(date: Option<&FuzzyDate>) -> Result<(), String> {
    let Some(date) = date else { return Ok(()) };
    if date.year.is_some_and(|y| !(1..=9999).contains(&y))
        || date.month.is_some_and(|m| !(1..=12).contains(&m))
        || date.day.is_some_and(|d| !(1..=31).contains(&d))
    {
        return Err("Enter a valid viewing date".into());
    }
    if let (Some(month), Some(day)) = (date.month, date.day) {
        if chrono::NaiveDate::from_ymd_opt(
            date.year.unwrap_or(2000) as i32,
            month as u32,
            day as u32,
        )
        .is_none()
        {
            return Err("Enter a valid viewing date".into());
        }
    }
    Ok(())
}

async fn update_entry_details_target(
    media_id: i64,
    notes: Option<String>,
    started_at: Option<FuzzyDate>,
    completed_at: Option<FuzzyDate>,
    custom_lists: Option<crate::CustomListEdits>,
    target: Option<crate::EntryEditTarget>,
    state: &AppState,
) -> Result<EntryDetails, String> {
    if notes.as_ref().is_some_and(|v| v.chars().count() > 6000) {
        return Err("Notes must be 6000 characters or fewer".into());
    }
    validate_entry_date(started_at.as_ref())?;
    validate_entry_date(completed_at.as_ref())?;
    let origin = state.origin();
    let expected_token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    let user = cached_feature_user(state)?;
    if state
        .db
        .pending_change(user.id, media_id)
        .map_err(|e| e.to_string())?
        .is_some_and(|pending| pending.deleting)
    {
        return Err(crate::sync_queue::REMOVAL_PENDING.into());
    }
    let editor_id = check_editor_details_target(state, media_id, user.id, target.as_ref())?;
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    drop(_guard);
    crate::sync_queue::confirm_write_account(state, origin, &al, user.id).await?;
    let result = al.entry_details_with_id(media_id).await;
    let _guard = state.entry_lock.lock().await;
    check_write_origin(state, origin, &expected_token)?;
    let key = format!("entry_details:{}:{media_id}", user.id);
    let (entry_id, mut current) = match result {
        Ok(Some(details)) => details,
        Ok(None) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            invalidate_entry_details(&state.db, &key)?;
            return Err(ENTRY_DETAILS_MISSING.into());
        }
        Err(e) if anilist::media_not_found(&e) => {
            let _intent = write_origin_guard(state, origin, &expected_token)?;
            invalidate_entry_details(&state.db, &key)?;
            return Err(e.to_string());
        }
        Err(e) => return Err(write_err(state, origin, &expected_token, &e)),
    };
    let editor_changed = editor_id.is_some_and(|id| id != entry_id);
    if editor_changed
        || read_cached_entry_details(&state.db, &key)
            .is_some_and(|cached| cached.entry_id != entry_id)
    {
        let _intent = write_origin_guard(state, origin, &expected_token)?;
        current.cached_at = Some(chrono::Utc::now().timestamp());
        cache_entry_details(&state.db, user.id, media_id, entry_id, &current);
    }
    if editor_changed {
        return Err(EDITOR_ENTRY_CHANGED.into());
    }
    let custom_lists = custom_lists.map(|edits| edits.apply(current.custom_lists.clone()));
    if custom_lists.as_ref().is_some_and(|lists| {
        lists
            .iter()
            .any(|name| !current.available_custom_lists.contains(name))
    }) {
        return Err("Custom list names changed on AniList; reload the entry and try again".into());
    }
    drop(_guard);
    let result = al
        .save_entry_details(
            media_id,
            entry_id,
            notes.as_deref(),
            started_at.as_ref(),
            completed_at.as_ref(),
            custom_lists.as_deref(),
        )
        .await;
    let _guard = state.entry_lock.lock().await;
    let origin_result = write_origin_guard(state, origin, &expected_token);
    let mut details = match result {
        Ok(details) => details,
        Err(e) => {
            if e.is::<anilist::UnconfirmedEntryDetailsWrite>() {
                let _intent = origin_result?;
                if state.db.get_setting(&key).is_ok_and(|value| {
                    value.is_none_or(|value| {
                        serde_json::from_str::<CachedEntryDetails>(&value)
                            .is_ok_and(|cached| cached.entry_id != entry_id)
                    })
                }) {
                    let mut current = current;
                    current.cached_at = Some(chrono::Utc::now().timestamp());
                    cache_entry_details(&state.db, user.id, media_id, entry_id, &current);
                }
                return Err(e.to_string());
            }
            if anilist::media_not_found(&e) {
                let _intent = origin_result?;
                invalidate_entry_details(&state.db, &key)?;
                return Err(e.to_string());
            }
            drop(origin_result?);
            return Err(write_err(state, origin, &expected_token, &e));
        }
    };
    details.available_custom_lists = current.available_custom_lists;
    details.cached_at = Some(chrono::Utc::now().timestamp());
    // Persist confirmed details for this account before a waiting auth change takes remote_lock.
    cache_entry_details(&state.db, user.id, media_id, entry_id, &details);
    origin_result?;
    Ok(details)
}

static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn check_update() -> Result<crate::models::UpdateInfo, String> {
    let rel = crate::updater::fetch_latest_release().await?;
    Ok(crate::updater::update_info(&rel))
}

#[cfg(any(windows, test))]
fn windows_installer_command(
    installer: &std::path::Path,
    profile: &std::path::Path,
) -> std::process::Command {
    let mut command = std::process::Command::new(installer);
    command.env("KURISU_UPDATE_DATA_DIR", profile);
    command
}

pub async fn install_update(
    data_dir: std::path::PathBuf,
    confirmed_tag: Option<&str>,
) -> Result<String, String> {
    // Serialize installs to prevent scratch file collisions.
    let _install = INSTALL_LOCK
        .try_lock()
        .map_err(|_| "an update is already in progress".to_string())?;
    if crate::updater::update_applied() {
        return Err("an update was already installed; restart Kurisu to finish".to_string());
    }
    let rel = match confirmed_tag {
        Some(tag) => crate::updater::confirmed_release(tag).await?,
        None => crate::updater::fetch_latest_release().await?,
    };
    let current = crate::updater::current_version();
    if !crate::updater::is_newer(&rel.version, current) {
        return Err("the latest release is not newer than this build".to_string());
    }
    let asset = crate::updater::platform_asset(&rel)
        .ok_or_else(|| "the latest release has no build for this platform".to_string())?
        .to_string();
    let url = rel
        .assets
        .get(&asset)
        .cloned()
        .ok_or_else(|| "the latest release has no build for this platform".to_string())?;

    #[cfg(any(windows, target_os = "linux"))]
    {
        let dir = data_dir;
        let dir2 = dir.clone();
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&dir2))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".kurisu-update-{}-{asset}", std::process::id()));
        let sidecar = crate::updater::fetch_sidecar(&rel, &asset)
            .await
            .ok_or_else(|| {
                "no SHA-256 checksum available for this release; refusing to install unverified"
                    .to_string()
            })?;
        crate::updater::download(&url, &tmp).await?;

        let verify = async {
            let tmp2 = tmp.clone();
            match tokio::task::spawn_blocking(move || {
                crate::updater::verify_and_open(&tmp2, &sidecar)
            })
            .await
            {
                Ok(Ok(Some(f))) => Ok(f),
                Ok(Ok(None)) => Err("update failed integrity check (SHA-256 mismatch)".to_string()),
                Ok(Err(e)) => Err(format!("could not verify the download: {e}")),
                Err(e) => Err(format!("could not verify the download: {e}")),
            }
        }
        .await;
        let verified = match verify {
            Ok(f) => f,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };

        #[cfg(windows)]
        let outcome = (|| {
            // Hold the verified handle through spawn, then close it before cleanup.
            let spawned = windows_installer_command(&tmp, &dir).spawn();
            drop(verified);
            if let Err(e) = spawned {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("could not launch the installer: {e}"));
            }
            Ok("restarting".to_string())
        })();
        #[cfg(target_os = "linux")]
        let outcome = {
            let mut verified = verified;
            let result = tokio::task::spawn_blocking(move || {
                crate::updater::apply_linux_update(&mut verified)
            })
            .await
            .map_err(|e| e.to_string())?;
            let _ = std::fs::remove_file(&tmp);
            result.map(|_| "installed".to_string())
        };
        outcome
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (data_dir, url);
        Err("in-app update is not supported on this platform".to_string())
    }
}

pub(crate) fn parse_status(s: &str) -> Result<ListStatus, String> {
    Ok(match s.to_uppercase().as_str() {
        "CURRENT" | "WATCHING" => ListStatus::Current,
        "PLANNING" | "PLAN_TO_WATCH" => ListStatus::Planning,
        "COMPLETED" => ListStatus::Completed,
        "PAUSED" => ListStatus::Paused,
        "DROPPED" => ListStatus::Dropped,
        "REPEATING" => ListStatus::Repeating,
        other => return Err(format!("unknown list status: {}", other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_update_passes_the_active_profile_to_the_installer() {
        let profile = std::path::Path::new(r"\\?\C:\Users\Fixture\星 & Moon");
        let installer = profile.join("update.exe");
        let command = windows_installer_command(&installer, profile);
        assert_eq!(command.get_program(), installer);
        assert!(command.get_envs().any(|(name, value)| {
            name == "KURISU_UPDATE_DATA_DIR" && value == Some(profile.as_os_str())
        }));
    }

    pub(super) fn test_state() -> AppState {
        AppState {
            anilist: Mutex::new(AniList::new()),
            db: Arc::new(Db::open(std::path::Path::new(":memory:")).expect("in-memory db")),
            user: Mutex::new(None),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
            staged_progress: Mutex::new(None),
        }
    }

    #[test]
    fn unchanged_search_cache_writes_preserve_matchers_and_scanned_recognition() {
        let state = test_state();
        state
            .anilist
            .lock()
            .set_token(Some("fixture-session".into()));
        let mut media = Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            format: Some("TV".into()),
            ..Default::default()
        };
        state.db.upsert_media(&media).unwrap();
        let mut entry = ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        };
        state.db.upsert_entry(&entry).unwrap();
        state.refresh_matchers();
        let original = state.matchers.lock().clone();
        let dir = std::env::temp_dir().join(format!(
            "kurisu-matcher-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("Some Show - 03.mkv"), []).unwrap();
        let folders = vec![dir.to_str().unwrap().to_string()];
        let bindings = std::collections::HashMap::new();
        let first = state
            .library_cache
            .lock()
            .scan(&folders, &original, &bindings);
        assert_eq!(first.files[0].episode, Some(3));

        let before = recognize::matcher_work_counts();
        let cache = |media: &[Media]| {
            state.cache_media_batch(&state.db.catalog_read(), &mut media.to_vec())
        };
        cache(&[Media {
            id: 2,
            title_english: Some("Unlisted Show".into()),
            ..Default::default()
        }]);
        assert_eq!(recognize::matcher_work_counts(), before);
        for _ in 0..3 {
            cache(&[media.clone()]);
        }
        media.source = Some("MANGA".into());
        media.cover_large = Some("synthetic-cover".into());
        media.next_airing_episode = Some(4);
        cache(&[media.clone()]);
        assert_eq!(recognize::matcher_work_counts(), (before.0 + 4, before.1));
        entry.id = Some(10);
        entry.progress = 2;
        entry.score = Some(8.0);
        entry.repeat = 3;
        entry.updated_at = Some(123);
        state.db.upsert_entry(&entry).unwrap();
        state.refresh_matchers();
        let unchanged = state.matchers.lock().clone();
        assert!(Arc::ptr_eq(&original, &unchanged));
        assert_eq!(recognize::matcher_work_counts().1, before.1);
        let second = state
            .library_cache
            .lock()
            .scan(&folders, &unchanged, &bindings);
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(second).unwrap()
        );
        assert_eq!(state.library_cache.lock().recognized_count(), 1);

        media.episodes = Some(2);
        state
            .db
            .0
            .lock()
            .execute_batch(
                "CREATE TRIGGER fail_cache BEFORE INSERT ON media BEGIN SELECT RAISE(ABORT, 'injected'); END",
            )
            .unwrap();
        cache(&[media.clone()]);
        assert!(Arc::ptr_eq(&original, &state.matchers.lock()));
        assert_eq!(state.db.episode_total(1).unwrap(), Some(12));
        assert_eq!(recognize::matcher_work_counts().1, before.1);
        state
            .db
            .0
            .lock()
            .execute_batch("DROP TRIGGER fail_cache")
            .unwrap();
        cache(&[media]);
        let changed = state.matchers.lock().clone();
        assert!(!Arc::ptr_eq(&original, &changed));
        let scan = state
            .library_cache
            .lock()
            .scan(&folders, &changed, &bindings);
        assert_eq!(scan.files[0].episode, None);
        assert_eq!(state.library_cache.lock().recognized_count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn seed(state: &AppState, episodes: Option<i64>, status: &str, progress: i64, repeat: i64) {
        state
            .db
            .upsert_media(&Media {
                id: 1,
                episodes,
                ..Default::default()
            })
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(10),
                media_id: 1,
                status: status.into(),
                progress,
                score: None,
                repeat,
                updated_at: None,
                media: None,
                queued_creation: None,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn my_list_progress_queues_when_lookup_is_unavailable_but_skips_removed_entries() {
        use serde_json::json;

        for (status, body) in [
            (503, json!({"errors":[{"message":"Unavailable"}]})),
            (
                200,
                json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":null}}}),
            ),
        ] {
            let (mut api, mut requests) = anilist::mock_api(vec![(status, body)]).await;
            api.record_viewer(7);
            let state = test_state();
            *state.anilist.lock() = api;
            state
                .db
                .replace_account(
                    "test-session",
                    &User {
                        id: 7,
                        ..Default::default()
                    },
                )
                .unwrap();
            seed(&state, Some(12), "CURRENT", 5, 0);
            let result = set_progress_inner_with_origin(
                &state,
                1,
                7,
                Some(5),
                Some((Some(7), crate::EntryIdentity::Remote(10))),
            )
            .await;
            if status == 503 {
                assert!(
                    matches!(result, Ok((ControlFlow::Continue(entry), _)) if entry.progress == 7)
                );
                let pending = state.db.pending_change(7, 1).unwrap().unwrap();
                assert_eq!(pending.base.unwrap().progress, 5);
                assert_eq!(pending.patch.progress, Some(7));
            } else {
                assert_eq!(result.unwrap_err(), "the entry is no longer on your list");
                assert!(state.db.get_entry(1).unwrap().is_none());
                assert!(state.db.pending(7).unwrap().is_empty());
            }
            let lookup = requests.try_recv().unwrap();
            assert!(lookup["query"].as_str().unwrap().contains("mediaListEntry"));
            assert!(requests.try_recv().is_err());
        }
    }
}

#[cfg(test)]
pub(super) struct TestDirectory(pub(super) std::path::PathBuf);

#[cfg(test)]
impl TestDirectory {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("kurisu-commands-{}-{n}", std::process::id()));
            match builder.create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create command fixture: {error}"),
            }
        }
    }
}

#[cfg(test)]
impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use serde_json::json;

    fn state_with_api(mut api: AniList) -> AppState {
        api.record_viewer(7);
        AppState {
            anilist: Mutex::new(api),
            db: Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap()),
            user: Mutex::new(None),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
            staged_progress: Mutex::new(None),
        }
    }

    fn viewer_response(id: i64, name: &str) -> serde_json::Value {
        json!({"data": {"Viewer": {"id": id, "name": name, "avatar": null,
            "mediaListOptions": {"scoreFormat": "POINT_5"}}}})
    }

    fn seed_existing_login(state: &AppState) {
        let user = User {
            id: 7,
            name: "Existing".into(),
            ..Default::default()
        };
        state.db.replace_account("test-session", &user).unwrap();
        *state.user.lock() = Some(user);
    }

    fn assert_existing_login(state: &AppState) {
        assert_eq!(
            state.anilist.lock().token().as_deref(),
            Some("test-session")
        );
        assert_eq!(
            state.db.get_setting(TOKEN_KEY).unwrap().as_deref(),
            Some("test-session")
        );
        assert_eq!(state.db.cached_user().unwrap().unwrap().id, 7);
        assert_eq!(state.user.lock().as_ref().unwrap().id, 7);
    }

    #[tokio::test]
    async fn cancelled_oauth_wait_releases_its_port_and_rejects_old_state() {
        use tokio::io::AsyncWriteExt;
        let (api, mut requests) = anilist::mock_api(vec![
            (200, json!({"access_token":"new-token"})),
            (200, viewer_response(8, "Replacement")),
        ])
        .await;
        let state = Arc::new(state_with_api(api));
        seed_existing_login(&state);
        let first_intent = state.begin_auth_intent();
        let (old_state, port, receiver) =
            start_oauth_callback(&state, first_intent, 0).await.unwrap();
        let mut preconnect = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        preconnect.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        let waiting = state.clone();
        let old_wait =
            tokio::spawn(
                async move { wait_for_oauth_code(&waiting, first_intent, receiver).await },
            );
        state.cancel_login();
        let new_intent = *state.auth_intent.borrow();
        let (new_state, reused_port, mut next_receiver) =
            start_oauth_callback(&state, new_intent, port)
                .await
                .unwrap();
        assert_eq!(reused_port, port);
        assert_eq!(old_wait.await.unwrap().unwrap_err(), AUTH_REPLACED);
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!(
                "http://127.0.0.1:{port}/?code=old-code&state={old_state}"
            ))
            .send()
            .await
            .unwrap();
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("Authorization failed"));
        assert!(next_receiver.try_recv().is_err());
        assert!(requests.try_recv().is_err());
        assert_existing_login(&state);
        let accepted = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!(
                "http://127.0.0.1:{port}/?code=new-code&state={new_state}"
            ))
            .send()
            .await
            .unwrap();
        assert!(accepted
            .text()
            .await
            .unwrap()
            .contains("Authorization received"));
        let user = finish_oauth_login(&state, new_intent, next_receiver, None)
            .await
            .unwrap();
        assert_eq!(user.id, 8);
        assert_eq!(requests.recv().await.unwrap(), json!({"code":"new-code"}));
        assert!(requests.recv().await.unwrap()["query"]
            .as_str()
            .unwrap()
            .contains("Viewer"));
        assert_eq!(
            state.db.get_setting(TOKEN_KEY).unwrap().as_deref(),
            Some("new-token")
        );
    }

    #[tokio::test]
    async fn forced_profile_refresh_checks_viewer_even_with_a_cached_user() {
        let (api, mut requests) = anilist::mock_api(vec![
            (200, json!({"data": {"Viewer": {"id": 7, "name": "Fresh", "avatar": {"large": "https://s4.anilist.co/avatar.png"}, "mediaListOptions": {"scoreFormat": "POINT_10"}}}})),
            (503, json!({"errors": [{"message": "Service unavailable"}]})),
        ])
        .await;
        let state = state_with_api(api);
        let original = User {
            id: 7,
            name: "Cached".into(),
            ..Default::default()
        };
        state.db.replace_account("test-session", &original).unwrap();
        *state.user.lock() = Some(original);

        let online = refresh_current_user(&state).await.unwrap().unwrap();
        assert_eq!(online.name, "Fresh");
        assert_eq!(state.db.cached_user().unwrap().unwrap().name, "Fresh");
        assert_eq!(requests.recv().await.unwrap()["variables"], json!({}));

        let offline = refresh_current_user(&state).await.unwrap().unwrap();
        assert!(offline.offline);
        assert_eq!(offline.name, "Fresh");
        assert!(requests.recv().await.is_some());
        assert!(state.user.lock().is_none());
        assert!(state.anilist.lock().has_token());
    }

    #[tokio::test]
    async fn uncached_removal_failure_survives_reopen_and_account_switch() {
        for lookup_fails in [true, false] {
            let directory = TestDirectory::new();
            let path = directory.0.join("kurisu.db");
            let lookup = (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":{"id":22,"mediaId":1,"status":"CURRENT","progress":3,"repeat":0,"score":0}}}}),
            );
            let mut responses = if lookup_fails {
                vec![(400, json!({"errors":[{"message":"Lookup refused"}]}))]
            } else {
                vec![
                    lookup.clone(),
                    (
                        200,
                        json!({"data":{"DeleteMediaListEntry":{"deleted":false}}}),
                    ),
                ]
            };
            responses.extend([
                (200, viewer_response(8, "Other account")),
                (200, viewer_response(7, "Original account")),
            ]);
            if lookup_fails {
                responses.push(lookup);
            }
            responses.push((
                200,
                json!({"data":{"DeleteMediaListEntry":{"deleted":true}}}),
            ));
            let (api, mut requests) = anilist::mock_api(responses).await;
            let mut state = state_with_api(api);
            state.db = Arc::new(Db::open(&path).unwrap());
            state
                .db
                .replace_account(
                    "test-session",
                    &User {
                        id: 7,
                        ..Default::default()
                    },
                )
                .unwrap();
            let error = delete_entry_cmd(1, &state).await.unwrap_err();
            assert!(error.contains(if lookup_fails {
                "Lookup refused"
            } else {
                "declined"
            }));
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("mediaListEntry"));
            if !lookup_fails {
                assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
            }
            state.db = Arc::new(Db::open(&path).unwrap());
            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert!(pending.deleting && pending.conflict);
            assert_eq!(pending.deletion_id, (!lookup_fails).then_some(22));
            assert!(pending.base.is_none());
            assert!(pending
                .error
                .as_deref()
                .unwrap()
                .contains("Removal is pending"));
            crate::sync_queue::flush_background(&state).await.unwrap();
            assert!(
                requests.try_recv().is_err(),
                "failed removal requires review"
            );

            assert_eq!(
                login_with_token("synthetic-other-token".into(), &state, None)
                    .await
                    .unwrap()
                    .id,
                8
            );
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("Viewer"));
            crate::sync_queue::flush_background(&state).await.unwrap();
            crate::sync_queue::resolve_pending_change(1, true, &state)
                .await
                .unwrap();
            assert!(
                requests.try_recv().is_err(),
                "another account must not inherit removal"
            );
            assert_eq!(
                serde_json::to_value(state.db.pending_change(7, 1).unwrap().unwrap()).unwrap(),
                serde_json::to_value(&pending).unwrap()
            );
            assert!(state.db.pending(8).unwrap().is_empty());

            assert_eq!(
                login_with_token("synthetic-original-token".into(), &state, None)
                    .await
                    .unwrap()
                    .id,
                7
            );
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("Viewer"));
            if lookup_fails {
                assert!(crate::sync_queue::resolve_pending_change(1, true, &state)
                    .await
                    .unwrap_err()
                    .contains("Review"));
                assert!(requests.try_recv().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains("mediaListEntry"));
                assert!(requests.try_recv().is_err());
            }
            crate::sync_queue::resolve_pending_change(1, true, &state)
                .await
                .unwrap();
            let deletion = requests.try_recv().unwrap();
            assert!(deletion["query"]
                .as_str()
                .unwrap()
                .contains("DeleteMediaListEntry"));
            assert_eq!(deletion["variables"]["id"], 22);
            assert!(requests.try_recv().is_err());
            state.db = Arc::new(Db::open(&path).unwrap());
            assert!(state.db.pending(7).unwrap().is_empty());
            assert!(state.db.get_entry(1).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn removal_survives_failed_acknowledgement_and_reopen_without_replaying_add() {
        let directory = TestDirectory::new();
        let path = directory.0.join("removal.db");
        let (api, mut requests) = anilist::mock_api(vec![
            (
                200,
                json!({"data":{"DeleteMediaListEntry":{"deleted":true}}}),
            ),
            (404, json!({"errors":[{"message":"Not Found."}]})),
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":null}}}),
            ),
        ])
        .await;
        let mut state = state_with_api(api);
        state.db = Arc::new(Db::open(&path).unwrap());
        state
            .db
            .replace_account(
                "test-session",
                &User {
                    id: 7,
                    ..Default::default()
                },
            )
            .unwrap();
        let (_, pending, _) = crate::sync_queue::stage(
            &state,
            1,
            crate::sync_queue::Patch {
                progress: Some(1),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        crate::sync_queue::local_entry(&state, &pending).unwrap();
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        entry.id = Some(22);
        state.db.upsert_entry(&entry).unwrap();
        state.db.0.lock().execute_batch("CREATE TRIGGER fail_removal BEFORE DELETE ON pending_change BEGIN SELECT RAISE(FAIL, 'injected acknowledgement failure'); END;").unwrap();
        assert!(delete_entry_cmd(1, &state)
            .await
            .unwrap_err()
            .contains("injected acknowledgement failure"));
        assert!(
            state.db.get_entry(1).unwrap().is_some(),
            "local acknowledgement is atomic"
        );
        state.db = Arc::new(Db::open(&path).unwrap());
        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.deleting);
        assert_eq!(pending.deletion_id, Some(22));
        assert_eq!(pending.patch.progress, Some(1));
        assert!(pending.base.is_none());
        assert!(requests.recv().await.unwrap()["query"]
            .as_str()
            .unwrap()
            .contains("DeleteMediaListEntry"));
        state
            .db
            .replace_account(
                "other-token",
                &User {
                    id: 8,
                    ..Default::default()
                },
            )
            .unwrap();
        crate::sync_queue::flush_background(&state).await.unwrap();
        assert!(requests.try_recv().is_err());
        assert!(state.db.pending_change(7, 1).unwrap().unwrap().deleting);
        state
            .db
            .replace_account(
                "test-session",
                &User {
                    id: 7,
                    ..Default::default()
                },
            )
            .unwrap();
        state.db.delete_entry(1).unwrap();
        assert!(local_entries_inner(&state).await.unwrap().is_empty());
        assert!(get_entry(1, &state).await.unwrap().is_none());
        assert!(crate::sync_queue::stage(
            &state,
            1,
            crate::sync_queue::Patch {
                progress: Some(2),
                ..Default::default()
            }
        )
        .is_err());
        state
            .db
            .0
            .lock()
            .execute_batch("DROP TRIGGER fail_removal")
            .unwrap();
        crate::sync_queue::flush_background(&state).await.unwrap();
        assert!(state.db.pending(7).unwrap().is_empty());
        assert!(state.db.get_entry(1).unwrap().is_none());
        assert_eq!(requests.recv().await.unwrap()["variables"]["id"], 22);
        let request = requests.recv().await.unwrap();
        assert!(!request["query"]
            .as_str()
            .unwrap()
            .contains("SaveMediaListEntry"));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn completing_always_sends_the_known_total() {
        for requested in [None, Some(0), Some(5), Some(99)] {
            let (api, mut requests) = anilist::mock_api(vec![
                (200, json!({"data": {"Media": {"id":1,"mediaListEntry": null}}})),
                (200, json!({"data": {"SaveMediaListEntry": {"mediaId":1,"id": 22, "status": "COMPLETED", "progress": 12, "repeat": 0, "score": 0}}})),
            ]).await;
            let state = state_with_api(api);
            state
                .db
                .upsert_media(&Media {
                    id: 1,
                    episodes: Some(12),
                    ..Default::default()
                })
                .unwrap();
            let saved =
                save_entry_inner(&state, 1, Some("COMPLETED".into()), requested, None, None)
                    .await
                    .unwrap();
            requests.recv().await.unwrap();
            assert_eq!(requests.recv().await.unwrap()["variables"]["progress"], 12);
            assert_eq!(saved.progress, 12);
        }
    }

    #[tokio::test]
    async fn queued_ui_writes_cannot_follow_an_account_change() {
        for operation in ["save", "progress", "delete"] {
            let (api, mut requests) = anilist::mock_api(vec![]).await;
            let state = Arc::new(state_with_api(api));
            state
                .db
                .upsert_entry(&ListEntry {
                    id: Some(22),
                    media_id: 1,
                    progress: 4,
                    ..Default::default()
                })
                .unwrap();
            let guard = state.entry_lock.lock().await;
            let worker_state = state.clone();
            let worker = tokio::spawn(async move {
                match operation {
                    "save" => {
                        save_entry_inner(&worker_state, 1, Some("PAUSED".into()), None, None, None)
                            .await
                            .map(|_| ())
                    }
                    "progress" => set_progress_inner(&worker_state, 1, 5, Some(4))
                        .await
                        .map(|_| ()),
                    _ => delete_entry_cmd(1, &worker_state).await,
                }
            });
            tokio::task::yield_now().await;
            state
                .db
                .replace_account(
                    "another-session",
                    &User {
                        id: 8,
                        name: "Another".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            state
                .anilist
                .lock()
                .set_token(Some("another-session".into()));
            state
                .db
                .upsert_entry(&ListEntry {
                    id: Some(33),
                    media_id: 1,
                    progress: 4,
                    ..Default::default()
                })
                .unwrap();
            drop(guard);
            assert_eq!(
                worker.await.unwrap().unwrap_err(),
                "Your AniList account changed. Try again."
            );
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().id, Some(33));
            assert!(requests.try_recv().is_err());
        }
    }
}

#[cfg(test)]
mod feature_cache_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn retryable_not_found_response_preserves_the_cached_detail() {
        for (status, body) in [
            (
                503,
                json!({"errors":[{"status":404,"message":"Not Found"}]}),
            ),
            (404, json!({"errors":[]})),
            (404, json!({"errors":[{}]})),
            (
                200,
                json!({"errors":[{"status":404,"message":"Not Found","path":["Media","staff"]}]}),
            ),
            (
                200,
                json!({"errors":[{"status":404,"message":"Not Found"},{"status":503,"message":"Unavailable"}]}),
            ),
        ] {
            let (api, _) = anilist::mock_api(vec![(status, body)]).await;
            let state = state(api);
            cache_media_details(&state);
            pending_progress(&state);
            let detail = get_media_detail(1, &state).await.unwrap();
            assert!(detail.warning.is_some());
            assert_eq!(detail.media.episodes, Some(12));
            assert!(state.db.get_entry(1).unwrap().is_some());
            assert!(!state.db.pending(7).unwrap()[0].missing_media);
        }
    }

    fn cache_media_details(state: &AppState) {
        let media = Media {
            id: 1,
            title_english: Some("Saved show".into()),
            episodes: Some(12),
            ..Default::default()
        };
        state.db.upsert_media(&media).unwrap();
        state
            .db
            .set_setting(
                "media_detail:1",
                &serde_json::to_string(&MediaDetail {
                    media,
                    relations: vec![],
                    characters: vec![],
                    staff: vec![],
                    cached_at: Some(1),
                    warning: None,
                    unavailable_sections: vec![],
                })
                .unwrap(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn delayed_lookup_not_found_keeps_a_newer_catalog_stub() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (api, mut requests) = anilist::mock_api_gated(
            vec![(404, json!({"errors":[{"message":"Not Found"}]}))],
            Some(gate.clone()),
        )
        .await;
        let state = Arc::new(state(api));
        let worker = state.clone();
        let read = tokio::spawn(async move { get_media(1, &worker).await });
        requests.recv().await.unwrap();

        let (api, _) = anilist::mock_api(vec![
            (200, json!({"data":{"Page":{"media":[anilist::mock_media(1)],"pageInfo":{"currentPage":1,"hasNextPage":false}}}})),
            (503, json!({"errors":[{"message":"Unavailable"}]})),
        ])
        .await;
        *state.anilist.lock() = api;
        let search = search_anime_page("test".into(), 1, &[], &state)
            .await
            .unwrap();
        gate.add_permits(1);
        assert_eq!(read.await.unwrap().unwrap(), search.items[0]);
        let detail = get_media_detail(1, &state).await.unwrap();
        assert_eq!(detail.media, search.items[0]);
        assert!(detail.warning.is_some());
    }

    #[tokio::test]
    async fn delayed_detail_keeps_newer_sections_and_fills_unavailable_ones() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut older = anilist::mock_media(1);
        older["bannerImage"] = json!("stale.jpg");
        older["characters"]["edges"] = json!([{
            "role":"MAIN","node":{"name":{"full":"Character"},"image":null},"voiceActors":[]
        }]);
        older["staff"]["edges"] = json!([{
            "role":"Director","node":{"name":{"full":"Staff"},"image":null}
        }]);
        let mut newer = anilist::mock_media(1);
        newer["staff"] = json!(null);
        let (api, mut requests) = anilist::mock_api_gated(
            vec![(200, json!({"data":{"Media":older}}))],
            Some(gate.clone()),
        )
        .await;
        let state = Arc::new(state(api));
        let worker = state.clone();
        let read = tokio::spawn(async move { get_media_detail(1, &worker).await });
        requests.recv().await.unwrap();
        let (api, _) = anilist::mock_api(vec![
            (200, json!({"data":{"Media":newer}})),
            (503, json!({"errors":[{"message":"Unavailable"}]})),
        ])
        .await;
        *state.anilist.lock() = api;
        let fresh = get_media_detail(1, &state).await.unwrap();
        assert_eq!(fresh.unavailable_sections, ["staff"]);

        gate.add_permits(1);
        let delayed = read.await.unwrap().unwrap();
        let offline = get_media_detail(1, &state).await.unwrap();
        for detail in [delayed, offline] {
            assert_eq!(detail.media.banner_image, None);
            assert!(detail.characters.is_empty());
            assert!(detail.unavailable_sections.is_empty());
            assert_eq!(detail.staff[0].name, "Staff");
        }
    }

    #[tokio::test]
    async fn cached_detail_and_relations_use_current_totals_until_a_fresh_response() {
        let mut saved = anilist::mock_media(1);
        saved["title"]["english"] = json!("Saved show");
        saved["episodes"] = json!(12);
        let mut related = anilist::mock_media(2);
        related["type"] = json!("ANIME");
        related["episodes"] = json!(12);
        saved["relations"] = json!({"edges":[{"relationType":"SEQUEL","node":related}]});
        let mut partial = saved.clone();
        partial["relations"] = json!(null);
        let mut fresh = saved.clone();
        fresh["relations"]["edges"][0]["node"]["episodes"] = json!(24);
        let (api, _) = anilist::mock_api(vec![
            (200, json!({"data":{"Media":saved}})),
            (503, json!({"errors":[{"message":"Unavailable"}]})),
            (200, json!({"data":{"Media":partial}})),
            (404, json!({"errors":[{"message":"Not Found"}]})),
            (503, json!({"errors":[{"message":"Unavailable"}]})),
            (200, json!({"data":{"Media":fresh}})),
        ])
        .await;
        let state = state(api);
        let original = get_media_detail_inner(1, &state).await.unwrap();
        assert_eq!(original.relations[0].media.episodes, Some(12));
        state.db.delete_media(1).unwrap();
        state.db.cache_episode_total(1, Some(13)).unwrap();
        state.db.cache_episode_total(2, None).unwrap();

        let detail = get_media_detail_inner(1, &state).await.unwrap();
        assert!(detail.warning.is_some());
        assert_eq!(detail.media.display_title(), "Saved show");
        assert_eq!(detail.media.episodes, Some(13));
        assert_eq!(detail.relations[0].media.episodes, None);

        let partial = get_media_detail_inner(1, &state).await.unwrap();
        assert!(partial.unavailable_sections.contains(&"relations".into()));
        assert_eq!(partial.relations[0].media.episodes, None);
        state.anilist.lock().set_token(None);
        assert_eq!(get_media_detail(2, &state).await.unwrap_err(), MEDIA_GONE);
        assert!(get_media_detail(1, &state)
            .await
            .unwrap()
            .relations
            .is_empty());
        let fresh = get_media_detail_inner(1, &state).await.unwrap();
        assert_eq!(fresh.relations[0].media.episodes, Some(24));
        assert_eq!(state.db.episode_total(2).unwrap(), Some(24));
    }

    #[tokio::test]
    async fn invalid_calendar_page_keeps_cached_media_until_a_complete_retry() {
        for invalid in ["outside", "episode", "media", "adult"] {
            let mut media = anilist::mock_media(1);
            media["isAdult"] = json!(null);
            media["episodes"] = json!(99);
            let first = json!({"airingAt":100,"episode":1,"media":media});
            let mut second = json!({"airingAt":199,"episode":2,"media":media});
            let mut invalid_row = second.clone();
            match invalid {
                "outside" => invalid_row["airingAt"] = json!(200),
                "episode" => invalid_row["episode"] = json!(-1),
                "media" => invalid_row["media"]["id"] = json!(0),
                "adult" => {
                    invalid_row["media"]
                        .as_object_mut()
                        .unwrap()
                        .remove("isAdult");
                }
                _ => unreachable!(),
            }
            second["media"]["episodes"] = json!(13);
            second["episode"] = json!(0);
            let page = |number, more, rows| {
                (
                    200,
                    json!({"data":{"Page":{
                        "pageInfo":{"currentPage":number,"hasNextPage":more},
                        "airingSchedules":rows
                    }}}),
                )
            };
            let (api, _) = anilist::mock_api(vec![
                page(1, true, vec![first]),
                page(2, false, vec![invalid_row]),
                page(1, false, vec![second]),
            ])
            .await;
            let state = state(api);
            cache_media_details(&state);
            pending_progress(&state);

            assert!(
                get_airing_schedule(100, 200, &state).await.is_err(),
                "{invalid}"
            );
            assert_eq!(state.db.episode_total(1).unwrap(), Some(12), "{invalid}");
            let items = get_airing_schedule(100, 200, &state).await.unwrap();
            assert_eq!(items[0].episode, 0);
            assert_eq!(state.db.episode_total(1).unwrap(), Some(13));
        }
    }

    #[tokio::test]
    async fn incomplete_statistics_replies_preserve_cached_statistics() {
        let complete = json!({
            "count": 3, "episodesWatched": 36, "minutesWatched": 864,
            "meanScore": 80.0, "standardDeviation": 4.0,
            "scores": [{"score": 80, "count": 3}],
            "statuses": [{"status": "COMPLETED", "count": 3}],
            "formats": [{"format": "TV", "count": 3}],
            "genres": [{"genre": "Action", "count": 3, "minutesWatched": 864}],
            "releaseYears": [{"releaseYear": 2024, "count": 3}]
        });
        for field in [
            "count",
            "episodesWatched",
            "minutesWatched",
            "meanScore",
            "standardDeviation",
            "scores",
            "statuses",
            "formats",
            "genres",
            "releaseYears",
            "statuses.status",
            "formats.format",
            "genres.genre",
            "genres.minutesWatched",
            "releaseYears.releaseYear",
        ] {
            let mut incomplete = complete.clone();
            if let Some((bucket, nested)) = field.split_once('.') {
                incomplete[bucket][0]
                    .as_object_mut()
                    .unwrap()
                    .remove(nested);
            } else {
                incomplete.as_object_mut().unwrap().remove(field);
            }
            let (api, _) = anilist::mock_api(vec![
                (
                    200,
                    json!({"data":{"User":{"id":7,"statistics":{"anime":complete}}}}),
                ),
                (
                    200,
                    json!({"data":{"User":{"id":7,"statistics":{"anime":incomplete}}}}),
                ),
            ])
            .await;
            let state = state(api);
            get_user_stats_inner(&state).await.unwrap();

            let found = get_user_stats_inner(&state).await.unwrap();
            assert!(
                found.warning.is_some(),
                "missing {field} was accepted as fresh statistics"
            );
            assert_eq!(found.count, 3, "missing {field}");
            assert_eq!(found.episodes_watched, 36, "missing {field}");
            assert_eq!(found.scores[0].score, 80, "missing {field}");
            let stored: UserStats =
                serde_json::from_str(&state.db.get_setting("user_stats:7").unwrap().unwrap())
                    .unwrap();
            assert_eq!(stored.count, 3, "missing {field}");
            assert_eq!(stored.episodes_watched, 36, "missing {field}");
            assert!(state.anilist.lock().has_token(), "missing {field}");
        }
    }

    fn state(mut api: AniList) -> AppState {
        api.record_viewer(7);
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        db.replace_account(
            "test-session",
            &User {
                id: 7,
                name: "Tester".into(),
                ..Default::default()
            },
        )
        .unwrap();
        AppState {
            anilist: Mutex::new(api),
            db,
            user: Mutex::new(None),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
            staged_progress: Mutex::new(None),
        }
    }

    fn pending_progress(state: &AppState) {
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(22),
                media_id: 1,
                status: "CURRENT".into(),
                progress: 3,
                ..Default::default()
            })
            .unwrap();
        crate::sync_queue::stage(
            state,
            1,
            crate::sync_queue::Patch {
                progress: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn incomplete_metadata_preserves_cached_fields_and_does_not_report_saved() {
        let complete = json!({"id":22,"mediaId":1,"notes":"Remote note",
            "startedAt":{"year":2024,"month":1,"day":2},
            "completedAt":{"year":2024,"month":2,"day":3},"customLists":{}});
        for missing in [
            "id",
            "mediaId",
            "wrong media",
            "notes",
            "startedAt",
            "completedAt",
            "customLists",
            "startedAt.year",
            "startedAt.month",
            "startedAt.day",
            "completedAt.year",
            "completedAt.month",
            "completedAt.day",
        ] {
            for operation in ["read", "preflight", "save"] {
                let mut incomplete = complete.clone();
                if missing == "wrong media" {
                    incomplete["mediaId"] = json!(2);
                } else if let Some((parent, field)) = missing.split_once('.') {
                    incomplete[parent].as_object_mut().unwrap().remove(field);
                } else {
                    incomplete.as_object_mut().unwrap().remove(missing);
                }
                let lookup = if operation == "save" {
                    complete.clone()
                } else {
                    incomplete.clone()
                };
                let (api, mut requests) = anilist::mock_api(vec![
                    (200, json!({"data":{"Media":{"mediaListEntry":lookup}}})),
                    (200, json!({"data":{"SaveMediaListEntry":incomplete}})),
                ])
                .await;
                let state = state(api);
                pending_progress(&state);
                let cached = EntryDetails {
                    notes: "Saved note".into(),
                    started_at: Some(FuzzyDate {
                        year: Some(2024),
                        month: Some(1),
                        day: Some(2),
                    }),
                    completed_at: Some(FuzzyDate {
                        year: Some(2024),
                        month: Some(2),
                        day: Some(3),
                    }),
                    custom_lists: vec!["Favorites".into()],
                    cached_at: Some(100),
                    ..Default::default()
                };
                let saved = serde_json::to_string(&CachedEntryDetails {
                    entry_id: 22,
                    details: cached.clone(),
                })
                .unwrap();
                state.db.set_setting("entry_details:7:1", &saved).unwrap();
                if operation == "read" {
                    let recovered = get_entry_details(1, &state).await.unwrap();
                    assert!(
                        recovered.warning.is_some(),
                        "missing {missing} was accepted as fresh metadata"
                    );
                    assert_eq!(recovered.notes, cached.notes);
                    assert_eq!(recovered.started_at, cached.started_at);
                    assert_eq!(recovered.completed_at, cached.completed_at);
                    assert_eq!(recovered.custom_lists, cached.custom_lists);
                    assert_eq!(recovered.cached_at, Some(100));
                } else {
                    assert!(
                        update_entry_details_target(
                            1,
                            Some("New note".into()),
                            None,
                            None,
                            None,
                            None,
                            &state
                        )
                        .await
                        .is_err(),
                        "incomplete {operation} with missing {missing} reported success"
                    );
                }
                requests.recv().await.unwrap();
                if operation == "save" {
                    assert_eq!(
                        requests.recv().await.unwrap()["variables"]["notes"],
                        "New note"
                    );
                } else {
                    assert!(
                        requests.try_recv().is_err(),
                        "incomplete preflight must not send a mutation"
                    );
                }
                assert_eq!(
                    state.db.get_setting("entry_details:7:1").unwrap(),
                    Some(saved)
                );
                assert!(state.anilist.lock().has_token());
                assert_eq!(state.db.pending(7).unwrap()[0].patch.progress, Some(4));
            }
        }
    }

    #[tokio::test]
    async fn non_auth_feature_errors_preserve_the_session_queue_and_cached_metadata() {
        for status in [503, 403] {
            let error = json!({"errors":[{"status":status,"message":"Feature temporarily unavailable"}],"data":null});
            let (api, _) = anilist::mock_api(vec![
                (status, error.clone()),
                (200, json!({"data":{"Media":{"mediaListEntry":{"id":22,"mediaId":1,"notes":"Old note","startedAt":null,"completedAt":null,"customLists":{}}},"Viewer":{"mediaListOptions":{"animeList":{"customLists":[]}}}}})),
                (status, error.clone()),
                (status, error.clone()),
                (status, error),
            ]).await;
            let state = state(api);
            pending_progress(&state);
            let cached = serde_json::to_string(&CachedEntryDetails {
                entry_id: 22,
                details: EntryDetails {
                    notes: "Cached note".into(),
                    ..Default::default()
                },
            })
            .unwrap();
            state.db.set_setting("entry_details:7:1", &cached).unwrap();
            state
                .db
                .set_setting(
                    "user_stats:7",
                    &serde_json::to_string(&UserStats {
                        count: 12,
                        ..Default::default()
                    })
                    .unwrap(),
                )
                .unwrap();
            let details = get_entry_details(1, &state).await.unwrap();
            assert_eq!(details.notes, "Cached note");
            assert!(details.warning.is_some());
            assert!(update_entry_details_target(
                1,
                Some("Unsaved note".into()),
                None,
                None,
                None,
                None,
                &state
            )
            .await
            .is_err());
            let stats = get_user_stats_inner(&state).await.unwrap();
            assert_eq!(stats.count, 12);
            assert!(stats.warning.is_some());
            assert!(mark_notifications_read_inner(&state).await.is_err());
            assert!(state.anilist.lock().has_token());
            assert_eq!(state.db.cached_user().unwrap().unwrap().id, 7);
            assert!(state.db.get_entry(1).unwrap().is_some());
            assert_eq!(state.db.pending(7).unwrap()[0].patch.progress, Some(4));
            assert_eq!(
                state
                    .db
                    .get_setting("entry_details:7:1")
                    .unwrap()
                    .as_deref(),
                Some(cached.as_str())
            );
        }
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn a_failed_cache_write_cannot_restore_notes_for_a_replaced_remote_entry() {
        let (api, _) = anilist::mock_api(vec![
            (
                200,
                json!({"data":{"Media":{"mediaListEntry":{
                    "id":99,"mediaId":1,"notes":"New entry notes",
                    "startedAt":null,"completedAt":null,"customLists":null
                }}}}),
            ),
            (
                503,
                json!({"errors":[{"message":"Temporarily unavailable"}]}),
            ),
        ])
        .await;
        let state = state(api);
        cache_entry_details(
            &state.db,
            7,
            1,
            22,
            &EntryDetails {
                notes: "Old entry notes".into(),
                ..Default::default()
            },
        );
        state
            .db
            .0
            .lock()
            .execute_batch(
                "CREATE TRIGGER refuse_cache_write BEFORE INSERT ON settings
             WHEN NEW.key = 'entry_details:7:1' BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        assert_eq!(
            get_entry_details(1, &state).await.unwrap().notes,
            "New entry notes"
        );
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().id, Some(22));
        assert!(get_entry_details(1, &state)
            .await
            .unwrap_err()
            .contains("503"));
    }

    fn seed_entry(db: &Db, status: &str, progress: i64) -> User {
        let user = User {
            id: 7,
            name: "Tester".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        };
        db.replace_account("test-session", &user).unwrap();
        db.upsert_media(&Media {
            id: 1,
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&ListEntry {
            id: Some(22),
            media_id: 1,
            status: status.into(),
            progress,
            repeat: 2,
            score: Some(70.0),
            ..Default::default()
        })
        .unwrap();
        user
    }

    fn state(mut api: AniList) -> Arc<AppState> {
        api.record_viewer(7);
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let user = seed_entry(&db, "COMPLETED", 12);
        Arc::new(AppState {
            anilist: Mutex::new(api),
            db: Arc::new(db),
            user: Mutex::new(Some(user)),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
            staged_progress: Mutex::new(None),
        })
    }

    fn remote() -> serde_json::Value {
        json!({"id":22,"mediaId":1,"status":"COMPLETED","progress":12,"repeat":2,"score":70})
    }

    #[tokio::test]
    async fn a_total_only_cache_preserves_pending_metadata() {
        let (api, _) =
            anilist::mock_api(vec![(503, json!({"errors":[{"message":"Unavailable"}]}))]).await;
        let state = state(api);
        state
            .db
            .upsert_media(&Media {
                id: 1,
                title_english: Some("Fixture Title".into()),
                ..Default::default()
            })
            .unwrap();
        crate::sync_queue::stage(
            &state,
            1,
            crate::sync_queue::Patch {
                progress: Some(11),
                ..Default::default()
            },
        )
        .unwrap();
        state.db.delete_media(1).unwrap();
        state.db.cache_episode_total(1, Some(12)).unwrap();

        assert!(state.db.get_media(1).unwrap().is_none());
        assert_eq!(state.db.episode_total(1).unwrap(), Some(12));
        assert!(state.db.entries_with_media().unwrap()[0].media.is_none());
        let mut pending = state.db.pending_change(7, 1).unwrap().unwrap();
        for deleting in [false, true] {
            pending.deleting = deleting;
            state.db.put_pending(7, &pending).unwrap();
            for entry in [
                get_entry(1, &state).await.unwrap().unwrap(),
                local_entries(&state).await.unwrap().remove(0),
            ] {
                let media = entry.media.unwrap();
                assert_eq!(media.display_title(), "Fixture Title");
                assert_eq!(media.episodes, Some(12));
            }
        }
        let summary = crate::sync_queue::get_pending_changes(&state)
            .await
            .unwrap();
        assert_eq!(summary[0].title, "Fixture Title");
        assert!(get_media_detail(1, &state).await.is_err());
    }

    #[tokio::test]
    async fn completion_uses_the_episode_total_from_a_cold_lookup() {
        for (existing, confirmed) in [(true, true), (false, true), (true, false)] {
            let mut before = remote();
            before["status"] = json!("CURRENT");
            before["progress"] = json!(3);
            let mut after = remote();
            if !confirmed {
                after["progress"] = json!(3);
            }
            let mut replies = vec![
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":existing.then_some(before)}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":after}})),
            ];
            if !confirmed {
                replies.push((
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":after}}}),
                ));
            }
            replies.push((200, json!({"data":{"Media":{
                    "id":1,"idMal":null,"title":{"romaji":null,"english":"Some Show","native":null},
                    "coverImage":null,"episodes":12,"format":"TV","status":"FINISHED",
                    "averageScore":null,"season":null,"seasonYear":null,"description":null,"nextAiringEpisode":null
            }}})));
            let (api, mut requests) = anilist::mock_api(replies).await;
            let state = state(api);
            state.db.delete_media(1).unwrap();
            state.db.delete_entry(1).unwrap();
            let saved = save_entry_inner(&state, 1, Some("COMPLETED".into()), None, None, None)
                .await
                .unwrap();
            requests.try_recv().unwrap();
            assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 12);
            assert_eq!((saved.status.as_str(), saved.progress), ("COMPLETED", 12));
            assert_eq!(state.db.pending(7).unwrap().is_empty(), confirmed);
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 12);
            assert_eq!(state.db.episode_total(1).unwrap(), Some(12));
            if !confirmed {
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            }
            assert_eq!(
                get_media(1, &state).await.unwrap().display_title(),
                "Some Show"
            );
            assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 1);
            assert_eq!(
                get_media(1, &state).await.unwrap().display_title(),
                "Some Show"
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn prompt_checks_remote_progress_before_sending() {
        let mut advanced = remote();
        advanced["progress"] = json!(8);
        advanced["status"] = json!("CURRENT");
        let (api, mut requests) = anilist::mock_api(vec![(
            200,
            json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":advanced}}}),
        )])
        .await;
        let state = state(api);
        let mut base = state.db.get_entry(1).unwrap().unwrap();
        base.progress = 2;
        base.status = "CURRENT".into();
        state.db.upsert_entry(&base).unwrap();
        state.emit(crate::EventKind::TrackingPrompt(crate::TrackingPrompt {
            media_id: 1,
            episode: 3,
            progress: 2,
            title: "Fixture".into(),
            raw_title: "Fixture 3".into(),
        }));

        let result =
            confirm_tracking_prompt(state.retained_tracking_prompt().unwrap(), 3, &state).await;
        let request = requests.try_recv().unwrap();
        assert!(
            request["query"]
                .as_str()
                .unwrap()
                .contains("mediaListEntry"),
            "{request}"
        );
        assert!(requests.try_recv().is_err());
        result.unwrap();
        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.conflict);
        assert_eq!(pending.base.unwrap().progress, 2);
        assert!(state.retained_tracking_prompt().is_none());
    }

    #[tokio::test]
    async fn final_episode_edits_complete_online_and_after_offline_retry() {
        for offline in [false, true] {
            for stepper in [false, true] {
                for previous_status in ["CURRENT", "REPEATING"] {
                    let mut before = remote();
                    before["status"] = json!(previous_status);
                    before["progress"] = json!(11);
                    let mut after = remote();
                    let finishing_rewatch = previous_status == "REPEATING";
                    after["repeat"] = json!(if finishing_rewatch { 3 } else { 2 });
                    let responses = if offline {
                        vec![
                            (503, json!({"errors":[{"message":"Unavailable"}]})),
                            (
                                200,
                                json!({"data":{"Media":{"id":1,"mediaListEntry":before}}}),
                            ),
                            (200, json!({"data":{"SaveMediaListEntry":after}})),
                        ]
                    } else {
                        vec![(200, json!({"data":{"SaveMediaListEntry":after}}))]
                    };
                    let (api, mut requests) = anilist::mock_api(responses).await;
                    let state = state(api);
                    let mut entry = state.db.get_entry(1).unwrap().unwrap();
                    entry.status = previous_status.into();
                    entry.progress = 11;
                    state.db.upsert_entry(&entry).unwrap();

                    let saved = if stepper {
                        set_progress_inner(&state, 1, 12, Some(11)).await
                    } else {
                        save_entry_inner(&state, 1, None, Some(12), None, None).await
                    }
                    .unwrap();
                    assert_eq!((saved.status.as_str(), saved.progress), ("COMPLETED", 12));
                    assert_eq!(saved.repeat, if finishing_rewatch { 3 } else { 2 });
                    let mut expected = json!({"id":22,"status":"COMPLETED","progress":12,"scoreFormat":"POINT_100"});
                    if finishing_rewatch {
                        expected["repeat"] = json!(3);
                    }
                    assert_eq!(requests.recv().await.unwrap()["variables"], expected);
                    if offline {
                        let pending = state.db.pending(7).unwrap();
                        assert_eq!(pending[0].patch.status.as_deref(), Some("COMPLETED"));
                        assert_eq!(pending[0].patch.progress, Some(12));
                        assert_eq!(pending[0].patch.repeat, finishing_rewatch.then_some(3));
                        crate::sync_queue::flush_unlocked(&state).await.unwrap();
                        requests.recv().await.unwrap();
                        assert_eq!(requests.recv().await.unwrap()["variables"], expected);
                    }
                    let cached = state.db.get_entry(1).unwrap().unwrap();
                    assert_eq!((cached.status.as_str(), cached.progress), ("COMPLETED", 12));
                    assert_eq!(cached.repeat, saved.repeat);
                    assert_eq!(cached.score, Some(70.0));
                    assert!(state.db.pending(7).unwrap().is_empty());
                }
            }
        }
    }

    fn assert_progress_preserved(state: &AppState) {
        let entry = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(
            (entry.status.as_str(), entry.progress, entry.repeat),
            ("COMPLETED", 12, 2)
        );
    }

    #[tokio::test]
    async fn remote_retries_leave_cached_reads_and_playback_state_available() {
        for operation in [
            "notifications",
            "statistics",
            "details",
            "sync",
            "queue",
            "save",
            "playback",
        ] {
            let (api, mut requests) = anilist::mock_api(vec![
                (429, json!({})),
                (503, json!({"errors":[{"message":"Unavailable"}]})),
            ])
            .await;
            let state = state(api);
            if operation == "playback" {
                let mut entry = state.db.get_entry(1).unwrap().unwrap();
                entry.status = "CURRENT".into();
                entry.progress = 11;
                state.db.upsert_entry(&entry).unwrap();
            }
            if operation == "queue" {
                crate::sync_queue::stage(
                    &state,
                    1,
                    crate::sync_queue::Patch {
                        score: Some(80.0),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let worker_state = state.clone();
            let worker = tokio::spawn(async move {
                match operation {
                    "notifications" => get_notifications_page_inner(1, &worker_state)
                        .await
                        .map(|_| ()),
                    "statistics" => get_user_stats_inner(&worker_state).await.map(|_| ()),
                    "details" => get_entry_details(1, &worker_state).await.map(|_| ()),
                    "sync" => sync_my_list_inner(&worker_state).await.map(|_| ()),
                    "queue" => {
                        let _remote = worker_state.remote_lock.lock().await;
                        crate::sync_queue::flush_unlocked(&worker_state).await
                    }
                    "playback" => watcher_set_progress(&worker_state, 1, 12, Some("test-session"))
                        .await
                        .map(|_| ()),
                    _ => save_entry_inner(&worker_state, 1, None, None, Some(80.0), None)
                        .await
                        .map(|_| ()),
                }
            });
            let first = requests.recv().await.unwrap();
            tokio::time::timeout(Duration::from_millis(200), async {
                assert_eq!(current_user_inner(&state).await.unwrap().unwrap().id, 7);
                let expected_progress = if operation == "playback" { 11 } else { 12 };
                assert_eq!(
                    local_entries_inner(&state).await.unwrap()[0].progress,
                    expected_progress
                );
                let _local = state.entry_lock.lock().await;
                assert_eq!(
                    state.anilist.lock().token().as_deref(),
                    Some("test-session")
                );
                if operation == "playback" {
                    let entry = state.db.get_entry(1).unwrap().unwrap();
                    assert_eq!(
                        (entry.status.as_str(), entry.progress, entry.repeat),
                        ("CURRENT", 11, 2)
                    );
                } else {
                    assert_progress_preserved(&state);
                }
            })
            .await
            .unwrap_or_else(|_| panic!("local state blocked behind {operation}"));
            assert!(
                !worker.is_finished(),
                "fixture must still be retrying {operation}"
            );
            let retry = tokio::time::timeout(Duration::from_secs(3), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retry, first, "retry changed the {operation} request");
            let result = worker.await.unwrap();
            if matches!(operation, "save" | "playback") {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().contains("Unavailable"), "{operation}");
            }
            assert!(
                requests.try_recv().is_err(),
                "extra request for {operation}"
            );
            let pending = state.db.pending(7).unwrap();
            if matches!(operation, "queue" | "save" | "playback") {
                assert_eq!(pending.len(), 1, "{operation}");
                assert!(!pending[0].conflict);
                assert!(pending[0].error.as_deref().unwrap().contains("Unavailable"));
                let base = pending[0].base.as_ref().unwrap();
                assert_eq!(base.progress, if operation == "playback" { 11 } else { 12 });
                if operation == "playback" {
                    assert!(!first["query"].as_str().unwrap().contains("mutation"));
                    assert_eq!(pending[0].patch.progress, Some(12));
                    assert_eq!(pending[0].patch.status.as_deref(), Some("COMPLETED"));
                } else {
                    assert_eq!(pending[0].patch.score, Some(80.0));
                }
            } else {
                assert!(pending.is_empty(), "{operation}");
            }
        }
    }

    fn editor_fixture(api: AniList, status: &str) -> (TestDirectory, crate::Core) {
        let dir = TestDirectory::new();
        let db = Db::open(&dir.0.join("kurisu.db")).unwrap();
        seed_entry(&db, status, 3);
        drop(db);
        let core = open_editor_profile(&dir, api);
        (dir, core)
    }

    fn open_editor_profile(dir: &TestDirectory, mut api: AniList) -> crate::Core {
        let core = crate::Core::open(
            dir.0.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(crate::core_tests::TestPlatform),
        )
        .unwrap();
        api.set_token(core.state().anilist.lock().token());
        api.record_viewer(7);
        *core.state().anilist.lock() = api;
        core
    }

    fn editor_target() -> crate::EntryEditTarget {
        crate::EntryEditTarget {
            account_id: Some(7),
            identity: crate::EntryIdentity::Remote(22),
        }
    }

    #[tokio::test]
    async fn removal_retry_requires_review_of_each_recreated_entry() {
        use crate::sync_queue::{
            flush_background, get_pending_changes, resolve_displayed_pending_change,
        };

        let lookup = |id| {
            let mut entry = remote();
            entry["id"] = json!(id);
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":entry}}}),
            )
        };
        let missing = (404, json!({"errors":[{"message":"Not Found."}]}));
        let deleted = |deleted| {
            (
                200,
                json!({"data":{"DeleteMediaListEntry":{"deleted":deleted}}}),
            )
        };
        for mode in [
            "refreshed",
            "before overlay",
            "stale",
            "unresolved",
            "twice",
        ] {
            let mut replies = match mode {
                "unresolved" => vec![
                    (400, json!({"errors":[{"message":"Lookup refused"}]})),
                    lookup(33),
                ],
                "refreshed" | "before overlay" => vec![deleted(false)],
                _ => vec![deleted(false), missing.clone(), lookup(33)],
            };
            if mode == "twice" {
                replies.extend([missing.clone(), lookup(44)]);
            }
            replies.push(deleted(true));
            let (api, mut requests) = anilist::mock_api(replies).await;
            let state = state(api);
            if mode == "unresolved" {
                state.db.delete_entry(1).unwrap();
                assert!(delete_entry_cmd(1, &state)
                    .await
                    .unwrap_err()
                    .contains("Lookup refused"));
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            } else {
                assert!(delete_entry_target(1, Some(editor_target()), &state)
                    .await
                    .unwrap_err()
                    .contains("declined"));
                assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
            }
            let first = get_pending_changes(&state).await.unwrap().remove(0);
            assert!(first.deleting && first.conflict);
            if matches!(mode, "refreshed" | "before overlay") {
                let mut entry = state.db.get_entry(1).unwrap().unwrap();
                entry.id = Some(33);
                state.db.upsert_entry(&entry).unwrap();
                if mode == "refreshed" {
                    local_entries(&state).await.unwrap();
                }
            }
            assert!(resolve_displayed_pending_change(true, &first, &state)
                .await
                .is_err());
            if matches!(mode, "stale" | "twice") {
                assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
            }
            if !matches!(mode, "refreshed" | "before overlay") {
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            }
            flush_background(&state).await.unwrap();
            assert!(requests.try_recv().is_err(), "{mode}");
            let mut review = get_pending_changes(&state).await.unwrap().remove(0);
            assert_ne!(review.revision, first.revision);
            assert!(review.deleting && review.conflict);
            let warning = review.error.as_deref().unwrap();
            assert!(warning.contains("Removal is pending") && warning.contains("#33"));
            assert!(resolve_displayed_pending_change(true, &first, &state)
                .await
                .is_err());
            assert!(requests.try_recv().is_err());
            if mode == "twice" {
                assert!(resolve_displayed_pending_change(true, &review, &state)
                    .await
                    .is_err());
                assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 33);
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
                assert!(requests.try_recv().is_err());
                let latest = get_pending_changes(&state).await.unwrap().remove(0);
                assert_ne!(latest.revision, review.revision);
                assert!(latest.error.as_deref().unwrap().contains("#44"));
                review = latest;
            }
            resolve_displayed_pending_change(true, &review, &state)
                .await
                .unwrap();
            assert_eq!(
                requests.try_recv().unwrap()["variables"]["id"],
                if mode == "twice" { 44 } else { 33 }
            );
            assert!(requests.try_recv().is_err());
            assert!(state.db.pending(7).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn pending_removal_blocks_metadata_and_mixed_saves_until_cancelled() {
        let details = json!({"id":22,"mediaId":1,"notes":"original","startedAt":null,"completedAt":null,"customLists":null});
        let read = (
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":details}}}),
        );
        let mut saved = details.clone();
        saved["notes"] = json!("edited");
        let (api, mut requests) = anilist::mock_api(vec![
            (
                200,
                json!({"data":{"DeleteMediaListEntry":{"deleted":false}}}),
            ),
            read.clone(),
            (
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":remote()}}}),
            ),
            read,
            (200, json!({"data":{"SaveMediaListEntry":saved}})),
        ])
        .await;
        let (_dir, core) = editor_fixture(api, "COMPLETED");
        let state = core.state();
        assert!(core
            .delete_editor_entry(1, editor_target())
            .await
            .unwrap_err()
            .contains("declined"));
        assert_eq!(
            core.get_editor_entry_details(1, editor_target())
                .await
                .unwrap()
                .notes,
            "original"
        );
        let key = "entry_details:7:1";
        let cached = state.db.get_setting(key).unwrap().unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
        assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 1);
        let save = || {
            core.update_editor_entry_details(
                1,
                editor_target(),
                Some("edited".into()),
                None,
                None,
                None,
            )
        };
        assert_eq!(
            save().await.unwrap_err(),
            crate::sync_queue::REMOVAL_PENDING
        );
        assert_eq!(
            core.update_editor_entry_details(
                1,
                editor_target(),
                None,
                Some(FuzzyDate {
                    year: Some(2025),
                    ..Default::default()
                }),
                None,
                crate::CustomListEdits::between(&[], &["Favorites".into()]),
            )
            .await
            .unwrap_err(),
            crate::sync_queue::REMOVAL_PENDING
        );
        assert_eq!(
            core.update_editor_entry(1, editor_target(), None, Some(4), None, None, 3, None)
                .await
                .unwrap_err(),
            crate::sync_queue::REMOVAL_PENDING
        );
        assert_eq!(
            state.db.get_setting(key).unwrap().as_deref(),
            Some(cached.as_str())
        );
        assert!(requests.try_recv().is_err());
        let review = core.get_pending_changes().await.unwrap().remove(0);
        core.resolve_pending_change(false, &review).await.unwrap();
        assert_eq!(save().await.unwrap().notes, "edited");
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 1);
        assert_eq!(requests.try_recv().unwrap()["variables"]["notes"], "edited");
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn discovery_completion_verifies_and_counts_a_rewatch_once_online_and_offline() {
        let mut before = remote();
        before["status"] = json!("REPEATING");
        before["progress"] = json!(3);
        let mut after = remote();
        after["repeat"] = json!(3);
        let read = |entry: &serde_json::Value| {
            (
                200,
                json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":entry}}}),
            )
        };
        let saved = (200, json!({"data":{"SaveMediaListEntry":after}}));
        for offline in [false, true] {
            let replies = if offline {
                vec![
                    (503, json!({"errors":[{"message":"Offline"}]})),
                    read(&before),
                    saved.clone(),
                ]
            } else {
                vec![read(&before), saved.clone(), read(&after), saved.clone()]
            };
            let (api, mut requests) = anilist::mock_api(replies).await;
            let (_dir, core) = editor_fixture(api, "REPEATING");
            for _ in 0..2 {
                let entry = core
                    .update_discovery_status(
                        1,
                        Some(7),
                        Some(crate::EntryIdentity::Remote(22)),
                        "COMPLETED".into(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    (entry.status.as_str(), entry.progress, entry.repeat),
                    ("COMPLETED", 12, 3)
                );
            }
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            if offline {
                let pending = core.get_pending_changes().await.unwrap().remove(0);
                assert_eq!((pending.progress, pending.repeat), (Some(12), Some(3)));
                assert!(requests.try_recv().is_err());
                assert!(core.sync_pending_changes().await.unwrap().is_empty());
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            }
            let first = requests.try_recv().unwrap();
            assert_eq!(first["variables"]["id"], 22);
            assert_eq!(first["variables"]["progress"], 12);
            assert_eq!(first["variables"]["repeat"], 3);
            if !offline {
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
                assert!(requests.try_recv().unwrap()["variables"]
                    .get("repeat")
                    .is_none());
            }
            assert!(requests.try_recv().is_err());
        }
        let mut replacement = before;
        replacement["id"] = json!(33);
        let (api, mut requests) = anilist::mock_api(vec![read(&replacement)]).await;
        let (_dir, core) = editor_fixture(api, "REPEATING");
        assert_eq!(
            core.update_discovery_status(
                1,
                Some(7),
                Some(crate::EntryIdentity::Remote(22)),
                "COMPLETED".into()
            )
            .await
            .unwrap_err(),
            DISCOVERY_ENTRY_CHANGED
        );
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn editor_progress_checks_anilist_before_saving_or_queues_offline() {
        for (remote_progress, offline) in [(9, false), (3, false), (3, true)] {
            let mut current = remote();
            current["status"] = json!("CURRENT");
            current["progress"] = json!(remote_progress);
            let mut responses = if offline {
                vec![(503, json!({"errors":[{"message":"Unavailable"}]}))]
            } else {
                vec![(
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":current}}}),
                )]
            };
            if !offline && remote_progress == 3 {
                current["progress"] = json!(4);
                responses.push((200, json!({"data":{"SaveMediaListEntry":current}})));
            }
            let (api, mut requests) = anilist::mock_api(responses).await;
            let (_dir, core) = editor_fixture(api, "CURRENT");
            let state = core.state();
            let result = core
                .update_editor_entry(
                    1,
                    editor_target(),
                    None,
                    Some(4),
                    None,
                    None,
                    3,
                    Some("POINT_100".into()),
                )
                .await;
            let lookup = requests.try_recv().unwrap();
            assert!(lookup["query"].as_str().unwrap().contains("mediaListEntry"));
            let pending = state.db.pending_change(7, 1).unwrap();
            if offline {
                assert_eq!(result.unwrap().progress, 4);
                let pending = pending.unwrap();
                assert_eq!(pending.base.unwrap().progress, 3);
                assert_eq!(pending.patch.progress, Some(4));
            } else if remote_progress == 3 {
                assert_eq!(result.unwrap().progress, 4);
                assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 4);
                assert!(pending.is_none());
            } else {
                assert!(result.unwrap_err().contains("Progress changed from 3 to 9"));
                assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 9);
                assert!(pending.is_none());
            }
            assert!(requests.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn editor_completion_uses_the_reported_total_and_omits_unknown_progress() {
        for total in [None, Some(15)] {
            let mut before = remote();
            before["status"] = json!("REPEATING");
            before["progress"] = json!(3);
            let mut after = before.clone();
            after["status"] = json!("COMPLETED");
            after["progress"] = json!(total.unwrap_or(3));
            if total.is_some() {
                after["repeat"] = json!(3);
            }
            let (api, mut requests) = anilist::mock_api(vec![
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":total,"mediaListEntry":before}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":after}})),
            ])
            .await;
            let (_dir, core) = editor_fixture(api, "REPEATING");
            let state = core.state();
            let result = core
                .update_editor_entry(
                    1,
                    editor_target(),
                    Some("COMPLETED".into()),
                    None,
                    None,
                    None,
                    3,
                    Some("POINT_100".into()),
                )
                .await
                .unwrap();
            assert_eq!(result.progress, total.unwrap_or(3));
            assert_eq!(state.db.episode_total(1).unwrap(), total);
            requests.try_recv().unwrap();
            let write = requests.try_recv().unwrap();
            assert_eq!(write["variables"]["status"], "COMPLETED");
            assert_eq!(
                write["variables"].get("progress"),
                total.map(|value| json!(value)).as_ref()
            );
            assert_eq!(
                write["variables"].get("repeat"),
                total.map(|_| json!(3)).as_ref()
            );
        }
    }

    #[tokio::test]
    async fn editor_custom_list_edits_preserve_unrelated_remote_memberships() {
        let entry = json!({
            "id":22,"mediaId":1,"notes":"","startedAt":null,"completedAt":null,
            "customLists":{"A":true,"B":false,"C":true,"D":true},
        });
        let mut saved = entry.clone();
        saved["customLists"] = json!({"A":true,"B":true,"C":true,"D":false});
        let (api, mut requests) = anilist::mock_api(vec![
            (
                200,
                json!({"data":{
                    "Media":{"id":1,"mediaListEntry":entry},
                    "Viewer":{"mediaListOptions":{"animeList":{"customLists":["A","B","C","D"]}}}
                }}),
            ),
            (200, json!({"data":{"SaveMediaListEntry":saved}})),
        ])
        .await;
        let (_dir, core) = editor_fixture(api, "CURRENT");
        let details = core
            .update_editor_entry_details(
                1,
                editor_target(),
                None,
                None,
                None,
                crate::CustomListEdits::between(
                    &["A".into(), "D".into()],
                    &["A".into(), "B".into()],
                ),
            )
            .await
            .unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 1);
        let write = requests.try_recv().unwrap();
        let vars = &write["variables"];
        assert_eq!(vars["id"], 22);
        for field in ["notes", "started", "completed"] {
            assert!(vars.get(field).is_none(), "{field}: {vars}");
        }
        let mut lists: Vec<String> = serde_json::from_value(vars["lists"].clone()).unwrap();
        lists.sort();
        assert_eq!(lists, ["A", "B", "C"]);
        assert_eq!(details.custom_lists, lists);
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn guarded_progress_and_discovery_do_not_write_a_replacement() {
        let mut replacement = remote();
        replacement["id"] = json!(33);
        let (api, mut requests) = anilist::mock_api(vec![(
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":replacement}}}),
        )])
        .await;
        let state = state(api);
        let original = state.db.get_entry(1).unwrap().unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(33),
                ..original.clone()
            })
            .unwrap();

        assert!(set_progress_inner_with_origin(
            &state,
            1,
            11,
            Some(12),
            Some((Some(7), original.identity())),
        )
        .await
        .is_err());
        let change_status = |identity| {
            save_entry_inner_checked_impl(
                &state,
                1,
                Some("PLANNING".into()),
                None,
                None,
                None,
                None,
                None,
                Some(EntryWriteTarget::Discovery {
                    account_id: Some(7),
                    identity,
                }),
            )
        };
        assert_eq!(
            change_status(Some(original.identity())).await.unwrap_err(),
            DISCOVERY_ENTRY_CHANGED
        );
        assert_eq!(
            change_status(None).await.unwrap_err(),
            DISCOVERY_ENTRY_CHANGED
        );
        assert!(requests.try_recv().is_err());

        state.db.delete_entry(1).unwrap();
        assert_eq!(
            change_status(None).await.unwrap_err(),
            DISCOVERY_ENTRY_CHANGED
        );
        let lookup = requests.try_recv().unwrap();
        assert!(lookup["query"].as_str().unwrap().starts_with("query"));
        assert!(requests.try_recv().is_err());
        let cached = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(
            (cached.id, cached.status, cached.progress),
            (Some(33), original.status, 12)
        );
        assert!(state.db.pending(7).unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_editor_cannot_cancel_a_recreated_queued_add() {
        let absent = (
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":null}}}),
        );
        let unavailable = (503, json!({"errors":[{"message":"Unavailable"}]}));
        let (api, mut requests) = anilist::mock_api(vec![
            unavailable.clone(),
            absent.clone(),
            unavailable,
            absent,
        ])
        .await;
        let state = state(api);
        state.db.delete_entry(1).unwrap();
        let add = || save_entry_inner(&state, 1, Some("PLANNING".into()), None, None, None);
        let first = add().await.unwrap();
        let target = crate::EntryEditTarget {
            account_id: Some(7),
            identity: first.identity(),
        };
        crate::sync_queue::resolve_pending_change(1, false, &state)
            .await
            .unwrap();
        assert!(state.db.get_entry(1).unwrap().is_none());
        let second = add().await.unwrap();
        assert_ne!(first.identity(), second.identity());
        for _ in 0..3 {
            assert_eq!(requests.recv().await.unwrap()["variables"]["mediaId"], 1);
        }
        let stale = delete_entry_target(1, Some(target), &state).await;
        assert_eq!(stale.unwrap_err(), EDITOR_ENTRY_CHANGED);
        assert!(requests.try_recv().is_err());
        assert_eq!(
            state.db.get_entry(1).unwrap().unwrap().identity(),
            second.identity()
        );
        assert!(state.db.pending_change(7, 1).unwrap().is_some());
        let target = crate::EntryEditTarget {
            account_id: Some(7),
            identity: second.identity(),
        };
        let other_account = crate::EntryEditTarget {
            account_id: Some(8),
            ..target.clone()
        };
        assert!(delete_entry_target(1, Some(other_account), &state)
            .await
            .unwrap_err()
            .contains("account changed"));
        assert!(requests.try_recv().is_err());
        delete_entry_target(1, Some(target), &state).await.unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert!(state.db.get_entry(1).unwrap().is_none());
        assert!(state.db.pending_change(7, 1).unwrap().is_none());
    }

    #[tokio::test]
    async fn superseded_refusals_cannot_replay_staged_mutations() {
        for (removal, status, body, ambiguous) in [
            (false, 400, json!({"errors":[{"message":"Refused"}]}), false),
            (
                false,
                401,
                json!({"errors":[{"message":"Invalid token"}]}),
                false,
            ),
            (true, 400, json!({"errors":[{"message":"Refused"}]}), false),
            (
                true,
                401,
                json!({"errors":[{"message":"Invalid token"}]}),
                false,
            ),
            (
                true,
                200,
                json!({"data":{"DeleteMediaListEntry":{"deleted":false}}}),
                false,
            ),
            (
                true,
                200,
                json!({"data":{"DeleteMediaListEntry":null}}),
                true,
            ),
            (
                true,
                503,
                json!({"errors":[{"message":"Unavailable"}]}),
                true,
            ),
        ] {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let (api, mut requests) =
                anilist::mock_api_gated(vec![(status, body)], Some(gate.clone())).await;
            let state = state(api);
            let editing = state.clone();
            let mut edit = tokio::spawn(async move {
                if removal {
                    delete_entry_cmd(1, &editing).await
                } else {
                    set_progress_inner(&editing, 1, 11, Some(12))
                        .await
                        .map(drop)
                }
            });
            identity_request_while_running(&mut requests, &mut edit).await;
            if !removal {
                assert_eq!(get_entry(1, &state).await.unwrap().unwrap().progress, 11);
            }
            state.cancel_login();
            gate.add_permits(1);

            assert_eq!(edit.await.unwrap().unwrap_err(), AUTH_REPLACED);
            let pending = state.db.pending(7).unwrap();
            if ambiguous {
                assert!(pending[0].deleting && pending[0].conflict);
            } else {
                assert!(pending.is_empty(), "{removal} {status}");
            }
            assert_progress_preserved(&state);
            crate::sync_queue::flush_background(&state).await.unwrap();
            assert!(requests.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn foreground_entry_requests_verify_the_saved_account() {
        for operation in [
            "cached",
            "uncached",
            "playback",
            "notes",
            "save notes",
            "notifications",
            "mark read",
        ] {
            let mut viewer = score_profile("POINT_100");
            viewer["data"]["Viewer"]["id"] = json!(8);
            let (api, mut requests) = anilist::mock_api(vec![(200, viewer)]).await;
            let state = state(api);
            state.anilist.lock().set_token(Some("test-session".into()));
            if operation == "uncached" {
                state.db.delete_entry(1).unwrap();
            }
            if operation == "playback" {
                let mut row = state.db.get_entry(1).unwrap().unwrap();
                row.status = "CURRENT".into();
                row.progress = 10;
                state.db.upsert_entry(&row).unwrap();
            }
            let result = match operation {
                "playback" => watcher_set_progress(&state, 1, 11, Some("test-session"))
                    .await
                    .map(drop),
                "notifications" => get_notifications_page_inner(1, &state).await.map(drop),
                "mark read" => mark_notifications_read_inner(&state).await,
                "notes" => get_entry_details(1, &state).await.map(drop),
                "save notes" => update_entry_details_target(
                    1,
                    Some("Edited".into()),
                    None,
                    None,
                    None,
                    None,
                    &state,
                )
                .await
                .map(drop),
                _ => save_entry_inner(&state, 1, Some("CURRENT".into()), Some(11), None, None)
                    .await
                    .map(drop),
            };
            assert_eq!(result.unwrap_err(), "Account changed");
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("Viewer"));
            assert!(requests.try_recv().is_err(), "{operation}");
            assert!(state.db.pending(7).unwrap().is_empty());
            assert!(state.db.get_setting("entry_details:7:1").unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn progress_after_a_queued_rewatch_finale_uses_the_revised_total() {
        for (manual, total, next, status, repeat) in [
            (true, 13, 13, "COMPLETED", 3),
            (true, 13, 10, "REPEATING", 2),
            (false, 14, 13, "REPEATING", 2),
        ] {
            let mut remote_base = remote();
            remote_base["status"] = json!("REPEATING");
            remote_base["progress"] = json!(11);
            let mut accepted = remote_base.clone();
            accepted["status"] = json!(status);
            accepted["progress"] = json!(next);
            accepted["repeat"] = json!(repeat);
            let (api, mut requests) = anilist::mock_api(vec![
                (503, json!({"errors":[{"message":"Offline"}]})),
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":total,"mediaListEntry":remote_base}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":accepted}})),
            ])
            .await;
            let state = state(api);
            let mut base = state.db.get_entry(1).unwrap().unwrap();
            base.status = "REPEATING".into();
            base.progress = 11;
            state.db.upsert_entry(&base).unwrap();
            let first = watcher_set_progress(&state, 1, 12, Some("test-session"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!((first.status.as_str(), first.repeat), ("COMPLETED", 3));
            state.db.cache_episode_total(1, Some(total)).unwrap();
            let saved = if manual {
                set_progress_inner(&state, 1, next, Some(12)).await.unwrap()
            } else {
                watcher_set_progress(&state, 1, next, Some("test-session"))
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(
                (saved.status.as_str(), saved.progress, saved.repeat),
                (status, next, repeat)
            );
            assert!(crate::sync_queue::sync_pending_changes(&state)
                .await
                .unwrap()
                .is_empty());
            for _ in 0..2 {
                assert!(requests.try_recv().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .starts_with("query"));
            }
            let mutation = requests.try_recv().unwrap();
            assert_eq!(mutation["variables"]["progress"], next);
            assert_eq!(
                mutation["variables"]["repeat"].as_i64(),
                (repeat == 3).then_some(3)
            );
            assert!(requests.try_recv().is_err());
        }
    }

    fn score_profile(format: &str) -> serde_json::Value {
        json!({"data":{"Viewer":{"id":7,"name":"Renamed","mediaListOptions":{"scoreFormat":format}}}})
    }

    fn score_snapshot(score: f64, more: bool, media_id: i64) -> serde_json::Value {
        let mut entry = remote();
        entry["id"] = json!(21 + media_id);
        entry["mediaId"] = json!(media_id);
        entry["score"] = json!(score);
        json!({"data":{"MediaListCollection":{"user":{"id":7},"hasNextChunk":more,"lists":[{"entries":[entry]}]}}})
    }

    fn conflicted_intent(state: &AppState) -> String {
        let (_, mut pending, _) = crate::sync_queue::stage(
            state,
            1,
            crate::sync_queue::Patch {
                progress: Some(11),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        pending.conflict = true;
        state.db.put_pending(7, &pending).unwrap();
        serde_json::to_string(&pending).unwrap()
    }

    async fn identity_request_while_running<T: std::fmt::Debug>(
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        task: &mut tokio::task::JoinHandle<T>,
    ) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                request = requests.recv() => request.expect("identity request channel closed"),
                result = task => panic!("identity task ended before the expected request: {result:?}"),
            }
        })
        .await
        .expect("identity request timed out")
    }

    #[tokio::test]
    async fn identity_sync_failures_preserve_snapshot_and_pending_intent() {
        for failure in ["id404", "later503", "viewer503", "viewer_mismatch"] {
            let replies = match failure {
                "id404" => vec![(
                    404,
                    json!({"errors":[{"message":"User not found","status":404}]}),
                )],
                "later503" => vec![
                    (200, score_snapshot(90.0, true, 2)),
                    (503, json!({"errors":[{"message":"Unavailable"}]})),
                ],
                "viewer503" => vec![
                    (200, score_snapshot(90.0, false, 2)),
                    (503, json!({"errors":[{"message":"Unavailable"}]})),
                ],
                _ => vec![
                    (200, score_snapshot(90.0, false, 2)),
                    (200, json!({"data":{"Viewer":{"id":9,"name":"Other"}}})),
                ],
            };
            let (api, mut requests) = anilist::mock_api(replies).await;
            let state = state(api);
            let pending = conflicted_intent(&state);
            assert!(sync_my_list_inner(&state).await.is_err(), "{failure}");
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().score, Some(70.0));
            assert!(state.db.get_entry(2).unwrap().is_none());
            assert!(state.anilist.lock().has_token());
            assert_eq!(state.db.cached_user().unwrap().unwrap().id, 7);
            assert_eq!(
                serde_json::to_string(&state.db.pending(7).unwrap()[0]).unwrap(),
                pending
            );
            while let Ok(request) = requests.try_recv() {
                assert!(request["variables"].get("userName").is_none());
            }
        }
    }

    async fn wait_for_intent_receivers(
        state: &AppState,
        ready: impl Fn(usize) -> bool,
        context: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready(state.auth_intent.receiver_count()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{context} timed out"));
    }

    #[tokio::test]
    async fn untracked_save_missing_media_failure_clears_projected_entry_and_marks_missing() {
        let lookup = (
            200,
            json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":null}}}),
        );
        let missing = (404, json!({"errors":[{"message":"Not Found"}]}));
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let (api, mut requests) =
            anilist::mock_api_gated(vec![lookup, missing], Some(gate.clone())).await;
        let state = state(api);
        state
            .db
            .upsert_media(&Media {
                id: 1,
                title_romaji: Some("Show".into()),
                episodes: Some(12),
                ..Default::default()
            })
            .unwrap();
        state.db.delete_entry(1).unwrap();
        state.refresh_matchers();
        assert!(state.matchers.lock().is_empty());

        let mut events = state.events.subscribe();
        let saving = state.clone();
        let mut job = tokio::spawn(async move {
            save_entry_inner(&saving, 1, Some("CURRENT".into()), Some(1), None, None).await
        });
        let _ = identity_request_while_running(&mut requests, &mut job).await;
        let _ = identity_request_while_running(&mut requests, &mut job).await;

        assert_eq!(get_entry(1, &state).await.unwrap().unwrap().progress, 1);
        let staged_revision = crate::sync_queue::get_pending_changes(&state)
            .await
            .unwrap()[0]
            .revision
            .clone();
        assert!(!staged_revision.is_empty());
        assert_eq!(state.matchers.lock().len(), 1);
        state.emit(crate::EventKind::TrackingPrompt(crate::TrackingPrompt {
            media_id: 1,
            episode: 2,
            title: "Show".into(),
            raw_title: "Show - 02".into(),
            progress: 1,
        }));
        assert!(state.retained_tracking_prompt().is_some());

        state
            .db
            .0
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_media_delete BEFORE DELETE ON media
                 BEGIN SELECT RAISE(ABORT, 'media cleanup failed'); END;",
            )
            .unwrap();
        gate.add_permits(1);

        let error = tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .expect("failed missing media save timed out")
            .unwrap()
            .unwrap_err();
        assert!(error.contains("media cleanup failed"), "{error}");
        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.missing_media && pending.conflict);
        let displayed = crate::sync_queue::get_pending_changes(&state)
            .await
            .unwrap();
        assert_eq!(displayed.len(), 1);
        assert!(displayed[0].missing_media && displayed[0].conflict);
        assert!(!displayed[0].revision.is_empty());
        assert_ne!(displayed[0].revision, staged_revision);
        assert!(state.db.get_entry(1).unwrap().is_none());
        assert!(state.matchers.lock().is_empty());
        assert!(state.retained_tracking_prompt().is_none());
        assert!(state.db.get_media(1).unwrap().is_some());
        let mut pending_events = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let crate::EventKind::PendingChanged(ids) = event.kind {
                pending_events.push(ids);
            }
        }
        assert_eq!(pending_events, vec![Some(vec![1])]);
    }

    #[tokio::test]
    async fn superseded_confirmed_save_settles_entry_total_and_pending() {
        for mode in [
            "cancel_plain",
            "cancel_total",
            "logout_total",
            "switch_account",
        ] {
            let confirm_total = matches!(mode, "cancel_total" | "logout_total");
            let mut saved = remote();
            if confirm_total {
                saved["status"] = json!("COMPLETED");
                saved["progress"] = json!(13);
            } else {
                saved["status"] = json!("PAUSED");
                saved["progress"] = json!(11);
            }
            let mut responses = vec![(200, json!({"data":{"SaveMediaListEntry":saved.clone()}}))];
            if confirm_total {
                responses.push((
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":13,"mediaListEntry":saved}}}),
                ));
            }
            let gate = Arc::new(tokio::sync::Semaphore::new(usize::from(confirm_total)));
            let (api, mut requests) = anilist::mock_api_gated(responses, Some(gate.clone())).await;
            let state = state(api);
            state
                .db
                .upsert_media(&Media {
                    id: 1,
                    title_romaji: Some("Fixture Show".into()),
                    episodes: Some(12),
                    ..Default::default()
                })
                .unwrap();
            let mut base = state.db.get_entry(1).unwrap().unwrap();
            base.status = "CURRENT".into();
            base.progress = 5;
            state.db.upsert_entry(&base).unwrap();
            state.refresh_matchers();
            let mut events = state.events.subscribe();

            let editing = state.clone();
            let mut task = tokio::spawn(async move {
                if confirm_total {
                    save_entry_inner(&editing, 1, Some("COMPLETED".into()), None, None, None).await
                } else {
                    save_entry_inner(&editing, 1, Some("PAUSED".into()), Some(11), None, None).await
                }
            });
            identity_request_while_running(&mut requests, &mut task).await;
            let mut signing_out = None;
            if confirm_total {
                identity_request_while_running(&mut requests, &mut task).await;
                let entry_guard = state.entry_lock.lock().await;
                let waiting = state.auth_intent.receiver_count();
                assert!(waiting >= 2);
                gate.add_permits(1);
                wait_for_intent_receivers(&state, |count| count < waiting, "confirm_total lookup")
                    .await;
                if mode == "logout_total" {
                    let mut job = Box::pin(logout(&state));
                    tokio::select! {
                        biased;
                        result = &mut job => panic!("logout bypassed remote_lock: {result:?}"),
                        _ = std::future::ready(()) => {}
                    }
                    signing_out = Some(job);
                } else {
                    state.cancel_login();
                }
                drop(entry_guard);
            } else if mode == "switch_account" {
                state.db.set_setting(USER_ID_KEY, "8").unwrap();
                state
                    .db
                    .upsert_entry(&ListEntry {
                        id: Some(88),
                        media_id: 1,
                        status: "CURRENT".into(),
                        progress: 9,
                        ..Default::default()
                    })
                    .unwrap();
                gate.add_permits(1);
            } else {
                state.cancel_login();
                gate.add_permits(1);
            }
            assert_eq!(task.await.unwrap().unwrap_err(), AUTH_REPLACED, "{mode}");
            assert!(events.try_recv().is_err(), "{mode}");
            assert!(state.db.pending(7).unwrap().is_empty(), "{mode}");

            if let Some(job) = signing_out {
                job.await.unwrap();
                assert!(!state.anilist.lock().has_token());
                assert_eq!(state.db.episode_total(1).unwrap(), Some(13));
                assert!(state.db.pending(7).unwrap().is_empty());
            } else if mode == "switch_account" {
                let replacement = state.db.get_entry(1).unwrap().unwrap();
                assert_eq!((replacement.id, replacement.progress), (Some(88), 9));
            } else {
                let cached = state.db.get_entry(1).unwrap().unwrap();
                if confirm_total {
                    assert_eq!((cached.status.as_str(), cached.progress), ("COMPLETED", 13));
                    assert_eq!(state.db.episode_total(1).unwrap(), Some(13));
                    assert_eq!(cached.media.unwrap().episodes, Some(13));
                } else {
                    assert_eq!((cached.status.as_str(), cached.progress), ("PAUSED", 11));
                }
                crate::sync_queue::flush_background(&state).await.unwrap();
                assert!(requests.try_recv().is_err(), "{mode}");
            }
        }
    }

    #[tokio::test]
    async fn superseded_confirmed_delete_settles_entry_and_does_not_resurrect_queue() {
        for mode in [
            "cancel_deleted",
            "logout_deleted",
            "absent_none",
            "absent_404",
            "live_retry",
            "switch_account",
        ] {
            let absent_lookup = matches!(mode, "absent_none" | "absent_404");
            let responses = match mode {
                "absent_none" => vec![
                    (404, json!({"errors":[{"message":"Not Found"}]})),
                    (
                        200,
                        json!({"data":{"Media":{"id":1,"mediaListEntry":null}}}),
                    ),
                ],
                "absent_404" => vec![
                    (404, json!({"errors":[{"message":"Not Found"}]})),
                    (404, json!({"errors":[{"message":"Not Found"}]})),
                ],
                "live_retry" => {
                    let live = remote();
                    vec![
                        (404, json!({"errors":[{"message":"Not Found"}]})),
                        (
                            200,
                            json!({"data":{"Media":{"id":1,"mediaListEntry":live}}}),
                        ),
                        (
                            200,
                            json!({"data":{"DeleteMediaListEntry":{"deleted":true}}}),
                        ),
                    ]
                }
                _ => vec![(
                    200,
                    json!({"data":{"DeleteMediaListEntry":{"deleted":true}}}),
                )],
            };
            let initial_permits = match mode {
                "live_retry" => 2,
                _ if absent_lookup => 1,
                _ => 0,
            };
            let gate = Arc::new(tokio::sync::Semaphore::new(initial_permits));
            let (api, mut requests) = anilist::mock_api_gated(responses, Some(gate.clone())).await;
            let state = state(api);
            state
                .db
                .upsert_media(&Media {
                    id: 1,
                    title_romaji: Some("Fixture Show".into()),
                    episodes: Some(12),
                    ..Default::default()
                })
                .unwrap();
            state.refresh_matchers();
            assert!(!state.matchers.lock().is_empty());
            if absent_lookup || mode == "live_retry" {
                crate::sync_queue::stage(
                    &state,
                    1,
                    crate::sync_queue::Patch {
                        progress: Some(11),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let editing = state.clone();
            let mut task = tokio::spawn(async move { delete_entry_cmd(1, &editing).await });
            identity_request_while_running(&mut requests, &mut task).await;
            let mut events = state.events.subscribe();
            let mut signing_out = None;
            if absent_lookup {
                identity_request_while_running(&mut requests, &mut task).await;
                let entry_guard = state.entry_lock.lock().await;
                let waiting = state.auth_intent.receiver_count();
                assert!(waiting >= 2);
                gate.add_permits(1);
                wait_for_intent_receivers(&state, |count| count < waiting, "absent delete lookup")
                    .await;
                state.cancel_login();
                drop(entry_guard);
            } else if mode == "live_retry" {
                identity_request_while_running(&mut requests, &mut task).await;
                let retry_delete = identity_request_while_running(&mut requests, &mut task).await;
                assert_eq!(retry_delete["variables"]["id"], 22);
                state.cancel_login();
                gate.add_permits(1);
            } else if mode == "switch_account" {
                state.db.set_setting(USER_ID_KEY, "8").unwrap();
                state
                    .db
                    .upsert_entry(&ListEntry {
                        id: Some(88),
                        media_id: 1,
                        status: "CURRENT".into(),
                        progress: 9,
                        ..Default::default()
                    })
                    .unwrap();
                gate.add_permits(1);
            } else if mode == "logout_deleted" {
                let mut job = Box::pin(logout(&state));
                tokio::select! {
                    biased;
                    result = &mut job => panic!("logout bypassed remote_lock: {result:?}"),
                    _ = std::future::ready(()) => {}
                }
                signing_out = Some(job);
                gate.add_permits(1);
            } else {
                state.cancel_login();
                gate.add_permits(1);
            }
            assert_eq!(task.await.unwrap().unwrap_err(), AUTH_REPLACED, "{mode}");
            assert!(events.try_recv().is_err(), "{mode}");
            assert!(state.db.pending(7).unwrap().is_empty(), "{mode}");
            if let Some(job) = signing_out {
                job.await.unwrap();
                assert!(!state.anilist.lock().has_token());
                assert!(state.db.pending(7).unwrap().is_empty());
            } else if mode == "switch_account" {
                let replacement = state.db.get_entry(1).unwrap().unwrap();
                assert_eq!((replacement.id, replacement.progress), (Some(88), 9));
            } else {
                assert!(state.db.get_entry(1).unwrap().is_none(), "{mode}");
                assert!(state.matchers.lock().is_empty(), "{mode}");
                crate::sync_queue::flush_background(&state).await.unwrap();
                assert!(requests.try_recv().is_err(), "{mode}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incompatible_score_write_stays_conflicted_on_postflight_failure_and_supersession() {
        let expected_refusal = "AniList did not confirm the requested score or rewatch count. Review this saved change.";
        for mode in [
            "viewer_replaced",
            "total_replaced",
            "viewer_401",
            "viewer_503",
            "viewer_400",
            "viewer_other_account",
        ] {
            let mut completed = remote();
            completed["status"] = json!("COMPLETED");
            completed["progress"] = json!(13);
            completed["score"] = json!(70);
            let mut responses = vec![(200, score_profile("POINT_100"))];
            match mode {
                "total_replaced" => {
                    responses.push((
                        200,
                        json!({"data":{"SaveMediaListEntry":completed.clone()}}),
                    ));
                    responses.push((
                        200,
                        json!({"data":{"Media":{"id":1,"episodes":13,"mediaListEntry":completed}}}),
                    ));
                }
                "viewer_401" => {
                    responses.push((200, json!({"data":{"SaveMediaListEntry":remote()}})));
                    responses.push((
                        401,
                        json!({"errors":[{"message":"Invalid token","status":401}]}),
                    ));
                    responses.push((200, score_profile("POINT_100")));
                }
                "viewer_503" => {
                    responses.push((200, json!({"data":{"SaveMediaListEntry":remote()}})));
                    responses.push((503, json!({"errors":[{"message":"Unavailable"}]})));
                }
                "viewer_400" => {
                    responses.push((200, json!({"data":{"SaveMediaListEntry":remote()}})));
                    responses.push((
                        400,
                        json!({"errors":[{"message":"Invalid Viewer request","status":400}]}),
                    ));
                }
                "viewer_other_account" => {
                    let mut other = score_profile("POINT_100");
                    other["data"]["Viewer"]["id"] = json!(8);
                    responses.push((200, json!({"data":{"SaveMediaListEntry":remote()}})));
                    responses.push((200, other));
                }
                _ => {
                    responses.push((200, json!({"data":{"SaveMediaListEntry":remote()}})));
                    responses.push((200, score_profile("POINT_5")));
                }
            }
            let gated = matches!(mode, "viewer_replaced" | "total_replaced");
            let gate = Arc::new(tokio::sync::Semaphore::new(if gated { 2 } else { 10 }));
            let (api, mut requests) = anilist::mock_api_gated(responses, Some(gate.clone())).await;
            let state = state(api);
            let mut base = state.db.get_entry(1).unwrap().unwrap();
            base.status = "CURRENT".into();
            base.progress = 5;
            state.db.upsert_entry(&base).unwrap();
            let mut events = state.events.subscribe();

            let editing = state.clone();
            let mut task = tokio::spawn(async move {
                if mode == "total_replaced" {
                    save_entry_inner(
                        &editing,
                        1,
                        Some("COMPLETED".into()),
                        None,
                        Some(80.0),
                        None,
                    )
                    .await
                } else {
                    save_entry_inner(&editing, 1, None, None, Some(80.0), None).await
                }
            });
            if gated {
                for _ in 0..3 {
                    identity_request_while_running(&mut requests, &mut task).await;
                }
                if mode == "total_replaced" {
                    let entry_guard = state.entry_lock.lock().await;
                    let waiting = state.auth_intent.receiver_count();
                    assert!(waiting >= 2);
                    gate.add_permits(1);
                    wait_for_intent_receivers(
                        &state,
                        |count| count < waiting,
                        "total_replaced lookup",
                    )
                    .await;
                    state.cancel_login();
                    drop(entry_guard);
                } else {
                    state.cancel_login();
                    gate.add_permits(1);
                }
                assert_eq!(task.await.unwrap().unwrap_err(), AUTH_REPLACED, "{mode}");
                assert!(events.try_recv().is_err(), "{mode}");
            } else if mode == "viewer_401" {
                let auth_expired = async {
                    loop {
                        if let crate::EventKind::AuthExpired = events.recv().await.unwrap().kind {
                            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
                            assert!(pending.conflict);
                            assert_eq!(pending.error.as_deref(), Some(expected_refusal));
                            assert_eq!(pending.retry_error.as_deref(), Some(SESSION_EXPIRED));
                            break;
                        }
                    }
                };
                let (result, ()) = tokio::join!(task, auth_expired);
                assert_eq!(result.unwrap().unwrap_err(), SESSION_EXPIRED);
                assert!(!state.anilist.lock().has_token());
                login_with_token("renewed-session".into(), &state, None)
                    .await
                    .unwrap();
            } else if mode == "viewer_503" {
                task.await.unwrap().unwrap();
            } else if mode == "viewer_other_account" {
                assert_eq!(task.await.unwrap().unwrap_err(), "Account changed");
                let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                    matches!(
                        event.kind,
                        crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1]
                    )
                });
                assert!(notified, "{mode}");
            } else {
                assert!(task.await.unwrap().is_err(), "{mode}");
            }

            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert!(pending.conflict, "{mode}");
            assert_eq!(pending.error.as_deref(), Some(expected_refusal), "{mode}");
            assert_eq!(
                pending.retry_error.is_some(),
                matches!(mode, "viewer_401" | "viewer_503" | "viewer_400"),
                "{mode}"
            );
            assert_eq!(pending.patch.score, Some(80.0), "{mode}");
            while requests.try_recv().is_ok() {}
            crate::sync_queue::flush_background(&state).await.unwrap();
            assert!(requests.try_recv().is_err(), "{mode}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn superseded_confirmed_entry_details_save_updates_offline_cache() {
        let initial = EntryDetails {
            notes: "Old note".into(),
            started_at: Some(FuzzyDate {
                year: Some(2024),
                month: Some(1),
                day: Some(2),
            }),
            completed_at: None,
            custom_lists: vec!["OldList".into()],
            available_custom_lists: vec!["Favorites".into(), "OldList".into()],
            cached_at: Some(100),
            warning: None,
        };
        let initial_json = serde_json::to_string(&initial).unwrap();
        let confirmed_started = FuzzyDate {
            year: Some(2024),
            month: Some(3),
            day: Some(4),
        };
        let confirmed_completed = FuzzyDate {
            year: Some(2024),
            month: Some(4),
            day: Some(5),
        };
        let lookup_reply = (
            200,
            json!({
                "data": {
                    "Media": {
                        "mediaListEntry": {
                            "id": 22,
                            "mediaId": 1,
                            "notes": "Old note",
                            "startedAt": {"year": 2024, "month": 1, "day": 2},
                            "completedAt": null,
                            "customLists": {"Favorites": false, "Rewatch": false}
                        }
                    },
                    "Viewer": {
                        "mediaListOptions": {
                            "animeList": {"customLists": ["Favorites", "Rewatch"]}
                        }
                    }
                }
            }),
        );
        let save_reply = (
            200,
            json!({
                "data": {
                    "SaveMediaListEntry": {
                        "id": 22,
                        "mediaId": 1,
                        "notes": "Confirmed note",
                        "startedAt": {"year": 2024, "month": 3, "day": 4},
                        "completedAt": {"year": 2024, "month": 4, "day": 5},
                        "customLists": {"Favorites": true, "Rewatch": false}
                    }
                }
            }),
        );

        for mode in [
            "cancel_save",
            "logout_save",
            "cancel_lookup",
            "save_503_cancel",
            "save_404_cancel",
            "save_401_logout",
        ] {
            let responses = match mode {
                "cancel_lookup" => vec![lookup_reply.clone()],
                "save_503_cancel" => vec![
                    lookup_reply.clone(),
                    (503, json!({"errors": [{"message": "Unavailable"}]})),
                ],
                "save_404_cancel" => vec![
                    lookup_reply.clone(),
                    (
                        404,
                        json!({"errors": [{"message": "Not Found", "status": 404}]}),
                    ),
                ],
                "save_401_logout" => vec![
                    lookup_reply.clone(),
                    (
                        401,
                        json!({"errors": [{"message": "Invalid token", "status": 401}]}),
                    ),
                ],
                _ => vec![lookup_reply.clone(), save_reply.clone()],
            };
            let initial_permits = usize::from(mode != "cancel_lookup");
            let gate = Arc::new(tokio::sync::Semaphore::new(initial_permits));
            let (api, mut requests) = anilist::mock_api_gated(responses, Some(gate.clone())).await;
            let state = state(api);
            state
                .db
                .set_setting("entry_details:7:1", &initial_json)
                .unwrap();
            let mut events = state.events.subscribe();

            let editing = state.clone();
            let started = confirmed_started.clone();
            let completed = confirmed_completed.clone();
            let mut task = tokio::spawn(async move {
                update_entry_details_target(
                    1,
                    Some("Confirmed note".into()),
                    Some(started),
                    Some(completed),
                    crate::CustomListEdits::between(&[], &["Favorites".into()]),
                    None,
                    &editing,
                )
                .await
            });

            let lookup = identity_request_while_running(&mut requests, &mut task).await;
            assert!(lookup["query"].as_str().unwrap().starts_with("query"));
            let mut signing_out = None;
            if mode == "cancel_lookup" {
                state.cancel_login();
                gate.add_permits(1);
            } else {
                let mutation = identity_request_while_running(&mut requests, &mut task).await;
                assert!(
                    mutation["query"].as_str().unwrap().starts_with("mutation"),
                    "{mode}"
                );
                if matches!(mode, "logout_save" | "save_401_logout") {
                    let mut job = Box::pin(logout(&state));
                    tokio::select! {
                        biased;
                        result = &mut job => panic!("logout bypassed remote_lock: {result:?}"),
                        _ = std::future::ready(()) => {}
                    }
                    signing_out = Some(job);
                } else {
                    state.cancel_login();
                }
                gate.add_permits(1);
            }

            assert_eq!(task.await.unwrap().unwrap_err(), AUTH_REPLACED, "{mode}");
            assert!(events.try_recv().is_err(), "{mode}");
            assert!(requests.try_recv().is_err(), "{mode}");

            if let Some(job) = signing_out {
                job.await.unwrap();
                assert!(!state.anilist.lock().has_token(), "{mode}");
            } else {
                assert!(state.anilist.lock().has_token(), "{mode}");
            }

            let raw = state.db.get_setting("entry_details:7:1").unwrap().unwrap();
            if matches!(mode, "cancel_save" | "logout_save") {
                let cached: EntryDetails = serde_json::from_str(&raw).unwrap();
                assert_eq!(cached.notes, "Confirmed note", "{mode}");
                assert_eq!(cached.started_at, Some(confirmed_started.clone()), "{mode}");
                assert_eq!(
                    cached.completed_at,
                    Some(confirmed_completed.clone()),
                    "{mode}"
                );
                assert_eq!(cached.custom_lists, vec!["Favorites".to_string()], "{mode}");
                assert_eq!(
                    cached.available_custom_lists,
                    vec!["Favorites".to_string(), "Rewatch".to_string()],
                    "{mode}"
                );
                assert!(cached.cached_at.is_some_and(|ts| ts > 100), "{mode}");
            } else {
                assert_eq!(raw, initial_json, "{mode}");
            }
        }
    }

    #[tokio::test]
    async fn refused_foreground_write_stays_conflicted_when_cache_write_fails() {
        for fail_media in [true, false] {
            let mut clamped = remote();
            clamped["status"] = json!("COMPLETED");
            clamped["progress"] = json!(10);
            let (api, mut requests) = anilist::mock_api(vec![
                (200, json!({"data":{"SaveMediaListEntry":clamped}})),
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":10,"mediaListEntry":clamped}}}),
                ),
            ])
            .await;
            let state = state(api);
            let mut entry = state.db.get_entry(1).unwrap().unwrap();
            entry.status = "CURRENT".into();
            entry.progress = 11;
            state.db.upsert_entry(&entry).unwrap();
            let trigger = if fail_media {
                "CREATE TRIGGER fail_cache BEFORE UPDATE ON media
                 BEGIN SELECT RAISE(FAIL, 'media cache write failed'); END;"
            } else {
                "CREATE TRIGGER fail_cache BEFORE INSERT ON list_entry
                 BEGIN SELECT RAISE(FAIL, 'entry cache write failed'); END;"
            };
            state.db.0.lock().execute_batch(trigger).unwrap();

            let mut events = state.events.subscribe();
            let error = save_entry_inner(&state, 1, None, Some(12), None, None)
                .await
                .unwrap_err();
            assert!(
                error.contains(if fail_media {
                    "media cache write failed"
                } else {
                    "entry cache write failed"
                }),
                "{error}"
            );
            assert!(requests.try_recv().is_ok());
            assert!(requests.try_recv().is_ok());
            assert!(requests.try_recv().is_err());
            let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                matches!(
                    event.kind,
                    crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1]
                )
            });
            assert!(notified, "fail_media={fail_media}");
            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert!(pending.conflict, "fail_media={fail_media}");
            assert!(
                pending.rejected_progress.is_some(),
                "fail_media={fail_media}"
            );

            state
                .db
                .0
                .lock()
                .execute_batch("DROP TRIGGER fail_cache")
                .unwrap();
            crate::sync_queue::flush_background(&state).await.unwrap();
            assert!(
                requests.try_recv().is_err(),
                "background sync must not replay a refused write (fail_media={fail_media})"
            );
        }
    }

    #[tokio::test]
    async fn fetch_torrents_waits_for_entry_lock_and_ignores_signed_out_matchers() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (api, _) = anilist::mock_api(vec![]).await;
        let state = state(api);
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let feed = format!("http://{address}/feed");
        state
            .db
            .set_setting("rss_feeds", &json!([feed]).to_string())
            .unwrap();
        state
            .db
            .upsert_media(&Media {
                id: 1,
                title_english: Some("Steins;Gate".into()),
                episodes: Some(24),
                ..Default::default()
            })
            .unwrap();
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        entry.status = "CURRENT".into();
        entry.progress = 2;
        state.db.upsert_entry(&entry).unwrap();
        state.refresh_matchers();

        let body = "<rss><channel><item><title>[Group] Steins;Gate - 03 [1080p].mkv</title>\
                    <link>https://example.invalid/3</link><guid>ep-3</guid></item></channel></rss>";
        let first_served = Arc::new(tokio::sync::Notify::new());
        let served_notify = first_served.clone();
        let responder = tokio::spawn(async move {
            for index in 0..2 {
                let (socket, _) = server.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
                if index == 0 {
                    served_notify.notify_one();
                }
            }
        });

        let guard = state.entry_lock.lock().await;
        let worker = state.clone();
        let mut fetch = tokio::spawn(async move { fetch_torrents(&worker).await });
        first_served.notified().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !fetch.is_finished(),
            "fetch_torrents must wait for entry_lock before reading matchers and list progress"
        );
        entry.progress = 3;
        state.db.upsert_entry(&entry).unwrap();
        drop(guard);

        let result = (&mut fetch).await.unwrap().unwrap();
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].media_id, Some(1));
        assert!(
            !result.items[0].is_new,
            "episode 3 should not be marked new after progress reached 3"
        );

        state.anilist.lock().set_token(None);
        let signed_out = fetch_torrents(&state).await.unwrap();
        assert_eq!(signed_out.items.len(), 1);
        assert!(signed_out.items[0].media_id.is_none());
        assert!(!signed_out.items[0].is_new);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn authenticated_catalog_reads_expire_session_on_401_and_protect_replacement_session() {
        let auth_err = || (401, json!({"errors":[{"message":"Invalid token"}]}));
        for kind in ["search", "season", "recs", "media", "schedule"] {
            let (api, _) = anilist::mock_api(vec![auth_err()]).await;
            let state = state(api);
            let (_, pending, _) = crate::sync_queue::stage(
                &state,
                1,
                crate::sync_queue::Patch {
                    progress: Some(11),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
            state.db.put_pending(7, &pending).unwrap();
            let mut events = state.events.subscribe();

            let err = match kind {
                "search" => search_anime_page("test".into(), 1, &[], &state)
                    .await
                    .unwrap_err(),
                "season" => get_season("SPRING".into(), 2026, &state).await.unwrap_err(),
                "recs" => get_recommendations(1, &state).await.unwrap_err(),
                "media" => get_media(999, &state).await.unwrap_err(),
                "schedule" => get_airing_schedule(100, 200, &state).await.unwrap_err(),
                _ => unreachable!(),
            };
            assert_eq!(err, SESSION_EXPIRED, "{kind}");
            assert!(state.anilist.lock().token().is_none(), "{kind}");
            assert_eq!(
                state.db.pending(7).unwrap().len(),
                1,
                "pending queue must stay intact on 401 for {kind}"
            );
            let expired = std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event.kind, crate::EventKind::AuthExpired));
            assert!(expired, "AuthExpired missing for {kind}");

            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let (api, mut requests) =
                anilist::mock_api_gated(vec![auth_err()], Some(gate.clone())).await;
            let state = state_with_api(api);
            let worker = state.clone();
            let task = tokio::spawn(async move {
                match kind {
                    "search" => search_anime_page("test".into(), 1, &[], &worker)
                        .await
                        .map(|_| ()),
                    "season" => get_season("SPRING".into(), 2026, &worker).await.map(|_| ()),
                    "recs" => get_recommendations(1, &worker).await.map(|_| ()),
                    "media" => get_media(999, &worker).await.map(|_| ()),
                    "schedule" => get_airing_schedule(100, 200, &worker).await.map(|_| ()),
                    _ => unreachable!(),
                }
            });
            tokio::time::timeout(Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
                .unwrap();
            state
                .anilist
                .lock()
                .set_token(Some("replacement-token".into()));
            gate.add_permits(1);
            let err = task.await.unwrap().unwrap_err();
            assert_eq!(err, "Your AniList account changed. Try again.", "{kind}");
            assert_eq!(
                state.anilist.lock().token().as_deref(),
                Some("replacement-token"),
                "late 401 expired replacement session for {kind}"
            );
        }

        fn state_with_api(api: AniList) -> Arc<AppState> {
            state(api)
        }
    }

    #[tokio::test]
    async fn dispatched_retryable_save_records_error_and_notifies_when_local_cache_fails() {
        for mode in ["post_viewer_503", "save_503", "unconfirmed_episode_cache"] {
            let replies = match mode {
                "post_viewer_503" => {
                    let mut saved = remote();
                    saved["score"] = json!(80);
                    vec![
                        (
                            200,
                            json!({"data":{"Viewer":{"id":7,"name":"User",
                                "mediaListOptions":{"scoreFormat":"POINT_100"}}}}),
                        ),
                        (200, json!({"data":{"SaveMediaListEntry":saved}})),
                        (503, json!({"errors":[{"message":"Viewer unavailable"}]})),
                    ]
                }
                "save_503" => vec![(503, json!({"errors":[{"message":"AniList unavailable"}]}))],
                "unconfirmed_episode_cache" => {
                    let mut saved = remote();
                    saved["status"] = json!("COMPLETED");
                    saved["progress"] = json!(13);
                    let mut readback = remote();
                    readback["status"] = json!("COMPLETED");
                    readback["progress"] = json!(12);
                    vec![
                        (200, json!({"data":{"SaveMediaListEntry":saved}})),
                        (
                            200,
                            json!({"data":{"Media":{"id":1,"episodes":13,"mediaListEntry":readback}}}),
                        ),
                    ]
                }
                _ => unreachable!(),
            };
            let (api, _) = anilist::mock_api(replies).await;
            let state = state(api);
            let sql = if mode == "unconfirmed_episode_cache" {
                "CREATE TEMP TRIGGER fail_cache BEFORE UPDATE ON media
                 WHEN NEW.episodes = 13
                 BEGIN SELECT RAISE(ABORT, 'media blocked'); END;"
            } else {
                "CREATE TEMP TRIGGER fail_cache BEFORE INSERT ON list_entry
                 BEGIN SELECT RAISE(ABORT, 'list_entry blocked'); END;"
            };
            state.db.0.lock().execute_batch(sql).unwrap();
            let mut events = state.events.subscribe();

            let err = match mode {
                "post_viewer_503" => save_entry_inner(&state, 1, None, None, Some(80.0), None)
                    .await
                    .unwrap_err(),
                "save_503" => save_entry_inner(&state, 1, None, Some(4), None, None)
                    .await
                    .unwrap_err(),
                "unconfirmed_episode_cache" => {
                    save_entry_inner(&state, 1, Some("COMPLETED".into()), None, None, None)
                        .await
                        .unwrap_err()
                }
                _ => unreachable!(),
            };
            assert!(
                err.contains(if mode == "unconfirmed_episode_cache" {
                    "media blocked"
                } else {
                    "list_entry blocked"
                }),
                "{mode}: {err}"
            );
            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert!(!pending.conflict, "{mode}");
            assert!(pending.error.is_some(), "{mode}: error not recorded");
            let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                matches!(
                    event.kind,
                    crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1]
                )
            });
            assert!(notified, "{mode}: PendingChanged should be emitted");
        }
    }

    #[tokio::test]
    async fn delete_auth_rejection_preserves_prior_queue_and_avoids_phantom_conflict() {
        let auth_401 = (401, json!({"errors":[{"message":"Invalid token"}]}));
        for mode in [
            "clean_delete_401",
            "clean_lookup_401",
            "queued_edit_delete_401",
            "queued_add_lookup_401",
            "queued_delete_flush_401",
        ] {
            let replies = if mode == "queued_delete_flush_401" {
                vec![
                    auth_401.clone(),
                    (
                        200,
                        json!({"data":{"Viewer":{"id":7,"name":"User",
                            "mediaListOptions":{"scoreFormat":"POINT_100"}}}}),
                    ),
                    (
                        200,
                        json!({"data":{"DeleteMediaListEntry":{"deleted":true}}}),
                    ),
                ]
            } else {
                vec![auth_401.clone()]
            };
            let (api, _) = anilist::mock_api(replies).await;
            let state = state(api);
            match mode {
                "clean_lookup_401" => {
                    state.db.delete_entry(1).unwrap();
                }
                "queued_edit_delete_401" => {
                    crate::sync_queue::stage(
                        &state,
                        1,
                        crate::sync_queue::Patch {
                            progress: Some(4),
                            score: Some(80.0),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                }
                "queued_add_lookup_401" => {
                    state.db.delete_entry(1).unwrap();
                    crate::sync_queue::stage(
                        &state,
                        1,
                        crate::sync_queue::Patch {
                            progress: Some(4),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                }
                "queued_delete_flush_401" => {
                    let pending = crate::sync_queue::Pending {
                        media_id: 1,
                        deleting: true,
                        deletion_id: Some(22),
                        base: state.db.get_entry(1).unwrap(),
                        patch: Default::default(),
                        error: None,
                        retry_error: None,
                        conflict: false,
                        missing_media: false,
                        score_format: None,
                        playback: false,
                        base_score_format: None,
                        rejected_progress: None,
                        rejected_total: None,
                    };
                    state.db.put_pending(7, &pending).unwrap();
                }
                _ => {}
            }
            let mut events = state.events.subscribe();

            let err = if mode == "queued_delete_flush_401" {
                crate::sync_queue::flush_background(&state)
                    .await
                    .unwrap_err()
            } else {
                delete_entry_cmd(1, &state).await.unwrap_err()
            };
            assert_eq!(err, SESSION_EXPIRED, "{mode}");
            assert!(!state.anilist.lock().has_token(), "{mode}");
            assert!(
                std::iter::from_fn(|| events.try_recv().ok())
                    .any(|event| matches!(event.kind, crate::EventKind::AuthExpired)),
                "{mode}: AuthExpired expected"
            );

            let pending = state.db.pending_change(7, 1).unwrap();
            match mode {
                "clean_delete_401" | "clean_lookup_401" => {
                    assert!(pending.is_none(), "{mode}: phantom deletion created");
                }
                "queued_edit_delete_401" => {
                    let pending = pending.expect("queued edit should survive 401 delete");
                    assert!(!pending.deleting && !pending.conflict, "{mode}");
                    assert_eq!(pending.patch.progress, Some(4), "{mode}");
                    assert_eq!(pending.patch.score, Some(80.0), "{mode}");
                }
                "queued_add_lookup_401" => {
                    let pending = pending.expect("queued add should survive 401 lookup");
                    assert!(!pending.deleting && !pending.conflict, "{mode}");
                    assert_eq!(pending.patch.progress, Some(4), "{mode}");
                }
                "queued_delete_flush_401" => {
                    let pending = pending.expect("pending delete should remain queued");
                    assert!(pending.deleting, "{mode}");
                    assert!(!pending.conflict, "{mode}: 401 must not mark conflict");
                    assert_eq!(pending.error.as_deref(), Some(SESSION_EXPIRED), "{mode}");
                    login_with_token("renewed-token".into(), &state, None)
                        .await
                        .unwrap();
                    crate::sync_queue::flush_background(&state).await.unwrap();
                    assert!(state.db.pending_change(7, 1).unwrap().is_none());
                    assert!(state.db.get_entry(1).unwrap().is_none());
                }
                _ => unreachable!(),
            }
        }
    }
}
