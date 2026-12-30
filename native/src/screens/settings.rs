use gpui::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement, Role, Subscription, Toggled,
    Window, div, prelude::*, px, rgb,
};
use kurisu_core::models::{TrackingConfig, UpdateInfo};

use super::{BarrierAction, Workspace, joined};
use crate::{
    components::input::{TextInput, TextInputEvent},
    components::{button, disable_control_node, page_heading},
    platform::NativePlatform,
    theme::{ACCENT, BASE, DIM, EDGE, ERROR, INK, PANEL_2, serif_font},
};
use kurisu_core::Platform;

#[derive(Clone, Copy)]
enum SettingKey {
    CloseToTray,
    AutoUpdate,
}

impl SettingKey {
    fn name(self) -> &'static str {
        match self {
            Self::CloseToTray => "close_to_tray",
            Self::AutoUpdate => "auto_update",
        }
    }
    fn read_group(self) -> &'static str {
        match self {
            Self::CloseToTray => "settings-close-to-tray",
            Self::AutoUpdate => "settings-auto-update",
        }
    }
    fn error_label(self) -> &'static str {
        match self {
            Self::CloseToTray => "the window setting",
            Self::AutoUpdate => "the update setting",
        }
    }
}

struct Toggle {
    value: bool,
    loaded: bool,
    loading: bool,
    saving: bool,
    load_error: String,
    save_error: String,
    submitted: Option<bool>,
    request: u64,
}

#[derive(Clone)]
struct TrackingSubmission {
    config: TrackingConfig,
    revision: u64,
}

impl Toggle {
    fn new(value: bool) -> Self {
        Self {
            value,
            loaded: false,
            loading: false,
            saving: false,
            load_error: String::new(),
            save_error: String::new(),
            submitted: None,
            request: 0,
        }
    }
}

pub(super) struct SettingsState {
    cfg: TrackingConfig,
    cfg_loaded: bool,
    cfg_loading: bool,
    cfg_saving: bool,
    cfg_error: String,
    save_error: String,
    saved: bool,
    revision: u64,
    submitted: Option<TrackingSubmission>,
    #[cfg(test)]
    save_gate: Option<tracking_save_tests::SaveGate>,
    cfg_request: u64,
    seconds: Option<Entity<TextInput>>,
    percent: Option<Entity<TextInput>>,
    socket: Option<Entity<TextInput>>,
    draft_inputs: [String; 3],
    fenced_inputs: Option<[String; 3]>,
    subscriptions: Vec<Subscription>,
    close_to_tray: Toggle,
    auto_update: Toggle,
    pub(super) update: Option<UpdateInfo>,
    update_checking: bool,
    update_error: String,
    update_status: String,
    update_request: u64,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            cfg: TrackingConfig::default(),
            cfg_loaded: false,
            cfg_loading: false,
            cfg_saving: false,
            cfg_error: String::new(),
            save_error: String::new(),
            saved: false,
            revision: 0,
            submitted: None,
            #[cfg(test)]
            save_gate: None,
            cfg_request: 0,
            seconds: None,
            percent: None,
            socket: None,
            draft_inputs: ["120".into(), "80".into(), String::new()],
            fenced_inputs: None,
            subscriptions: Vec::new(),
            close_to_tray: Toggle::new(false),
            auto_update: Toggle::new(true),
            update: None,
            update_checking: false,
            update_error: String::new(),
            update_status: String::new(),
            update_request: 0,
        }
    }
}

impl SettingsState {
    pub(super) fn reset_account(&mut self) {
        let previous = std::mem::take(self);
        if previous.submitted.is_some() {
            // Global submitted saves and their draft revisions outlive authentication.
            self.cfg = previous.cfg;
            self.cfg_loaded = previous.cfg_loaded;
            self.cfg_saving = previous.cfg_saving;
            self.save_error = previous.save_error;
            self.revision = previous.revision;
            self.submitted = previous.submitted;
            self.seconds = previous.seconds;
            self.percent = previous.percent;
            self.socket = previous.socket;
            self.draft_inputs = previous.draft_inputs;
            self.fenced_inputs = previous.fenced_inputs;
            self.subscriptions = previous.subscriptions;
        }
        if previous.close_to_tray.submitted.is_some() {
            self.close_to_tray = previous.close_to_tray;
        }
        if previous.auto_update.submitted.is_some() {
            self.auto_update = previous.auto_update;
        }
    }

    pub(super) fn capture_fenced_inputs(&mut self, cx: &mut gpui::App) {
        if self.fenced_inputs.is_none()
            && let (Some(seconds), Some(percent), Some(socket)) =
                (&self.seconds, &self.percent, &self.socket)
        {
            self.fenced_inputs = Some([
                seconds.read(cx).value().to_owned(),
                percent.read(cx).value().to_owned(),
                socket.read(cx).value().to_owned(),
            ]);
            for field in [seconds, percent, socket] {
                field.update(cx, |input, cx| input.set_disabled(true, cx));
            }
        }
    }

    pub(super) fn clear_fenced_inputs(&mut self, cx: &mut Context<Workspace>) {
        self.fenced_inputs = None;
        if self.cfg_loaded {
            for field in [&self.seconds, &self.percent, &self.socket]
                .into_iter()
                .flatten()
            {
                field.update(cx, |input, cx| input.set_disabled(false, cx));
            }
        }
    }

    fn restored_input(&self, index: usize) -> String {
        self.fenced_inputs
            .as_ref()
            .map(|values| values[index].clone())
            .unwrap_or_else(|| self.draft_inputs[index].clone())
    }

    pub(super) fn discard_failed_saves(&mut self) {
        if !self.cfg_saving && !self.save_error.is_empty() {
            self.submitted = None;
            self.save_error.clear();
        }
        for key in [SettingKey::CloseToTray, SettingKey::AutoUpdate] {
            let toggle = self.toggle_mut(key);
            if !toggle.saving && !toggle.save_error.is_empty() {
                if let Some(target) = toggle.submitted.take() {
                    toggle.value = !target;
                }
                toggle.save_error.clear();
            }
        }
    }

    pub(super) fn tracking_save_error(&self) -> Option<&str> {
        (!self.save_error.is_empty()).then_some(self.save_error.as_str())
    }

