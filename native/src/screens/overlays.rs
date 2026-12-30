use gpui::{AnyElement, Context, InteractiveElement, Window, deferred, div, prelude::*, px, rgb};
use kurisu_core::{AbsentCorrection, Platform};

use super::state::{clamp_score, status_label};
use super::{
    BarrierAction, ModalFocus, ModalLayer, PendingAction, PendingChange, TextInput, Workspace,
};
use crate::components::{button, dialog, eyebrow, heading};
use crate::theme::{ACCENT, BASE, DIM, EDGE, ERROR, PANEL, PANEL_2};

fn correction_score_label(format: Option<&str>) -> Option<&'static str> {
    match format {
        Some("POINT_3") => Some("Score 0–3"),
        Some("POINT_5") => Some("Score 0–5"),
        Some("POINT_10") => Some("Score 0–10"),
        Some("POINT_10_DECIMAL") => Some("Score 0–10 in tenths"),
        Some("POINT_100") => Some("Score 0–100"),
        _ => None,
    }
}

fn correction_action(
    bounds: &AbsentCorrection,
    progress: Option<&str>,
    score: Option<&str>,
) -> Result<PendingAction, String> {
    let progress = progress
        .map(|value| {
            let max = bounds
                .episodes
                .unwrap_or(i32::MAX.into())
                .min(i32::MAX.into());
            value
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| (0..=max).contains(n))
                .ok_or_else(|| format!("Enter an episode from 0 to {max}."))
        })
        .transpose()?;
    let score = score
        .map(|value| {
            let format = bounds.score_format.as_deref();
            value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|&n| {
                    n == 0.0
                        || correction_score_label(format).is_some() && n == clamp_score(n, format)
                })
                .ok_or("Enter a score in your current AniList format.")
        })
        .transpose()?;
    Ok(PendingAction::Correct { progress, score })
}

impl Workspace {
    fn open_update_modal_release(
        &mut self,
        url: String,
        tag: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.open_update_release_with(
            tag,
            async move {
                tokio::task::spawn_blocking(move || crate::platform::NativePlatform.open_url(&url))
                    .await
                    .map_err(|error| error.to_string())?
            },
            window,
            cx,
        );
    }