    pub(super) fn app_setting_save_error(&self) -> Option<(&'static str, &str)> {
        [SettingKey::CloseToTray, SettingKey::AutoUpdate]
            .into_iter()
            .find_map(|key| {
                let toggle = self.toggle(key);
                (!toggle.save_error.is_empty())
                    .then_some((key.error_label(), toggle.save_error.as_str()))
            })
    }

    fn toggle(&self, key: SettingKey) -> &Toggle {
        match key {
            SettingKey::CloseToTray => &self.close_to_tray,
            SettingKey::AutoUpdate => &self.auto_update,
        }
    }
    fn toggle_mut(&mut self, key: SettingKey) -> &mut Toggle {
        match key {
            SettingKey::CloseToTray => &mut self.close_to_tray,
            SettingKey::AutoUpdate => &mut self.auto_update,
        }
    }
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.saved = false;
    }
}

impl Workspace {
    pub(super) fn enter_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.seconds.is_none() {
            let seconds = cx.new(|cx| {
                let mut input = TextInput::new("120", "120", window, cx);
                input.set_accessible_label("Ask after this many seconds of playback", cx);
                input.set_disabled(true, cx);
                input
            });
            let percent = cx.new(|cx| {
                let mut input = TextInput::new("80", "80", window, cx);
                input.set_accessible_label("Update progress at this percentage watched", cx);
                input.set_disabled(true, cx);
                input
            });
            let socket = cx.new(|cx| {
                let mut input = TextInput::new(
                    "",
                    if cfg!(target_os = "windows") {
                        r"\\.\pipe\mpvsocket"
                    } else {
                        "/tmp/mpvsocket"
                    },
                    window,
                    cx,
                );
                input.set_accessible_label("MPV socket path", cx);
                input.set_disabled(true, cx);
                input
            });
            for (index, input) in [(0, &seconds), (1, &percent), (2, &socket)] {
                let subscription = cx.subscribe(input, move |this, input, event, cx| {
                    if let TextInputEvent::Changed(value) = event {
                        if this.edits_fenced() {
                            let restored = this.settings.restored_input(index);
                            input.update(cx, |input, cx| input.set_value(restored, cx));
                            return;
                        }
                        this.settings.draft_inputs[index] = value.clone();
                        this.settings.changed();
                        cx.notify();
                    }
                });
                self.settings.subscriptions.push(subscription);
            }
            self.settings.seconds = Some(seconds);
            self.settings.percent = Some(percent);
            self.settings.socket = Some(socket);
        }
        if !self.settings.cfg_loaded && !self.settings.cfg_loading {
            self.load_tracking_settings(window, cx);
        }
        for key in [SettingKey::CloseToTray, SettingKey::AutoUpdate] {
            let toggle = self.settings.toggle(key);
            if !toggle.loaded && !toggle.loading {
                self.load_app_toggle(key, window, cx);
            }
        }
    }

    pub(super) fn refresh_settings_covers(&mut self) {}

    fn load_tracking_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.stopping || self.writes_fenced() || self.settings.cfg_loading {
            return;
        }
        self.settings.cfg_loading = true;
        self.settings.cfg_error.clear();
        self.settings.cfg_request = self.settings.cfg_request.wrapping_add(1);
        let request = self.settings.cfg_request;
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        let worker = core.clone();
        let job = core.spawn(async move { worker.try_get_tracking_config().await });
        self.replace_reads("settings-tracking", vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, _, cx| {
                if this.stopping
                    || this.generation != generation
                    || this.profile.as_ref().map(|user| user.id) != account
                    || this.settings.cfg_request != request
                {
                    return;
                }
                this.settings.cfg_loading = false;
                match result {
                    Ok(config) => {
                        let prompt_seconds = config.prompt_seconds.to_string();
                        let auto_percent = config.auto_percent.to_string();
                        let mpv_ipc_socket = config.mpv_ipc_socket.clone();
                        this.settings.cfg = config;
                        this.settings.cfg_loaded = true;
                        this.settings.cfg_error.clear();
                        this.settings.draft_inputs = [
                            prompt_seconds.clone(),
                            auto_percent.clone(),
                            mpv_ipc_socket.clone(),
                        ];
                        if this.settings.fenced_inputs.is_some() {
                            this.settings.fenced_inputs = Some(this.settings.draft_inputs.clone());
                        }
                        let disabled = this.edits_fenced();
                        if let Some(input) = &this.settings.seconds {
                            input.update(cx, |input, cx| {
                                input.set_value(prompt_seconds, cx);
                                input.set_disabled(disabled, cx);
                            });
                        }
                        if let Some(input) = &this.settings.percent {
                            input.update(cx, |input, cx| {
                                input.set_value(auto_percent, cx);
                                input.set_disabled(disabled, cx);
                            });
                        }
                        if let Some(input) = &this.settings.socket {
                            input.update(cx, |input, cx| {
                                input.set_value(mpv_ipc_socket, cx);
                                input.set_disabled(disabled, cx);
                            });
                        }
                    }
                    Err(error) => this.settings.cfg_error = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_app_toggle(&mut self, key: SettingKey, window: &Window, cx: &mut Context<Self>) {
        if self.stopping || self.writes_fenced() {
            return;
        }
        let toggle = self.settings.toggle_mut(key);
        if toggle.loading || toggle.loaded || toggle.saving || toggle.submitted.is_some() {
            return;
        }
        toggle.loading = true;
        toggle.load_error.clear();
        toggle.request = toggle.request.wrapping_add(1);
        let request = toggle.request;
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        let worker = core.clone();
        let job = core.spawn(async move { worker.get_app_setting(key.name().into()).await });
        self.replace_reads(key.read_group(), vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, _, cx| {
                if this.stopping
                    || this.generation != generation
                    || this.profile.as_ref().map(|user| user.id) != account
                    || this.settings.toggle(key).request != request
                {
                    return;
                }
                let toggle = this.settings.toggle_mut(key);
                toggle.loading = false;
                match result {
                    Ok(value) => {
                        toggle.value = match key {
                            SettingKey::CloseToTray => value.as_deref() == Some("1"),
                            SettingKey::AutoUpdate => value.as_deref() != Some("0"),
                        };
                        toggle.loaded = true;
                        toggle.load_error.clear();
                    }
                    Err(error) => toggle.load_error = error,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_app_setting(&mut self, key: SettingKey, window: &Window, cx: &mut Context<Self>) {
        if self.edits_fenced() {
            return;
        }
        let toggle = self.settings.toggle(key);
        if !toggle.loaded || toggle.loading || toggle.saving {
            return;
        }
        let target = !toggle.value;
        self.submit_app_setting(key, target, window, cx);
    }

    fn submit_app_setting(
        &mut self,
        key: SettingKey,
        target: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let toggle = self.settings.toggle_mut(key);
        if toggle.saving {
            return;
        }
        toggle.value = target;
        toggle.saving = true;
        toggle.save_error.clear();
        toggle.submitted = Some(target);
        self.active_writes += 1;
        let core = self.core.clone();
        let worker = core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(
                core.spawn(async move {
                    worker
                        .set_app_setting(key.name().into(), if target { "1" } else { "0" }.into())
                        .await
                })
                .await,
            );
            let _ = this.update_in(cx, |this, window, cx| {
                this.active_writes = this.active_writes.saturating_sub(1);
                let toggle = this.settings.toggle_mut(key);
                toggle.saving = false;
                match result {
                    Ok(()) => {
                        toggle.value = target;
                        toggle.submitted = None;
                        toggle.save_error.clear();
                    }
                    Err(error) => {
                        toggle.value = !target;
                        toggle.save_error = error;
                    }
                }
                this.check_barrier(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn retry_app_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        for key in [SettingKey::CloseToTray, SettingKey::AutoUpdate] {
            let retry = {
                let toggle = self.settings.toggle(key);
                (!toggle.save_error.is_empty())
                    .then_some(toggle.submitted)
                    .flatten()
            };
            if let Some(target) = retry {
                self.submit_app_setting(key, target, window, cx);
            }
        }
    }

    fn dismiss_app_setting_error(&mut self, key: SettingKey, cx: &mut Context<Self>) {
        if self.edits_fenced() {
            return;
        }
        let toggle = self.settings.toggle_mut(key);
        if toggle.saving {
            return;
        }
        if let Some(target) = toggle.submitted.take() {
            toggle.value = !target;
        }
        toggle.save_error.clear();
        cx.notify();
    }

    fn edit_tracking_mode(&mut self, mode: &'static str, cx: &mut Context<Self>) {
        if !self.edits_fenced() && self.settings.cfg_loaded && !self.settings.cfg_saving {
            self.settings.cfg.mode = mode.into();
            self.settings.changed();
            cx.notify();
        }
    }

    fn toggle_tracking_option(&mut self, discord: bool, cx: &mut Context<Self>) {
        if !self.edits_fenced() && self.settings.cfg_loaded && !self.settings.cfg_saving {
            if discord {
                self.settings.cfg.discord_enabled = !self.settings.cfg.discord_enabled;
            } else {
                self.settings.cfg.auto_ask = !self.settings.cfg.auto_ask;
            }
            self.settings.changed();
            cx.notify();
        }
    }

    pub(super) fn retry_tracking_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.settings.tracking_save_error().is_some()
            && let Some(submission) = self.settings.submitted.clone()
        {
            self.submit_tracking_settings(submission, window, cx);
        }
    }

    fn save_tracking_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.edits_fenced() || !self.settings.cfg_loaded || self.settings.cfg_saving {
            return;
        }
        let mut config = self.settings.cfg.clone();
        let seconds = self
            .settings
            .seconds
            .as_ref()
            .map(|input| input.read(cx).value().to_owned())
            .unwrap_or_default();
        let percent = self
            .settings
            .percent
            .as_ref()
            .map(|input| input.read(cx).value().to_owned())
            .unwrap_or_default();
        let socket = self
            .settings
            .socket
            .as_ref()
            .map(|input| input.read(cx).value().to_owned())
            .unwrap_or_default();
        let prompt_seconds = bounded_number(&seconds, 120, 1, 3600);
        let auto_percent = bounded_number(&percent, 80, 1, 100);
        let mpv_ipc_socket = trim_utf8_bytes(&socket, 512);
        self.settings.draft_inputs = [
            prompt_seconds.to_string(),
            auto_percent.to_string(),
            mpv_ipc_socket.clone(),
        ];
        for (input, value) in [
            (self.settings.seconds.as_ref(), prompt_seconds.to_string()),
            (self.settings.percent.as_ref(), auto_percent.to_string()),
            (self.settings.socket.as_ref(), mpv_ipc_socket.clone()),
        ] {
            if let Some(input) = input {
                input.update(cx, |input, cx| input.set_value(value, cx));
            }
        }
        config.mode = match config.mode.as_str() {
            "prompt" | "auto" => config.mode,
            _ => "off".into(),
        };
        config.prompt_seconds = prompt_seconds;
        config.auto_percent = auto_percent;
        config.mpv_ipc_socket = mpv_ipc_socket;
        self.submit_tracking_settings(
            TrackingSubmission {
                config,
                revision: self.settings.revision,
            },
            window,
            cx,
        );
    }

    fn submit_tracking_settings(
        &mut self,
        submission: TrackingSubmission,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.cfg_saving {
            return;
        }
        self.settings.submitted = Some(submission.clone());
        self.settings.cfg_saving = true;
        self.settings.save_error.clear();
        self.settings.saved = false;
        self.active_writes += 1;
        cx.notify();
        let TrackingSubmission { config, revision } = submission;
        #[cfg(test)]
        let mut gate = self.settings.save_gate.take();
        let core = self.core.clone();
        let worker = core.clone();
        cx.spawn_in(window, async move |this, cx| {
            #[cfg(test)]
            tracking_save_tests::pause_save(&mut gate, false).await;
            let result = joined(
                core.spawn(async move {
                    worker
                        .set_tracking_config(
                            config.mode,
                            config.prompt_seconds,
                            config.auto_percent,
                            config.auto_ask,
                            config.mpv_ipc_socket,
                            config.discord_enabled,
                        )
                        .await
                })
                .await,
            );
            #[cfg(test)]
            tracking_save_tests::pause_save(&mut gate, true).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.active_writes = this.active_writes.saturating_sub(1);
                this.settings.cfg_saving = false;
                match result {
                    Ok(saved) => {
                        this.settings.submitted = None;
                        if this.settings.revision == revision {
                            this.settings.cfg = saved;
                            this.settings.saved = true;
                        }
                    }
                    Err(error) => this.settings.save_error = error,
                }
                this.check_barrier(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn check_settings_update(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.stopping
            || self.writes_fenced()
            || self.settings.update_checking
            || self.update_busy
        {
            return;
        }
        self.settings.update_checking = true;
        self.settings.update_error.clear();
        self.settings.update_status.clear();
        self.settings.update = None;
        self.settings.update_request = self.settings.update_request.wrapping_add(1);
        cx.notify();
        let request = self.settings.update_request;
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        let worker = core.clone();
        let job = core.spawn(async move { worker.check_update().await });
        self.replace_reads("settings-update-check", vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, _, cx| {
                if this.stopping
                    || this.generation != generation
                    || this.profile.as_ref().map(|user| user.id) != account
                    || this.settings.update_request != request
                {
                    return;
                }
                this.settings.update_checking = false;
                match result {
                    Ok(mut info) => {
                        if info.restart_pending {
                            this.note_restart_pending();
                        }
                        info.restart_pending |= this.restart_pending;
                        this.settings.update = Some(info);
                    }
                    Err(error) => this.settings.update_error = error,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_settings_update(&mut self, tag: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(info) = self.settings.update.as_ref() else {
            return;
        };
        if self.edits_fenced()
            || self.restart_pending
            || !info.available
            || info.tag != tag
            || !info.can_install
            || info.restart_pending
        {
            return;
        }
        self.dismissed_update.clear();
        self.show_update(info.clone());
        self.start_barrier(BarrierAction::Install, window, cx);
    }

    fn open_update_release(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.edits_fenced() || self.modal_open() {
            return;
        }
        let Some(info) = self.settings.update.as_ref() else {
            return;
        };
        let url = info.html_url.clone();
        let tag = info.tag.clone();
        self.open_settings_update_release_with(
            tag,
            async move {
                tokio::task::spawn_blocking(move || NativePlatform.open_url(&url))
                    .await
                    .map_err(|error| error.to_string())?
            },
            window,
            cx,
        );
    }

    fn open_settings_update_release_with(
        &mut self,
        tag: String,
        open: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let request = self.settings.update_request;
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(core.spawn(open).await);
            let _ = this.update_in(cx, |this, _, cx| {
                if !this.stopping
                    && !this.close_ready
                    && !this.restart_pending
                    && this.generation == generation
                    && this.core.generation() == generation
                    && this.profile.as_ref().map(|user| user.id) == account
                    && this.settings.update_request == request
                    && this
                        .settings
                        .update
                        .as_ref()
                        .is_some_and(|update| update.tag == tag && !update.restart_pending)
                    && let Err(error) = result
                {
                    this.settings.update_error = error;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_settings(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.settings;
        let mut content = div()
            .id("settings")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(28.))
            .child(
                div()
                    .min_h(px(92.))
                    .mb(px(4.))
                    .pb(px(12.))
                    .border_b_1()
                    .border_color(rgb(EDGE))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(ACCENT))
                            .child("PROGRAM"),
                    )
                    .child(page_heading("Settings"))
                    .child(div().text_color(rgb(DIM)).child("El Psy Congroo")),
            );

        let mut account = section("Account");
        if let Some(user) = &self.profile {
            account = account
                .child(
                    div()
                        .flex()
                        .child("Signed in as ")
                        .child(div().font_weight(FontWeight::BOLD).child(user.name.clone()))
                        .child("."),
                )
                .child(
                    button(
                        "settings-logout",
                        "Log out",
                        self.auth_busy || self.edits_fenced(),
                    )
                    .self_start()
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !this.auth_busy && !this.edits_fenced() {
                            this.request_logout(window, cx);
                        }
                    })),
                );
        } else {
            account = account
                .child(div().text_color(rgb(DIM)).child("Not signed in."))
                .child(
                    button(
                        "settings-sign-in",
                        if self.auth_retry_available() {
                            "Open AniList again"
                        } else if self.auth_busy {
                            "Connecting…"
                        } else {
                            "Sign in with AniList"
                        },
                        self.stopping
                            || self.writes_fenced()
                            || self.auth_busy && !self.auth_retry_available(),
                    )
                    .debug_selector(|| "settings-sign-in".into())
                    .self_start()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.login(true, None, window, cx);
                    })),
                );
        }
        if self.auth_abort.is_some() {
            account = account.child(self.render_login_recovery(cx));
        }
        if !self.auth_error.is_empty() {
            account = account.child(
                div()
                    .id("settings-auth-error")
                    .role(Role::Alert)
                    .text_color(rgb(ERROR))
                    .child(self.auth_error.clone()),
            );
        }
        content = content.child(account);

        let fenced = self.edits_fenced();
        let reads_fenced = self.stopping || self.writes_fenced();
        let disabled = !state.cfg_loaded || state.cfg_saving || fenced;
        let mut tracking = section("Playback tracking").child(
            div()
                .mb(px(12.))
                .text_color(rgb(DIM))
                .child("Detect playback in supported players and update your list."),
        );
        if !state.cfg_error.is_empty() {
            let error = format!("Couldn't load settings: {}", state.cfg_error);
            tracking = tracking.child(
                div()
                    .id("tracking-load-error")
                    .debug_selector(|| "tracking-load-error".into())
                    .role(Role::Alert)
                    .aria_label(error.clone())
                    .text_color(rgb(ERROR))
                    .child(error),
            );
            tracking = tracking.child(
                button(
                    "settings-retry-tracking",
                    "Retry",
                    state.cfg_loading || reads_fenced,
                )
                .debug_selector(|| "settings-retry-tracking".into())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.load_tracking_settings(window, cx);
                })),
            );
        }
        for (mode, label) in [
            ("off", "Off — don't track playback"),
            ("prompt", "Prompt — ask me after a while"),
            ("auto", "Auto — update silently at X% watched"),
        ] {
            tracking = tracking.child(
                radio_control(
                    format!("tracking-mode-{mode}"),
                    label,
                    state.cfg.mode == mode,
                    disabled,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.edit_tracking_mode(mode, cx))),
            );
        }
        if state.cfg.mode == "prompt"
            && let Some(input) = &state.seconds
        {
            tracking = tracking.child(
                input_row("Ask after", input.clone(), "seconds of playback").child(format!(
                    "({} min)",
                    bounded_number(input.read(cx).value(), 120, 1, 3600).div_ceil(60)
                )),
            );
        }
        if state.cfg.mode == "auto"
            && let Some(input) = &state.percent
        {
            tracking = tracking.child(input_row("Update progress at", input.clone(), "% watched"));
        }
        tracking =
            tracking
                .child(
                    toggle_button(
                        "tracking-auto-ask",
                        "Jump to the Currently Watching tab and ask to update after ~15s of playback",
                        state.cfg.auto_ask,
                        disabled,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_tracking_option(false, cx))),
                )
                .child(
                    div().ml(px(21.)).text_size(px(12.)).text_color(rgb(DIM)).child(
                        "On by default. When a show on your list is detected, Kurisu switches to the detection tab and prompts you — harder to miss than the banner alone.",
                    ),
                )
                .child(
                    toggle_button(
                        "tracking-discord",
                        "Discord Rich Presence",
                        state.cfg.discord_enabled,
                        disabled,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_tracking_option(true, cx))),
                );
        if let Some(input) = &state.socket {
            tracking = tracking.child(
                div()
                    .mt(px(12.))
                    .child("MPV socket path (optional)")
                    .child(
                        div()
                            .border_1()
                            .border_color(rgb(EDGE))
                            .p(px(5.))
                            .child(input.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(DIM))
                            .child("Leave blank to try common defaults. Set input-ipc-server in mpv.conf for bare MPV."),
                    ),
            );
        }
        tracking = tracking.child(
            div()
                .mt(px(12.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    button(
                        "tracking-save",
                        if state.cfg_saving {
                            "Saving…"
                        } else {
                            "Save tracking"
                        },
                        disabled,
                    )
                    .debug_selector(|| "tracking-save".into())
                    .bg(rgb(ACCENT))
                    .text_color(rgb(BASE))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.save_tracking_settings(window, cx)),
                    ),
                )
                .when(state.saved, |row| {
                    row.child(div().text_color(rgb(ACCENT)).child("saved ✓"))
                }),
        );
        if !state.save_error.is_empty() {
            let error = format!("Save failed: {}", state.save_error);
            tracking = tracking.child(
                div()
                    .id("tracking-save-error")
                    .role(Role::Alert)
                    .aria_label(error.clone())
                    .text_color(rgb(ERROR))
                    .child(error),
            );
        }
        content = content.child(tracking);

        for (title, key, label, description) in [
            (
                "Window",
                SettingKey::CloseToTray,
                "Hide to system tray when closing the window",
                "Off by default. Quit is always available in the tray menu.",
            ),
            (
                "Updates",
                SettingKey::AutoUpdate,
                "Automatically check for updates",
                "On by default. Checks at startup and every hour. You choose when to install.",
            ),
        ] {
            let toggle = state.toggle(key);
            let blocked = !toggle.loaded || toggle.loading || toggle.saving || fenced;
            let mut row = section(title)
                .child(
                    toggle_button(key.name(), label, toggle.value, blocked).on_click(cx.listener(
                        move |this, _, window, cx| this.toggle_app_setting(key, window, cx),
                    )),
                )
                .child(
                    div()
                        .ml(px(21.))
                        .text_size(px(12.))
                        .text_color(rgb(DIM))
                        .child(description),
                );
            let error = if !toggle.save_error.is_empty() {
                Some(toggle.save_error.as_str())
            } else if !toggle.load_error.is_empty() {
                Some(toggle.load_error.as_str())
            } else {
                None
            };
            if let Some(error) = error {
                row = row.child(
                    div()
                        .text_color(rgb(ERROR))
                        .child(format!("{} setting: {}", title, error)),
                );
                if !toggle.loaded {
                    row = row.child(
                        button(
                            format!("retry-{}", key.name()),
                            "Retry",
                            toggle.loading || reads_fenced,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.load_app_toggle(key, window, cx),
                        )),
                    );
                } else if let Some(target) = toggle.submitted {
                    row = row.child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(
                                button(
                                    format!("retry-save-{}", key.name()),
                                    "Retry",
                                    toggle.saving || fenced,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if !this.edits_fenced() {
                                            this.submit_app_setting(key, target, window, cx);
                                        }
                                    },
                                )),
                            )
                            .child(
                                button(
                                    format!("dismiss-save-{}", key.name()),
                                    "Dismiss",
                                    toggle.saving || fenced,
                                )
                                .debug_selector(move || format!("dismiss-save-{}", key.name()))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.dismiss_app_setting_error(key, cx);
                                    },
                                )),
                            ),
                    );
                }
            }
            content = content.child(row);
        }

        let mut updates = div().mt(px(12.)).flex().flex_wrap().gap(px(8.)).child(
            button(
                "settings-check-update",
                if state.update_checking {
                    "Checking…"
                } else {
                    "Check for updates"
                },
                state.update_checking || self.update_busy || reads_fenced,
            )
            .on_click(cx.listener(|this, _, window, cx| this.check_settings_update(window, cx))),
        );
        if let Some(info) = &state.update {
            if info.available && info.can_install && !self.restart_pending {
                let tag = info.tag.clone();
                updates = updates.child(
                    button(
                        format!("settings-install-update-{tag}"),
                        format!("Install {}", info.version),
                        fenced,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.install_settings_update(&tag, window, cx)
                    })),
                );
            }
            let summary = if self.restart_pending {
                "An update is installed. Restart Kurisu to finish.".to_string()
            } else if info.available {
                format!(
                    "Version {} is available. You're on {}.",
                    info.version, info.current
                )
            } else {
                format!("Up to date — you're on {}.", info.current)
            };
            updates = updates.child(div().w_full().text_color(rgb(ACCENT)).child(summary));
            if info.available && !info.can_install && !self.restart_pending {
                updates = updates.child(
                    button(
                        "settings-download-release",
                        "Download it from GitHub",
                        fenced,
                    )
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_update_release(window, cx)),
                    ),
                );
            }
            if !info.body.is_empty() {
                updates = updates.child(
                    div()
                        .id("settings-release-notes")
                        .w_full()
                        .max_h(px(128.))
                        .overflow_y_scroll()
                        .p(px(8.))
                        .bg(rgb(PANEL_2))
                        .border_1()
                        .border_color(rgb(EDGE))
                        .child(info.body.clone()),
                );
            }
        } else if self.restart_pending {
            updates = updates.child(
                div()
                    .w_full()
                    .text_color(rgb(ACCENT))
                    .child("An update is installed. Restart Kurisu to finish."),
            );
        }
        if !state.update_error.is_empty() {
            updates = updates.child(
                div()
                    .text_color(rgb(ERROR))
                    .child(format!("Update failed: {}", state.update_error)),
            );
        }
        if !state.update_status.is_empty() {
            updates = updates.child(
                div()
                    .text_color(rgb(ACCENT))
                    .child(state.update_status.clone()),
            );
        }
        content.child(updates).into_any()
    }
}