    fn open_update_release_with(
        &mut self,
        tag: String,
        open: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = super::joined(core.spawn(open).await);
            let _ = this.update_in(cx, |this, _, cx| {
                if !this.stopping
                    && !this.close_ready
                    && this.generation == generation
                    && this.core.generation() == generation
                    && this.profile.as_ref().map(|user| user.id) == account
                    && this
                        .update
                        .as_ref()
                        .is_some_and(|update| update.tag == tag && !update.restart_pending)
                    && let Err(error) = result
                {
                    this.update_failed = error;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn escape_active_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_modal() {
            Some(ModalLayer::Barrier | ModalLayer::BarrierError) => self.cancel_barrier(window, cx),
            Some(ModalLayer::UpdateFailed) => self.dismiss_update_failed(cx),
            Some(ModalLayer::Update) if !self.update_busy => {
                if let Some(update) = self.update.take() {
                    self.dismissed_update = update.tag;
                }
                cx.notify();
            }
            Some(ModalLayer::Prompt) => self.dismiss_prompt(self.prompt_revision, cx),
            Some(ModalLayer::Logout) => {
                self.logout_confirming = false;
                cx.notify();
            }
            Some(ModalLayer::Editor) if self.editor_status_open => {
                self.editor_status_open = false;
                window.focus(&self.editor_status_focus, cx);
                cx.notify();
            }
            Some(ModalLayer::Editor) => {
                self.leave_clean_editor(cx);
            }
            Some(
                ModalLayer::LibraryRemove | ModalLayer::LibraryUnlink | ModalLayer::LibraryBind,
            ) => self.dismiss_library_dialog(cx),
            Some(ModalLayer::TorrentRemove) => self.dismiss_torrent_remove(cx),
            _ => {}
        }
        self.resume_overdue_progress(window, cx);
    }

    pub(super) fn render_now_playing(&self) -> AnyElement {
        let Some(now) = self.now_playing.as_ref() else {
            return div().into_any();
        };
        let label = now.matched.as_deref().unwrap_or(&now.title);
        let progress = if now.length_us > 0 {
            ((now.position_us as f32 / now.length_us as f32) * 100.).clamp(0., 100.)
        } else {
            0.
        };
        div()
            .border_b_1()
            .border_color(rgb(EDGE))
            .bg(rgb(PANEL))
            .px(px(16.))
            .py(px(6.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().text_color(rgb(ACCENT)).child("▶"))
            .child(div().flex_1().min_w_0().child(format!(
                    "{}{}",
                    label,
                    now.episode
                        .map_or_else(String::new, |episode| format!(" · Ep {episode}"))
                )))
            .child(
                div().w(px(90.)).h(px(3.)).bg(rgb(EDGE)).child(
                    div()
                        .w(gpui::relative(progress / 100.))
                        .h_full()
                        .bg(rgb(ACCENT)),
                ),
            )
            .child(
                div()
                    .text_color(rgb(DIM))
                    .text_size(px(11.))
                    .child(format!("{progress:.0}% · {}", now.player)),
            )
            .into_any()
    }

    pub(super) fn render_login(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut sheet = div()
            .w(px(460.))
            .max_w_full()
            .border_1()
            .border_color(rgb(EDGE))
            .border_t_2()
            .border_color(rgb(ACCENT))
            .bg(rgb(PANEL))
            .p(px(35.))
            .flex()
            .flex_col()
            .gap(px(13.))
            .child(eyebrow("Your own little anime archive"))
            .child(
                heading("Welcome to Kurisu.")
                    .id("login-heading")
                    .role(gpui::Role::Heading)
                    .aria_level(1)
                    .aria_label("Welcome to Kurisu."),
            )
            .child(
                div()
                    .text_color(rgb(DIM))
                    .child("Connect your AniList account to start tracking."),
            );
        if !self.auth_error.is_empty() {
            sheet = sheet.child(
                div()
                    .id("login-auth-error")
                    .role(gpui::Role::Alert)
                    .aria_label(self.auth_error.clone())
                    .text_color(rgb(ERROR))
                    .child(self.auth_error.clone()),
            );
        }
        sheet = sheet
            .child(
                button(
                    "login-oauth",
                    if self.auth_retry_available() {
                        "Open AniList again"
                    } else if self.auth_busy {
                        "Connecting…"
                    } else {
                        "Connect via AniList"
                    },
                    self.stopping
                        || self.writes_fenced()
                        || self.auth_busy && !self.auth_retry_available(),
                )
                .debug_selector(|| "login-oauth".into())
                .bg(rgb(ACCENT))
                .text_color(rgb(BASE))
                .on_click(cx.listener(|this, _, window, cx| this.login(true, None, window, cx))),
            )
            .when(self.auth_abort.is_some(), |sheet| {
                sheet.child(self.render_login_recovery(cx))
            })
            .child(
                button("login-token-toggle", "Paste a token instead", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.token_open = !this.token_open;
                        cx.notify();
                    },
                )),
            );
        if self.token_open {
            let token_row = div()
                .flex()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .border_1()
                        .border_color(rgb(EDGE))
                        .bg(rgb(PANEL_2))
                        .p(px(5.))
                        .child(self.token.clone()),
                )
                .child(
                    button(
                        "login-token-use",
                        "Use",
                        self.stopping
                            || self.writes_fenced()
                            || self.auth_busy && !self.auth_retry_available(),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.login_with_token(window, cx))),
                );
            sheet =
                sheet
                    .child(token_row)
                    .child(div().text_color(rgb(DIM)).text_size(px(11.)).child(
                        "Use an AniList access token. This replaces a pending browser sign-in.",
                    ));
        }
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.))
            .child(sheet)
            .into_any()
    }

    pub(super) fn render_login_recovery(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .when(self.auth_oauth, |content| {
                content.child(div().text_color(rgb(DIM)).child(
                    "If you signed in through an email link, open AniList again to finish connecting.",
                ))
            })
            .child(
                button("cancel-login", "Cancel sign-in", false)
                    .debug_selector(|| "cancel-login".into())
                    .self_start()
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_login(window, cx))),
            )
    }

    fn correction_controls(
        &self,
        item: &PendingChange,
        bounds: &AbsentCorrection,
        action_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let bounds = bounds.clone();
        let disabled = self.pending_actions_disabled();
        let mut fields = Vec::new();
        let mut field = |name: &str, label: String| {
            let input =
                window.use_keyed_state(format!("pending-{name}-{action_id}"), cx, |win, cx| {
                    let mut input = TextInput::new("", name, win, cx);
                    input.set_accessible_label(format!("{label} for {}", item.title), cx);
                    input
                });
            input.update(cx, |input, cx| input.set_disabled(disabled, cx));
            fields.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(label)
                    .child(div().w(px(92.)).child(input.clone())),
            );
            input
        };
        let progress = item.needs_progress_correction.then(|| {
            field(
                "Episode",
                bounds
                    .episodes
                    .map_or_else(|| "Episode".into(), |n| format!("Episode 0–{n}")),
            )
        });
        let score = item.needs_score_correction.then(|| {
            let label = correction_score_label(bounds.score_format.as_deref())
                .unwrap_or("Enter 0 to clear score");
            field("Score", label.into())
        });
        let displayed = item.clone();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .children(fields)
            .child(
                button(
                    format!("pending-correct-{action_id}"),
                    "Save correction",
                    disabled,
                )
                .aria_label(format!("Save correction for {}", item.title))
                .aria_description(
                    "Updates the saved change on this device. Review it before sending to AniList.",
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.pending_actions_disabled() {
                        return;
                    }
                    match correction_action(
                        &bounds,
                        progress.as_ref().map(|field| field.read(cx).value()),
                        score.as_ref().map(|field| field.read(cx).value()),
                    ) {
                        Ok(action) => this.resolve_pending(action, displayed.clone(), window, cx),
                        Err(error) => {
                            this.pending_error = error;
                            this.pending_error_media = Some(displayed.media_id);
                            cx.notify();
                        }
                    }
                })),
            )
    }

    pub(super) fn render_pending_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.profile.is_none() || self.pending.is_empty() && self.pending_error.is_empty() {
            return div().into_any();
        }
        let count = self.pending.len();
        let actions_disabled = self.pending_actions_disabled();
        let mut bar = div()
            .border_b_1()
            .border_color(rgb(EDGE))
            .bg(rgb(PANEL))
            .px(px(16.))
            .py(px(7.))
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .child(
                        button(
                            "pending-toggle",
                            if count > 0 {
                                format!(
                                    "{count} saved {} waiting to sync",
                                    if count == 1 { "change" } else { "changes" }
                                )
                            } else {
                                "Sync status unavailable".into()
                            },
                            self.modal_open() || self.edits_fenced(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.modal_open() || this.edits_fenced() || this.profile.is_none() {
                                return;
                            }
                            this.pending_expanded = !this.pending_expanded;
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "pending-retry",
                            if self.pending_busy {
                                "Syncing…"
                            } else {
                                "Retry sync"
                            },
                            actions_disabled,
                        )
                        .debug_selector(|| "pending-retry".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.retry_pending(window, cx)),
                        ),
                    ),
            );
        if !self.pending_error.is_empty() {
            bar = bar.child(
                div()
                    .id("pending-error")
                    .role(gpui::Role::Alert)
                    .aria_label(self.pending_error.clone())
                    .text_color(rgb(ERROR))
                    .child(self.pending_error.clone()),
            );
        }
        if self.pending_expanded {
            bar = bar.child(div().text_color(rgb(DIM)).text_size(px(12.)).child("Saved on this device for your account. Kurisu retries automatically when AniList is available."));
            let mut items = div()
                .id("pending-items")
                .max_h(px(180.))
                .overflow_y_scroll()
                .flex()
                .flex_col();
            for item in &self.pending {
                let id = item.media_id;
                let summary = format!(
                    "{}{}{}",
                    if item.deleting {
                        "Pending removal · "
                    } else {
                        ""
                    },
                    item.title,
                    item.progress
                        .map_or_else(String::new, |value| format!(" · Episode {value}"))
                );
                let details = format!(
                    "{}{}{}",
                    item.status.as_deref().map(status_label).unwrap_or(""),
                    item.score
                        .map_or_else(String::new, |score| format!(" · Score {score}")),
                    item.repeat
                        .map_or_else(String::new, |repeat| format!(" · Rewatches {repeat}"))
                );
                let description = match &item.error {
                    Some(error) if details.is_empty() => error.clone(),
                    Some(error) => format!("{details}. {error}"),
                    None => details.clone(),
                };
                let action_description = format!("Saved change for {summary}. {description}");
                let mut row = div()
                    .id(format!("pending-item-{id}"))
                    .flex_shrink_0()
                    .role(gpui::Role::Group)
                    .aria_label(format!("Saved change for {summary}"))
                    .aria_description(description.clone())
                    .border_t_1()
                    .border_color(rgb(EDGE))
                    .py(px(6.))
                    .child(summary.clone())
                    .child(div().text_color(rgb(DIM)).text_size(px(11.)).child(details));
                if let Some(error) = &item.error {
                    row = row.child(
                        div()
                            .text_color(rgb(ERROR))
                            .text_size(px(11.))
                            .child(error.clone()),
                    );
                }
                if item.conflict {
                    let action_id = format!(
                        "{}-{}-{id}-{:?}-{}-{:?}-{:?}-{:?}",
                        self.generation,
                        item.account_id,
                        item.target_entry_id,
                        item.revision,
                        (item.progress, &item.status, item.score, item.repeat),
                        (item.missing_media, item.deleting, item.damaged),
                        (
                            &item.absent_correction,
                            item.needs_progress_correction,
                            item.needs_score_correction
                        ),
                    );
                    let displayed = item.clone();
                    let remote_action = if item.missing_media {
                        "Discard saved change"
                    } else {
                        "Keep AniList version"
                    };
                    let mut actions = div().flex().gap(px(6.)).child(
                        button(
                            format!("pending-remote-{action_id}"),
                            remote_action,
                            actions_disabled,
                        )
                        .debug_selector(|| format!("pending-remote-{id}"))
                        .aria_label(format!("{remote_action} for {}", item.title))
                        .aria_description(action_description.clone())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.resolve_pending(
                                    PendingAction::KeepRemote,
                                    displayed.clone(),
                                    window,
                                    cx,
                                )
                            },
                        )),
                    );
                    if let Some(bounds) = &item.absent_correction {
                        row = row
                            .child(self.correction_controls(item, bounds, &action_id, window, cx));
                    } else if !item.missing_media && !item.damaged {
                        let displayed = item.clone();
                        actions = actions.child(
                            button(
                                format!("pending-local-{action_id}"),
                                "Send saved change",
                                actions_disabled,
                            )
                            .debug_selector(|| format!("pending-local-{id}"))
                            .aria_label(format!("Send saved change for {}", item.title))
                            .aria_description(action_description)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.resolve_pending(
                                        PendingAction::Send,
                                        displayed.clone(),
                                        window,
                                        cx,
                                    )
                                },
                            )),
                        );
                    }
                    row = row.child(actions);
                }
                items = items.child(row);
            }
            bar = bar.child(items);
        }
        bar.into_any()
    }

    pub(super) fn render_overlays(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.active_modal();
        let focus = self.modal_focus();
        let preference_error = (active.is_none() && !self.preference_alert_dismissed)
            .then(|| self.preference_error_message())
            .flatten();
        let mut notices = Vec::new();
        if let Some(error) = &self.tray_error {
            let tray_alert = div()
                .id("tray-error")
                .role(gpui::Role::Alert)
                .aria_label(error.clone())
                .absolute()
                .top(px(10.))
                .right(px(20.))
                .max_w(px(420.))
                .p(px(10.))
                .border_1()
                .border_color(rgb(ERROR))
                .bg(rgb(PANEL_2))
                .text_color(rgb(ERROR))
                .child(error.clone());
            notices.push(if active.is_none() {
                deferred(tray_alert).into_any()
            } else {
                tray_alert.into_any()
            });
        }
        if matches!(active, None | Some(ModalLayer::Editor))
            && preference_error.is_none()
            && !self.global_error.is_empty()
        {
            notices.push(
                error_alert(self.global_error.clone())
                    .child(
                        button("dismiss-global-error", "Dismiss", false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.global_error.clear();
                                cx.notify();
                            },
                        )),
                    )
                    .into_any(),
            );
        }
        let mut present = |content, layer, shade| {
            let foreground = active == Some(layer);
            let notices = if foreground {
                std::mem::take(&mut notices)
            } else {
                Vec::new()
            };
            backdrop(content, foreground, &focus, shade, notices)
        };
        let mut layers = div().id("workspace-overlays").absolute().inset_0();
        if let Some(layer) = self.library_modal_layer() {
            layers = layers.child(present(self.render_library_overlay(cx), layer, true));
        }
        if self.torrent_remove_open() {
            layers = layers.child(present(
                self.render_torrent_remove(cx),
                ModalLayer::TorrentRemove,
                true,
            ));
        }
        if self.editor.is_some() {
            layers = layers.child(present(
                self.render_editor(window, cx),
                ModalLayer::Editor,
                true,
            ));
        }
        if self.logout_confirming {
            layers =
                layers.child(present(
                    dialog("logout-confirm-dialog", "Sign out")
                        .w(px(400.))
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(heading("Sign out?"))
                        .child(
                            div()
                                .text_color(rgb(DIM))
                                .child("Your saved changes stay with this AniList account."),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(button("logout-cancel", "Cancel", false).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        if this.active_modal() == Some(ModalLayer::Logout) {
                                            this.logout_confirming = false;
                                            cx.notify();
                                        }
                                    }),
                                ))
                                .child(
                                    button(
                                        "logout-confirm",
                                        "Sign out",
                                        self.edits_fenced()
                                            || self.profile.is_none()
                                            || active != Some(ModalLayer::Logout),
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            if this.edits_fenced()
                                                || this.profile.is_none()
                                                || this.active_modal() != Some(ModalLayer::Logout)
                                            {
                                                return;
                                            }
                                            this.logout_confirming = false;
                                            this.start_barrier(BarrierAction::Logout, window, cx);
                                        },
                                    )),
                                ),
                        )
                        .into_any(),
                    ModalLayer::Logout,
                    true,
                ));
        }
        if let Some(prompt) = self.prompt.as_ref() {
            let revision = self.prompt_revision;
            let title = prompt.title.clone();
            let episode = prompt.episode;
            let progress = self.prompt_current_progress(prompt);
            let progress_text = progress.map_or_else(
                || "This title is no longer on your list".to_string(),
                |value| format!("Current progress: {value}"),
            );
            let rewatch =
                episode <= prompt.progress || progress.is_some_and(|value| episode <= value);
            let context = format!(
                "Detected playback: {title}. Episode {episode}. {progress_text}.{}",
                if rewatch { " Rewatch." } else { "" }
            );
            let mut contents = dialog(("tracking-prompt", revision), "Update your list?")
                .aria_description(context)
                .w(px(460.))
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(heading("Update your list?"))
                .child(div().text_color(rgb(DIM)).child("Detected playback:"))
                .child(div().child(title.clone()))
                .child(
                    div()
                        .text_color(rgb(DIM))
                        .child(format!("Episode {episode}")),
                )
                .child(div().text_color(rgb(DIM)).child(progress_text));
            if rewatch {
                contents = contents.child(
                    div()
                        .text_color(rgb(DIM))
                        .child(format!("Rewatch of Ep {episode}")),
                );
            }
            if !self.prompt_error.is_empty() {
                contents = contents.child(
                    div()
                        .id("prompt-error")
                        .role(gpui::Role::Alert)
                        .aria_label(format!("Update failed: {}", self.prompt_error))
                        .text_color(rgb(ERROR))
                        .child(format!("Update failed: {}", self.prompt_error)),
                );
            }
            let disabled = !self.prompt_action_allowed(revision);
            let mut actions = div().flex().gap(px(8.)).child(
                button("prompt-skip", "Skip", disabled)
                    .aria_description(format!("Skip the playback update for {title}."))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dismiss_prompt(revision, cx);
                    })),
            );
            if let Some(target) = self.prompt_target(prompt) {
                let settling_progress = self.prompt_progress_pending(prompt.media_id);
                actions = actions.child(
                    button(
                        ("prompt-confirm", target as u64),
                        if self.prompt_busy {
                            "Updating…".into()
                        } else if settling_progress {
                            "Saving list change…".into()
                        } else {
                            format!("Set progress to Ep {target}")
                        },
                        disabled || settling_progress,
                    )
                    .aria_description(format!("Set {title} progress to episode {target}."))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_prompt(revision, target, window, cx);
                    })),
                );
            }
            layers = layers.child(present(
                contents.child(actions).into_any(),
                ModalLayer::Prompt,
                true,
            ));
        }
        if let Some(update) = self.update.as_ref() {
            let version = update.version.clone();
            let current = update.current.clone();
            let tag = update.tag.clone();
            let later_tag = tag.clone();
            let url = update.html_url.clone();
            let can_install = update.can_install;
            let restart_pending = self.restart_pending || update.restart_pending;
            let mut notice = dialog("update-available", "Update available")
                .w(px(460.))
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(heading("Update available"));
            if restart_pending {
                notice = notice.child(
                    div()
                        .text_color(rgb(DIM))
                        .child("An update is installed. Restart Kurisu to finish."),
                );
            } else {
                notice = notice.child(
                    div()
                        .text_color(rgb(DIM))
                        .child(format!("Kurisu {version} is out. You're on {current}.")),
                );
                if !update.body.is_empty() {
                    notice = notice.child(
                        div()
                            .id("update-body")
                            .max_h(px(130.))
                            .overflow_y_scroll()
                            .bg(rgb(PANEL_2))
                            .p(px(8.))
                            .child(update.body.clone()),
                    );
                }
            }
            notice = notice.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        button(
                            format!("update-later-{tag}"),
                            if restart_pending { "Got it" } else { "Later" },
                            self.update_busy || active != Some(ModalLayer::Update),
                        )
                        .debug_selector(|| "update-later".into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.update_busy
                                || this.active_modal() != Some(ModalLayer::Update)
                                || this
                                    .update
                                    .as_ref()
                                    .is_none_or(|update| update.tag != later_tag)
                            {
                                return;
                            }
                            if let Some(update) = this.update.take() {
                                this.dismissed_update = update.tag;
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            format!("update-install-{tag}"),
                            if restart_pending {
                                "Installed"
                            } else if can_install {
                                "Download & install"
                            } else {
                                "View release"
                            },
                            self.edits_fenced()
                                || restart_pending
                                || active != Some(ModalLayer::Update),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if this.edits_fenced()
                                    || this.active_modal() != Some(ModalLayer::Update)
                                    || this.restart_pending
                                    || this.update.as_ref().is_none_or(|update| {
                                        update.restart_pending || update.tag != tag
                                    })
                                {
                                    return;
                                }
                                if can_install {
                                    this.start_barrier(BarrierAction::Install, window, cx);
                                } else {
                                    this.open_update_modal_release(
                                        url.clone(),
                                        tag.clone(),
                                        window,
                                        cx,
                                    );
                                }
                            },
                        )),
                    ),
            );
            layers = layers.child(present(notice.into_any(), ModalLayer::Update, true));
        }
        if !self.update_failed.is_empty() {
            layers = layers.child(present(
                dialog("update-failed", "Update failed")
                    .w(px(440.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(heading("Update failed"))
                    .child(
                        div()
                            .text_color(rgb(ERROR))
                            .child(self.update_failed.clone()),
                    )
                    .child(
                        button("dismiss-update-error", "Got it", false)
                            .debug_selector(|| "dismiss-update-error".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.active_modal() == Some(ModalLayer::UpdateFailed) {
                                    this.dismiss_update_failed(cx);
                                }
                            })),
                    )
                    .into_any(),
                ModalLayer::UpdateFailed,
                true,
            ));
        }
        if self.close_ready {
            layers = layers.child(present(
                dialog("closing-window", "Closing Kurisu")
                    .w(px(400.))
                    .child("Closing Kurisu…")
                    .into_any(),
                ModalLayer::Barrier,
                true,
            ));
        } else if self.barrier.is_some() && self.barrier_error.is_empty() {
            layers = layers.child(present(
                dialog("saving-before-close", "Saving changes")
                    .w(px(400.))
                    .child("Saving changes before continuing…")
                    .child(button("cancel-barrier", "Cancel", false).on_click(
                        cx.listener(|this, _, window, cx| this.cancel_barrier(window, cx)),
                    ))
                    .into_any(),
                ModalLayer::Barrier,
                true,
            ));
        }
        let show_barrier_error = active == Some(ModalLayer::BarrierError);
        if let Some(error) = show_barrier_error
            .then(|| self.barrier_error.clone())
            .or(preference_error)
        {
            let mut alert = error_alert(error);
            if show_barrier_error {
                if self.barrier_blocked_by_inactive_drafts {
                    alert = alert.child(
                        button(
                            ("discard-other-account-drafts", self.barrier_revision),
                            "Discard other account drafts and continue",
                            false,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.discard_inactive_drafts(window, cx);
                        })),
                    );
                } else {
                    let discard_label = if matches!(
                        self.barrier,
                        Some(BarrierAction::Close(_) | BarrierAction::LogoutThenClose(_))
                    ) {
                        "Close without saving"
                    } else {
                        "Continue without saving"
                    };
                    alert = alert.child(
                        button(
                            ("discard-barrier", self.barrier_revision),
                            discard_label,
                            false,
                        )
                        .debug_selector(|| "discard-barrier".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.discard_barrier(window, cx)),
                        ),
                    );
                }
                if self.barrier_can_retry {
                    alert = alert.child(
                        button(
                            ("retry-barrier", self.barrier_revision),
                            "Retry saves",
                            false,
                        )
                        .debug_selector(|| "retry-barrier".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.retry_barrier(window, cx)),
                        ),
                    );
                }
                alert = alert.child(
                    button(
                        ("cancel-failed-barrier", self.barrier_revision),
                        "Cancel",
                        false,
                    )
                    .debug_selector(|| "cancel-failed-barrier".into())
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_barrier(window, cx))),
                );
            } else {
                alert = alert
                    .child(
                        button(
                            "retry-preferences",
                            "Retry save",
                            self.edits_fenced() || self.modal_open(),
                        )
                        .debug_selector(|| "retry-preferences".into())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.retry_preferences(window, cx)),
                        ),
                    )
                    .child(
                        button("dismiss-preference-error", "Dismiss", false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.preference_alert_dismissed = true;
                                cx.notify();
                            },
                        )),
                    );
            }
            if show_barrier_error {
                layers = layers.child(present(alert.into_any(), ModalLayer::BarrierError, false));
            } else {
                layers = layers.child(alert);
            }
        }
        layers.children(notices).into_any()
    }
}