fn section(title: &'static str) -> gpui::Div {
    div()
        .mt(px(16.))
        .pt(px(16.))
        .border_t_1()
        .border_color(rgb(EDGE))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .id(title)
                .role(Role::Heading)
                .aria_level(2)
                .aria_label(title)
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .font(serif_font())
                        .text_size(px(20.))
                        .text_color(rgb(INK))
                        .child(title),
                )
                .child(div().flex_1().h(px(1.)).bg(rgb(EDGE))),
        )
}

fn radio_control(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    selected: bool,
    disabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let mut row = div()
        .id(id)
        .role(Role::RadioButton)
        .aria_label(label)
        .aria_toggled(Toggled::from(selected))
        .tab_stop(!disabled)
        .self_start()
        .flex()
        .items_center()
        .gap(px(8.))
        .min_h(px(22.))
        .text_color(rgb(if disabled { DIM } else { INK }))
        .child(
            div()
                .w(px(13.))
                .h(px(13.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(rgb(if selected { ACCENT } else { EDGE }))
                .bg(rgb(if selected { ACCENT } else { PANEL_2 }))
                .when(selected, |circle| {
                    circle.child(div().w(px(5.)).h(px(5.)).rounded_full().bg(rgb(BASE)))
                }),
        )
        .child(label);
    if !disabled {
        row = row
            .focusable()
            .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
            .cursor_pointer();
    } else {
        row = row
            .aria_description("Unavailable")
            .a11y_synthetic_children(|builder| disable_control_node(builder.parent_node()));
    }
    row
}

fn input_row(label: &'static str, input: Entity<TextInput>, suffix: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.))
        .child(label)
        .child(
            div()
                .w(px(90.))
                .border_1()
                .border_color(rgb(EDGE))
                .p(px(4.))
                .child(input),
        )
        .child(suffix)
}

fn toggle_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    value: bool,
    disabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let mut row = div()
        .id(id)
        .role(Role::CheckBox)
        .aria_label(label)
        .aria_toggled(Toggled::from(value))
        .tab_stop(!disabled)
        .self_start()
        .flex()
        .items_center()
        .gap(px(8.))
        .min_h(px(22.))
        .text_color(rgb(if disabled { DIM } else { INK }))
        .child(
            div()
                .w(px(13.))
                .h(px(13.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(3.))
                .border_1()
                .border_color(rgb(if value { ACCENT } else { EDGE }))
                .bg(rgb(if value { ACCENT } else { PANEL_2 }))
                .when(value, |box_| {
                    box_.child(div().text_size(px(11.)).text_color(rgb(BASE)).child("✓"))
                }),
        )
        .child(label);
    if !disabled {
        row = row
            .focusable()
            .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
            .cursor_pointer();
    } else {
        row = row
            .aria_description("Unavailable")
            .a11y_synthetic_children(|builder| disable_control_node(builder.parent_node()));
    }
    row
}

fn bounded_number(raw: &str, fallback: u64, min: u64, max: u64) -> u64 {
    let number = raw
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite());
    number
        .map(|number| number.round().clamp(min as f64, max as f64) as u64)
        .unwrap_or(fallback)
}

fn trim_utf8_bytes(raw: &str, max: usize) -> String {
    let trimmed = raw.trim();
    let mut end = trimmed.len().min(max);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].into()
}