fn error_alert(error: String) -> gpui::Stateful<gpui::Div> {
    div()
        .id("workspace-error")
        .role(gpui::Role::Alert)
        .aria_label(error.clone())
        .occlude()
        .absolute()
        .bottom(px(12.))
        .left(px(12.))
        .right(px(12.))
        .border_1()
        .border_color(rgb(ERROR))
        .bg(rgb(PANEL))
        .p(px(10.))
        .text_color(rgb(ERROR))
        .child(error)
}

fn backdrop(
    content: AnyElement,
    active: bool,
    focus: &ModalFocus,
    shade: bool,
    notices: Vec<AnyElement>,
) -> AnyElement {
    let mut layer = div()
        .absolute()
        .inset_0()
        .occlude()
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.));
    if shade {
        layer = layer.bg(gpui::rgba(0x000000b8));
    }
    modal_container(layer, content, active, focus, notices)
}

fn modal_container(
    layer: gpui::Div,
    content: AnyElement,
    active: bool,
    focus: &ModalFocus,
    notices: Vec<AnyElement>,
) -> AnyElement {
    if active {
        return layer
            .id("active-modal-backdrop")
            .role(gpui::Role::Group)
            .a11y_synthetic_children(|builder| builder.parent_node().set_modal())
            .track_focus(&focus.root)
            .tab_group()
            .child(div().id("modal-tab-start").track_focus(&focus.start))
            .child(content)
            .children(notices)
            .child(div().id("modal-tab-end").track_focus(&focus.end))
            .into_any();
    }
    layer.child(content).into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn releasing_later_on_a_new_release_keeps_it_open(cx: &mut gpui::TestAppContext) {
        use super::super::workspace_tests::{fixture, update_fixture};
        let (core, _runtime, _dir) = fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update(cx, |w, cx| {
            w.show_update(update_fixture());
            cx.notify();
        });
        cx.run_until_parked();
        let bounds = cx.debug_bounds("update-later").unwrap();
        cx.simulate_mouse_down(
            bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        view.update(cx, |w, cx| {
            let mut next = update_fixture();
            next.tag = "v3.0.0".into();
            next.version = "3.0.0".into();
            w.show_update(next);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("update-later"), Some(bounds));
        cx.simulate_mouse_up(
            bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        view.read_with(cx, |w, _| {
            assert_eq!(w.update.as_ref().unwrap().tag, "v3.0.0")
        });
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        view.read_with(cx, |w, _| {
            assert!(w.update.is_none());
            assert_eq!(w.dismissed_update, "v3.0.0");
        });
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn absent_correction_requires_fresh_send_before_recreating_entry(
        tc: &mut gpui::TestAppContext,
    ) {
        use super::super::fixture_server::{child_gate, serve};
        use super::super::workspace_tests::{
            accessible_button, click_button, database_fixture, settle,
        };
        use gpui::accesskit::{ActionData, ActionRequest, TreeId};
        use kurisu_core::models::{Media, User};
        use serde_json::json;
        use std::time::{Duration, Instant};

        const CHILD: &str = "KURISU_ABSENT_CORRECTION";
        let Some(gate) = child_gate(CHILD) else {
            let mut requests = Vec::new();
            serve(
                std::thread::current().name().unwrap(),
                CHILD,
                "KURISU_FIXTURE_GRAPHQL",
                |mut http, child| {
                    let request = http.json();
                    let query = request["query"].as_str().unwrap();
                    let data = if query.contains("Viewer") {
                        json!({"Page":{"notifications":[]},"Viewer":{"id":7,"name":"Saved","unreadNotificationCount":0,"mediaListOptions":{"scoreFormat":"POINT_5"}}})
                    } else {
                        assert!(child.gate.exists(), "AniList request before Send: {query}");
                        if query.contains("SaveMediaListEntry") {
                            requests.push("save");
                            let vars = &request["variables"];
                            assert_eq!(vars["progress"], 12);
                            assert_eq!(vars["status"], "COMPLETED");
                            assert_eq!(vars["score"], 4.0);
                            assert_eq!(vars["repeat"], 2);
                            json!({"SaveMediaListEntry":{"id":55,"mediaId":9,"status":"COMPLETED","progress":12,"score":4.0,"repeat":2,"updatedAt":1}})
                        } else {
                            assert!(query.contains("mediaListEntry"));
                            requests.push("lookup");
                            json!({"Media":{"id":9,"episodes":12,"mediaListEntry":null}})
                        }
                    };
                    http.reply_json(200, json!({"data":data})).unwrap();
                },
            );
            assert_eq!(requests, ["lookup", "save"]);
            return;
        };
        let (dir, runtime, db) = database_fixture();
        db.replace_account(
            "fixture",
            &User {
                id: 7,
                score_format: Some("POINT_5".into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.upsert_media(&Media {
            id: 9,
            title_english: Some("Series".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.0.lock().execute(
            "INSERT INTO pending_change (account_id,media_id,payload) VALUES (7,9,?1)",
            [json!({
                "media_id":9,"base":null,"score_format":"POINT_100",
                "patch":{"score":90.0,"progress":15,"repeat":2,"review_target":{"entry_id":null}},
                "error":"AniList replaced this entry while a change was waiting. Choose which version to keep.",
                "conflict":true,"revision":"removed"
            }).to_string()],
        ).unwrap();
        let core = dir.open_core(&runtime);
        let user = runtime.block_on(core.current_user()).unwrap().unwrap();
        let (view, cx) = tc.add_window_view(|win, cx| {
            Workspace::new_with_session_restore(core.clone(), win, cx, false)
        });
        let pending = runtime.block_on(core.get_pending_changes()).unwrap();
        assert!(pending[0].absent_correction.is_some(), "{pending:?}");
        view.update(cx, |w, cx| {
            w.profile = Some(user);
            w.pending_expanded = true;
            let mut progress_only = pending[0].clone();
            progress_only.media_id = 10;
            progress_only.title = "Progress only".into();
            progress_only.needs_score_correction = false;
            let mut score_only = pending[0].clone();
            score_only.media_id = 11;
            score_only.title = "Score only".into();
            score_only.needs_progress_correction = false;
            w.pending = pending;
            w.pending.extend([progress_only, score_only]);
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree = cx.take_accessibility_tree_update().unwrap();
        let node = |label: &str| {
            tree.nodes
                .iter()
                .find_map(|(id, node)| (node.label() == Some(label)).then_some(*id))
        };
        assert!(node("Episode 0–12 for Progress only").is_some());
        assert!(node("Score 0–5 for Progress only").is_none());
        assert!(node("Episode 0–12 for Score only").is_none());
        assert!(node("Score 0–5 for Score only").is_some());
        assert!(node("Send saved change for Series").is_none());
        let save = node("Save correction for Series").unwrap();
        let set = |name, value: &str| {
            cx.simulate_accessibility_action(ActionRequest {
                action: gpui::AccessibleAction::SetValue,
                target_tree: TreeId::ROOT,
                target_node: node(name).unwrap(),
                data: Some(ActionData::Value(value.into())),
            })
        };
        set("Episode 0–12 for Series", "15");
        set("Score 0–5 for Series", "4.5");
        for (label, value, error) in [
            ("Episode 0–12 for Series", "12", "episode"),
            ("Score 0–5 for Series", "4", "score"),
        ] {
            click_button(cx, save);
            view.read_with(cx, |w, _| {
                assert!(
                    !w.pending_busy && w.pending_error.contains(error),
                    "{}",
                    w.pending_error
                );
            });
            set(label, value);
        }
        click_button(cx, save);
        let wait = |cx: &mut gpui::VisualTestContext| {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                settle(cx, &runtime);
                if view.read_with(cx, |w, _| {
                    assert!(w.pending_error.is_empty(), "{}", w.pending_error);
                    !w.pending_busy
                        && w.pending
                            .first()
                            .is_none_or(|item| item.revision != "removed")
                }) {
                    break;
                }
                assert!(Instant::now() < deadline);
            }
        };
        wait(cx);
        view.read_with(cx, |w, _| {
            let review = &w.pending[0];
            assert!(review.conflict && review.absent_correction.is_none());
            assert_eq!(
                (review.progress, review.score, review.repeat),
                (Some(12), Some(4.0), Some(2))
            );
            assert_eq!(review.status.as_deref(), Some("COMPLETED"));
            assert!(w.list.entry(9).is_none());
        });
        assert!(db.get_entry(9).unwrap().is_none());
        let send = accessible_button(cx, "Send saved change for Series");
        click_button(cx, save);
        view.read_with(cx, |w, _| assert_eq!(w.active_writes, 0));
        std::fs::write(gate, "send").unwrap();
        click_button(cx, send);
        wait(cx);
        assert_eq!(db.get_entry(9).unwrap().unwrap().id, Some(55));
        assert!(
            runtime
                .block_on(core.get_pending_changes())
                .unwrap()
                .is_empty()
        );
    }

    #[gpui::test]
    fn pending_removal_and_damaged_changes_publish_distinct_actions(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = super::super::workspace_tests::fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update(cx, |w, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                ..Default::default()
            });
            w.pending_expanded = true;
            w.pending = vec![kurisu_core::PendingChange {
                account_id: 7,
                media_id: 9,
                revision: "original".into(),
                title: "Series".into(),
                progress: None,
                status: None,
                score: None,
                needs_score_correction: false,
                needs_progress_correction: false,
                target_entry_id: None,
                absent_correction: None,
                repeat: None,
                conflict: true,
                deleting: false,
                damaged: false,
                missing_media: false,
                error: Some("Entry replaced".into()),
            }];
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        let mut previous = None;
        for (deleting, damaged) in [(false, false), (true, false), (true, true), (false, true)] {
            view.update(cx, |w, cx| {
                w.pending[0].deleting = deleting;
                w.pending[0].damaged = damaged;
                cx.notify();
            });
            cx.run_until_parked();
            let tree = cx.take_accessibility_tree_update().unwrap();
            let (remote, node) = tree
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some("Keep AniList version for Series"))
                .unwrap();
            assert_ne!(previous, Some(*remote));
            previous = Some(*remote);
            assert_eq!(
                node.description().unwrap().contains("Pending removal"),
                deleting
            );
            assert_eq!(cx.debug_bounds("pending-local-9").is_some(), !damaged);
        }
        use super::super::workspace_tests::{accessible_button, click_button};
        let displayed = view.update(cx, |w, cx| {
            w.pending[0].damaged = false;
            w.pending[0].target_entry_id = Some(41);
            cx.notify();
            w.pending[0].clone()
        });
        let label = "Send saved change for Series";
        let mut stale = accessible_button(cx, label);
        for target_changed in [true, false] {
            view.update(cx, |w, cx| {
                if target_changed {
                    w.pending[0].target_entry_id = Some(42);
                } else {
                    w.pending[0].revision = "rotated".into();
                }
                cx.notify();
            });
            let current = accessible_button(cx, label);
            assert_ne!(current, stale);
            click_button(cx, stale);
            view.read_with(cx, |w, _| assert!(!w.pending_busy && w.active_writes == 0));
            stale = current;
        }
        view.update_in(cx, |w, win, cx| {
            let request = w.pending_request;
            w.resolve_pending(PendingAction::KeepRemote, displayed, win, cx);
            assert!(!w.pending_busy && w.active_writes == 0);
            assert!(w.pending_request > request);
        });
    }

    #[gpui::test]
    fn view_release_stale_failure_does_not_open_update_failed_after_dismiss_or_stop(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::workspace_tests::{fixture, settle};

        let sample_update = || kurisu_core::models::UpdateInfo {
            available: true,
            tag: "v9.9.9".into(),
            version: "9.9.9".into(),
            current: "1.0.0".into(),
            html_url: "https://github.com/CateDesu/Kurisu/releases/tag/v9.9.9".into(),
            can_install: false,
            restart_pending: false,
            body: String::new(),
        };

        let (core, runtime, _dir) = fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.update = Some(sample_update());
            w.open_update_release_with("v9.9.9".into(), async move { rx.await.unwrap() }, win, cx);
            w.update = None;
            cx.notify();
        });
        tx.send(Err("browser launch failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| {
            assert!(w.update_failed.is_empty());
            assert_ne!(w.active_modal(), Some(ModalLayer::UpdateFailed));
        });

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.update = Some(sample_update());
            w.open_update_release_with("v9.9.9".into(), async move { rx.await.unwrap() }, win, cx);
            w.stopping = true;
            cx.notify();
        });
        tx.send(Err("browser launch failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| {
            assert!(w.update_failed.is_empty());
            assert_ne!(w.active_modal(), Some(ModalLayer::UpdateFailed));
        });

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.stopping = false;
            w.update = Some(sample_update());
            w.open_update_release_with("v9.9.9".into(), async move { rx.await.unwrap() }, win, cx);
            w.core.begin_login_intent();
            assert_ne!(w.generation, w.core.generation());
            cx.notify();
        });
        tx.send(Err("browser launch failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| {
            assert!(w.update_failed.is_empty());
            assert_ne!(w.active_modal(), Some(ModalLayer::UpdateFailed));
        });

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        view.update_in(cx, |w, win, cx| {
            w.generation = w.core.generation();
            w.stopping = false;
            w.update = Some(sample_update());
            w.open_update_release_with("v9.9.9".into(), async move { rx.await.unwrap() }, win, cx);
            cx.notify();
        });
        tx.send(Err("browser launch failed".into())).unwrap();
        settle(cx, &runtime);
        view.read_with(cx, |w, _| {
            assert_eq!(w.update_failed, "browser launch failed");
            assert_eq!(w.active_modal(), Some(ModalLayer::UpdateFailed));
        });
    }
}