#[cfg(test)]
#[path = "tracking_save_tests.rs"]
mod tracking_save_tests;

#[cfg(test)]
impl Workspace {
    pub(crate) fn close_test_loaded(&self) -> bool {
        self.settings.cfg_loaded && self.preferences_loaded && !self.restoring_session
    }

    pub(crate) fn close_test_state(&self) -> (bool, usize, String) {
        (
            self.close_ready,
            self.active_writes,
            self.settings.save_error.clone(),
        )
    }

    pub(crate) fn close_test_list(&mut self, cx: &mut Context<Self>) -> bool {
        self.profile = Some(kurisu_core::User {
            id: 99,
            offline: true,
            ..Default::default()
        });
        self.offline = true;
        self.route = crate::contracts::Route::MyList;
        cx.notify();
        self.list.desc
    }

    pub(crate) fn close_test_preference(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.flip_sort(window, cx);
    }

    pub(crate) fn close_test_preference_work(&self) -> bool {
        self.preference_has_work()
    }

    pub(crate) fn close_test_prepare_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Entity<TextInput>; 4] {
        self.profile = Some(kurisu_core::User {
            id: 99,
            offline: false,
            ..Default::default()
        });
        self.offline = false;
        self.list.set_query("kept".into(), super::now_seconds());
        self.list_query
            .update(cx, |input, cx| input.set_value("kept", cx));
        self.enter_search(window, cx);
        let search = self.search.input.clone().unwrap();
        self.search.query = "steins".into();
        search.update(cx, |input, cx| input.set_value("steins", cx));
        self.enter_seasons(window, cx);
        self.leave_seasons();
        self.seasons.loaded_once = true;
        let year = self.seasons.year_input.clone().unwrap();
        self.seasons.selected_year = "2024".into();
        year.update(cx, |input, cx| input.set_value("2024", cx));
        self.enter_torrents(window, cx);
        self.cancel_all_reads();
        self.torrents.loading = false;
        self.torrents.entries_loading = false;
        self.torrents.feeds_loading = false;
        let torrent = self.torrents.search_input.clone().unwrap();
        torrent.update(cx, |input, cx| input.set_value("nyaa", cx));
        self.route = crate::contracts::Route::MyList;
        cx.notify();
        [self.list_query.clone(), search, year, torrent]
    }

    pub(crate) fn close_test_set_route_for_input(
        &mut self,
        route: crate::contracts::Route,
        cx: &mut Context<Self>,
    ) {
        self.route = route;
        cx.notify();
    }

    pub(crate) fn close_test_reset_submitted_reads(&mut self) {
        self.cancel_all_reads();
        self.search.searching = false;
        self.search.request += 1;
        self.seasons.loading = false;
        self.seasons.loaded_once = true;
        self.seasons.request += 1;
        self.torrents.searching = false;
        self.torrents.search_request = self.torrents.search_request.wrapping_add(1);
    }

    pub(crate) fn close_test_reads_state(&self) -> (String, bool, bool, bool) {
        (
            self.list.query.clone(),
            self.search.searching,
            self.seasons.loading,
            self.torrents.searching,
        )
    }
}

#[cfg(all(test, feature = "fixture-runtime"))]
impl Workspace {
    pub(crate) fn close_test_freshness(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (bool, bool, bool, usize) {
        assert!(window.is_visible());
        self.route = crate::contracts::Route::MyList;
        self.profile = Some(kurisu_core::User {
            id: 99,
            offline: false,
            ..Default::default()
        });
        self.offline = false;
        self.list.loaded = true;
        self.list.synced_at = None;
        self.last_sync_attempt = None;
        assert!(self.sync_due());
        assert!(
            super::freshness_plan(window.is_visible(), &self.route, self.offline, false).sync_list
        );
        self.visible_freshness(window, cx);
        self.sync_list(window, cx);
        let syncing = self.list.syncing;

        self.profile = Some(kurisu_core::User {
            id: 99,
            offline: true,
            ..Default::default()
        });
        self.offline = true;
        self.last_reconnect_attempt = None;
        assert!(
            super::freshness_plan(window.is_visible(), &self.route, self.offline, false).reconnect
        );
        self.visible_freshness(window, cx);
        self.reconnect_account(true, window, cx);
        let reconnecting = self.reconnect_busy;

        self.route = crate::contracts::Route::Library;
        self.visible_freshness(window, cx);
        self.ensure_library_fresh(window, cx);
        (
            syncing,
            reconnecting,
            self.library_screen.scanning,
            self.active_writes,
        )
    }

    pub(crate) fn close_test_start_sync(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.profile = Some(kurisu_core::User {
            id: 99,
            offline: false,
            ..Default::default()
        });
        self.offline = false;
        self.list.loaded = true;
        self.sync_list(window, cx);
    }

    pub(crate) fn close_test_start_install(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.perform_install("v9.9.9".into(), window, cx);
    }

    pub(crate) fn close_test_try_overwrite_barrier(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.start_barrier(BarrierAction::Install, window, cx);
        matches!(self.barrier, Some(BarrierAction::Close(_)))
    }

    pub(crate) fn close_test_begin_window_reads(
        &mut self,
        calendar_route: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.profile = Some(kurisu_core::User {
            id: 7,
            name: "Fixture".into(),
            offline: true,
            ..Default::default()
        });
        self.offline = true;
        if calendar_route {
            self.list.clear_account();
            self.route = crate::contracts::Route::Calendar;
            self.enter_calendar(window, cx);
        } else {
            self.route = crate::contracts::Route::MyList;
        }
        self.load_list(window, cx);
        self.refresh_pending(window, cx);
    }

    pub(crate) fn close_test_queue_deferred_refreshes(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.queue_list_refresh(None, window, cx);
        self.refresh_pending(window, cx);
    }

    pub(crate) fn close_test_list_and_pending_state(&self) -> (bool, bool, usize, String, usize) {
        (
            self.list.loading,
            self.list.loaded,
            self.list.visible().len(),
            self.list.error.clone(),
            self.pending.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AccessibleAction, TestAppContext};

    #[gpui::test]
    fn focus_transfer_before_ime_keeps_the_saved_prompt_seconds(tc: &mut TestAppContext) {
        use super::super::workspace_tests::{fixture, settle};
        use gpui::Focusable;

        let (core, runtime, _dir) = fixture();
        let (view, cx) = tc.add_window_view(|win, cx| {
            Workspace::new_with_session_restore(core.clone(), win, cx, false)
        });
        cx.simulate_resize(gpui::size(px(980.), px(1120.)));
        view.update_in(cx, |w, win, cx| {
            w.restoring_session = false;
            w.route = crate::contracts::Route::Settings;
            w.enter_settings(win, cx);
        });
        settle(cx, &runtime);
        view.update_in(cx, |w, win, cx| {
            assert!(w.settings.cfg_loaded);
            w.edit_tracking_mode("prompt", cx);
            let seconds = w.settings.seconds.as_ref().unwrap();
            seconds.update(cx, |field, cx| field.set_value("345", cx));
            win.focus(&seconds.read(cx).focus_handle(cx), cx);
        });
        cx.run_until_parked();
        cx.update(|win, cx| win.simulate_next_frame(cx));
        let first = cx.ime_position().unwrap();
        let (socket, revision) = view.read_with(cx, |w, cx| {
            (
                w.settings
                    .socket
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .focus_handle(cx),
                w.settings.revision,
            )
        });
        cx.simulate_ime_after_focus(&socket, "mp", true);
        view.read_with(cx, |w, cx| {
            assert_eq!(w.settings.socket.as_ref().unwrap().read(cx).value(), "mp");
            assert_eq!(w.settings.revision, revision + 1);
        });
        cx.run_until_parked();
        cx.update(|win, cx| win.simulate_next_frame(cx));
        assert!(cx.ime_position().unwrap().top() > first.top());
        cx.simulate_ime("mp", false);
        view.update_in(cx, |w, win, cx| {
            assert_eq!(w.settings.socket.as_ref().unwrap().read(cx).value(), "mp");
            let seconds = w.settings.seconds.as_ref().unwrap();
            win.focus(&seconds.read(cx).focus_handle(cx), cx);
        });
        cx.simulate_ime_after_focus(&socket, "v", false);
        cx.run_until_parked();
        cx.update(|win, cx| win.simulate_next_frame(cx));
        assert!(cx.ime_position().unwrap().top() > first.top());
        view.update_in(cx, |w, win, cx| {
            assert_eq!(w.settings.seconds.as_ref().unwrap().read(cx).value(), "345");
            assert_eq!(w.settings.socket.as_ref().unwrap().read(cx).value(), "mpv");
            assert_eq!(w.settings.revision, revision + 3);
            w.save_tracking_settings(win, cx);
        });
        settle(cx, &runtime);
        let stored = runtime.block_on(core.try_get_tracking_config()).unwrap();
        assert_eq!(stored.prompt_seconds, 345);
        assert_eq!(stored.mpv_ipc_socket, "mpv");
    }

    #[gpui::test]
    fn installation_keeps_the_confirmed_tag_while_waiting_for_writes(cx: &mut TestAppContext) {
        use super::super::workspace_tests::{fixture, update_fixture};
        let (core, _runtime, _dir) = fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update_in(cx, |w, win, cx| {
            w.settings.update = Some(update_fixture());
            w.active_writes = 1;
            w.install_settings_update("v1.5.0", win, cx);
            assert!(w.barrier.is_none());
            w.install_settings_update("v2.0.0", win, cx);
            assert_eq!(w.barrier, Some(BarrierAction::Install));
            w.show_update(UpdateInfo {
                tag: "v3.0.0".into(),
                version: "3.0.0".into(),
                ..update_fixture()
            });
            assert_eq!(w.confirmed_update_tag.as_deref(), Some("v2.0.0"));
            w.cancel_barrier(win, cx);
            assert!(w.confirmed_update_tag.is_none());
            assert_eq!(w.update.as_ref().unwrap().tag, "v3.0.0");
        });
    }

    #[cfg(all(
        feature = "fixture-runtime",
        target_arch = "x86_64",
        any(windows, all(target_os = "linux", target_env = "gnu"))
    ))]
    #[gpui::test]
    fn changed_release_reports_refresh_and_requires_new_confirmation(cx: &mut TestAppContext) {
        use super::super::fixture_server::{child_gate, serve};
        use super::super::workspace_tests::{fixture, settle, update_fixture};
        use std::time::{Duration, Instant};

        const CHILD: &str = "KURISU_CONFIRM_UPDATE_TEST";
        if child_gate(CHILD).is_none() {
            serve(
                std::thread::current().name().unwrap(),
                CHILD,
                "KURISU_FIXTURE_RELEASES",
                |mut http, _| {
                    let assets = ["kurisu-native", "Kurisu-Native_3.0.0_x64-install.exe"]
                        .into_iter()
                        .flat_map(|name| [name.to_owned(), format!("{name}.sha256")])
                        .map(|name| serde_json::json!({
                            "name": name, "browser_download_url": format!("https://example.invalid/{name}")
                        }))
                        .collect::<Vec<_>>();
                    http.reply_json(
                        200,
                        serde_json::json!([{
                            "tag_name":"v3.0.0", "draft":false, "prerelease":false, "assets":assets
                        }]),
                    )
                    .unwrap();
                },
            );
            return;
        }
        let (core, runtime, _dir) = fixture();
        let mut latest = runtime.block_on(core.check_update()).unwrap();
        latest.current = update_fixture().current;
        latest.available =
            latest.can_install && kurisu_core::updater::is_newer(&latest.version, &latest.current);
        assert!(latest.available);
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update_in(cx, |w, win, cx| {
            w.settings.update = Some(update_fixture());
            w.install_settings_update("v2.0.0", win, cx);
            assert!(w.update_busy);
            w.show_update(latest);
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.read_with(cx, |w, _| w.update_busy) {
            assert!(Instant::now() < deadline);
            settle(cx, &runtime);
        }
        view.update(cx, |w, cx| {
            assert!(
                w.update_failed.contains("Refresh updates"),
                "{}",
                w.update_failed
            );
            assert_eq!(
                w.active_modal(),
                Some(super::super::ModalLayer::UpdateFailed)
            );
            w.dismiss_update_failed(cx);
            assert_eq!(w.active_modal(), Some(super::super::ModalLayer::Update));
            assert_eq!(w.update.as_ref().unwrap().tag, "v3.0.0");
            assert_eq!(w.update.as_ref().unwrap().version, "3.0.0");
            assert!(!w.restart_pending && !w.update_busy);
        });
    }

    #[gpui::test]
    fn settings_release_open_ignores_stale_failure_and_sign_in_respects_fence(
        cx: &mut TestAppContext,
    ) {
        use super::super::workspace_tests::{fixture, settle};

        let sample_update = |tag: &str| UpdateInfo {
            available: true,
            tag: tag.into(),
            version: tag.trim_start_matches('v').into(),
            current: "1.0.0".into(),
            html_url: format!("https://github.com/CateDesu/Kurisu/releases/tag/{tag}"),
            can_install: false,
            restart_pending: false,
            body: String::new(),
        };

        let (core, runtime, _dir) = fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.settings.update = Some(sample_update("v2.0.0"));
            w.open_settings_update_release_with(
                "v2.0.0".into(),
                async move { rx.await.unwrap() },
                win,
                cx,
            );
            w.settings.update_request = w.settings.update_request.wrapping_add(1);
            w.settings.update = Some(sample_update("v2.1.0"));
        });
        tx.send(Err("browser failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| assert!(w.settings.update_error.is_empty()));

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.settings.update = Some(sample_update("v2.1.0"));
            w.open_settings_update_release_with(
                "v2.1.0".into(),
                async move { rx.await.unwrap() },
                win,
                cx,
            );
            w.note_restart_pending();
        });
        tx.send(Err("browser failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| assert!(w.settings.update_error.is_empty()));

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.restart_pending = false;
            w.settings.update = Some(sample_update("v2.1.0"));
            w.open_settings_update_release_with(
                "v2.1.0".into(),
                async move { rx.await.unwrap() },
                win,
                cx,
            );
        });
        tx.send(Err("browser failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| {
            assert_eq!(w.settings.update_error, "browser failed")
        });

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.settings.update_error.clear();
            w.open_settings_update_release_with(
                "v2.1.0".into(),
                async move { rx.await.unwrap() },
                win,
                cx,
            );
            w.core.begin_login_intent();
            assert_ne!(w.generation, w.core.generation());
        });
        tx.send(Err("stale browser failure".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| assert!(w.settings.update_error.is_empty()));

        view.update_in(cx, |w, _, cx| {
            w.restoring_session = false;
            w.profile = None;
            w.route = super::super::Route::Settings;
            w.close_ready = true;
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree = cx.take_accessibility_tree_update().unwrap();
        let (_, sign_in) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Sign in with AniList"))
            .expect("settings sign-in button");
        assert!(sign_in.is_disabled());
        assert!(!sign_in.supports_action(AccessibleAction::Click));
    }
}
