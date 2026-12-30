use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, InteractiveElement, Window, deferred, div, img, prelude::*, px,
    rgb,
};
use kurisu_core::Platform;
use kurisu_core::models::{
    EntryDetails, EntryEditTarget, FuzzyDate, LibraryFile, ListEntry, Media,
};

use super::covers::CoverOwner;
use super::state::{EditorState, EntryPatch, STATUSES, status_label};
use super::{
    EditorInputs, ModalLayer, PendingEditor, PendingEditorWait, Workspace, joined, now_seconds,
};
use crate::components::input::{TextInput, TextInputEvent};
use crate::components::{button, dialog, eyebrow, select_with_disabled};
use crate::contracts::Route;
use crate::theme::{ACCENT, DIM, EDGE, ERROR, INK, PANEL, PANEL_2, serif_font};

fn input(
    value: impl Into<String>,
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<TextInput> {
    let value = value.into();
    cx.new(|cx| TextInput::new(value, placeholder, window, cx))
}

fn optional_number(value: Option<i64>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

fn parse_part(value: &str, min: i64, max: i64) -> Result<Option<i64>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    let number = value
        .trim()
        .parse::<i64>()
        .map_err(|_| "Enter a valid date number.".to_string())?;
    if !(min..=max).contains(&number) {
        return Err(format!("Date values must be between {min} and {max}."));
    }
    Ok(Some(number))
}

fn editor_fields(inputs: &EditorInputs) -> [&Entity<TextInput>; 10] {
    [
        &inputs.progress,
        &inputs.score,
        &inputs.repeat,
        &inputs.notes,
        &inputs.started_year,
        &inputs.started_month,
        &inputs.started_day,
        &inputs.completed_year,
        &inputs.completed_month,
        &inputs.completed_day,
    ]
}

struct EditorSubmission {
    editor: EditorState,
    inputs: Option<[String; 10]>,
}

impl EditorSubmission {
    fn accept(
        &self,
        editor: &mut EditorState,
        inputs: Option<&EditorInputs>,
        details: Option<EntryDetails>,
        basic: Option<&ListEntry>,
        cx: &mut Context<Workspace>,
    ) {
        let saved_details = details.is_some();
        if let Some(details) = details {
            editor.accept_details(&self.editor, details);
        }
        if let Some(entry) = basic {
            editor.accept_basic(&self.editor, entry.clone());
        }
        if let Some(inputs) = inputs
            && let Some(submitted) = self.inputs.as_ref()
        {
            let values = [
                editor.progress.to_string(),
                optional_score(editor.score),
                editor.repeat.to_string(),
                editor.notes.clone(),
                optional_number(editor.started_at.year),
                optional_number(editor.started_at.month),
                optional_number(editor.started_at.day),
                optional_number(editor.completed_at.year),
                optional_number(editor.completed_at.month),
                optional_number(editor.completed_at.day),
            ];
            for (index, ((field, submitted), value)) in editor_fields(inputs)
                .into_iter()
                .zip(submitted)
                .zip(values)
                .enumerate()
            {
                let accepted = if index == 1 {
                    basic.is_some() && editor.score_format_matches(&self.editor)
                } else if index < 3 {
                    basic.is_some()
                } else {
                    saved_details
                };
                let matches = if index == 3 {
                    field.read(cx).value()
                        == crate::components::input::normalize_line_endings(submitted).as_ref()
                } else {
                    field.read(cx).value() == submitted
                };
                if accepted && matches {
                    field.update(cx, |input, cx| input.set_value(value, cx));
                }
            }
        }
    }
}

impl Workspace {
    pub(super) fn open_pending_editor(
        &mut self,
        completed_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_editor.as_ref() else {
            return;
        };
        let id = pending.id;
        if id != completed_id || !matches!(pending.wait, PendingEditorWait::Progress) {
            return;
        }
        if pending.route != self.route || self.list_or_detail_entry(id).is_none() {
            self.pending_editor = None;
            return;
        }
        if self.progress.edit(self.generation, id).is_some_and(|edit| {
            edit.dirty() || edit.busy() || edit.requires_review || edit.error.is_some()
        }) {
            return;
        }
        let auto_open = pending.auto_open && !self.edits_fenced() && !self.modal_open();
        self.pending_editor = None;
        if auto_open {
            self.open_editor(id, window, cx);
        }
    }

    pub(super) fn pending_editor_error(&self, id: i64) -> Option<&str> {
        let pending = self.pending_editor.as_ref()?;
        if !pending.auto_open || pending.id != id || pending.route != self.route {
            return None;
        }
        match &pending.wait {
            PendingEditorWait::Progress => self
                .progress
                .edit(self.generation, id)
                .filter(|edit| !edit.busy() && !edit.requires_review)?
                .error
                .as_deref(),
            PendingEditorWait::RefreshFailed(error) => Some(error),
            PendingEditorWait::Refresh => None,
        }
    }

    pub(super) fn set_editor_inputs_disabled(&self, disabled: bool, cx: &mut Context<Self>) {
        let Some(inputs) = self.editor_inputs.as_ref() else {
            return;
        };
        for input in [
            &inputs.progress,
            &inputs.repeat,
            &inputs.notes,
            &inputs.started_year,
            &inputs.started_month,
            &inputs.started_day,
            &inputs.completed_year,
            &inputs.completed_month,
            &inputs.completed_day,
        ] {
            input.update(cx, |input, cx| input.set_disabled(disabled, cx));
        }
        let score_disabled = disabled
            || self
                .editor
                .as_ref()
                .is_none_or(|editor| !editor.score_available());
        inputs
            .score
            .update(cx, |input, cx| input.set_disabled(score_disabled, cx));
    }

    pub(super) fn open_editor(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.edits_fenced() || self.modal_open() {
            return;
        }
        if self.progress.deleting(self.generation, id)
            || self
                .progress
                .edit(self.generation, id)
                .is_some_and(|edit| edit.requires_review)
        {
            return;
        }
        if let Some(pending) = self
            .pending_editor
            .as_mut()
            .filter(|pending| pending.id == id && pending.route == self.route)
        {
            match pending.wait {
                PendingEditorWait::RefreshFailed(_) => {
                    pending.wait = PendingEditorWait::Refresh;
                    pending.auto_open = true;
                    self.queue_list_refresh(Some(vec![id]), window, cx);
                    cx.notify();
                    return;
                }
                PendingEditorWait::Progress => {
                    if self
                        .progress
                        .edit(self.generation, id)
                        .is_some_and(|edit| edit.dirty() || edit.busy() || edit.error.is_some())
                    {
                        pending.auto_open = true;
                        self.progress.retry_error(self.generation, id);
                        self.save_progress(id, window, cx);
                        return;
                    }
                }
                PendingEditorWait::Refresh => {
                    pending.auto_open = true;
                    return;
                }
            }
        }
        self.pending_editor = None;
        if let Some(edit) = self.progress.edit(self.generation, id)
            && (edit.dirty() || edit.in_flight)
        {
            self.pending_editor = Some(PendingEditor {
                id,
                route: self.route.clone(),
                wait: PendingEditorWait::Progress,
                auto_open: true,
            });
            self.progress.retry_error(self.generation, id);
            self.save_progress(id, window, cx);
            cx.notify();
            return;
        }
        self.cancel_reads("editor-recs");
        self.cancel_reads("editor-details");
        let Some(entry) = self.entry_for_edit(id) else {
            return;
        };
        let cover_url = entry
            .media
            .as_ref()
            .and_then(|media| media.cover_medium.as_deref())
            .map(str::to_owned);
        self.editor_action_revision = self.editor_action_revision.wrapping_add(1);
        self.editor = Some(EditorState::new(entry.clone()));
        self.editor.as_mut().unwrap().displayed_format =
            self.profile.as_ref().and_then(|u| u.score_format.clone());
        if let Some(url) = cover_url {
            self.request_cover_for(CoverOwner::Editor, (id, 48, 64), &url);
        }
        self.editor_status_open = false;
        self.editor_recs.clear();
        self.editor_recs_error.clear();
        self.added_recommendations.clear();
        self.editor_details_open = false;
        self.editor_details_loading = false;
        let inputs = EditorInputs {
            progress: input(entry.progress.to_string(), "Episodes", window, cx),
            score: input(optional_score(entry.score), "Score", window, cx),
            repeat: input(entry.repeat.to_string(), "Rewatches", window, cx),
            notes: input("", "Notes", window, cx),
            started_year: input("", "Year", window, cx),
            started_month: input("", "Month", window, cx),
            started_day: input("", "Day", window, cx),
            completed_year: input("", "Year", window, cx),
            completed_month: input("", "Month", window, cx),
            completed_day: input("", "Day", window, cx),
        };
        for (field, label) in [
            (&inputs.started_year, "Started year"),
            (&inputs.started_month, "Started month"),
            (&inputs.started_day, "Started day"),
            (&inputs.completed_year, "Completed year"),
            (&inputs.completed_month, "Completed month"),
            (&inputs.completed_day, "Completed day"),
        ] {
            field.update(cx, |input, cx| input.set_accessible_label(label, cx));
        }
        inputs
            .notes
            .update(cx, |input, cx| input.set_multiline(true, cx));
        self.editor_subscriptions.clear();
        self.editor_subscriptions.push(cx.subscribe_in(
            &inputs.progress,
            window,
            |this, field, event, window, cx| match event {
                TextInputEvent::Changed(value) => {
                    if this.edits_fenced() {
                        this.restore_fenced_editor_input(0, cx);
                        return;
                    }
                    if let (Some(editor), Ok(number)) =
                        (this.editor.as_mut(), value.trim().parse::<i64>())
                        && (0..=i64::from(i32::MAX)).contains(&number)
                    {
                        editor.edit_progress(number);
                        if editor.status == "COMPLETED" && editor.progress != number {
                            field.update(cx, |input, cx| {
                                input.set_value(editor.progress.to_string(), cx)
                            });
                        }
                        cx.notify();
                    }
                }
                TextInputEvent::Submitted => this.submit_editor(window, cx),
            },
        ));
        for (index, field) in [
            (1, &inputs.score),
            (2, &inputs.repeat),
            (4, &inputs.started_year),
            (5, &inputs.started_month),
            (6, &inputs.started_day),
            (7, &inputs.completed_year),
            (8, &inputs.completed_month),
            (9, &inputs.completed_day),
        ] {
            self.editor_subscriptions.push(cx.subscribe_in(
                field,
                window,
                move |this, _, event, window, cx| match event {
                    TextInputEvent::Changed(_) => {
                        if this.edits_fenced() {
                            this.restore_fenced_editor_input(index, cx);
                        } else if index == 1
                            && let Some(editor) = &mut this.editor
                        {
                            editor.score_edited = true;
                        }
                    }
                    TextInputEvent::Submitted => this.submit_editor(window, cx),
                },
            ));
        }
        self.editor_subscriptions.push(cx.subscribe_in(
            &inputs.notes,
            window,
            |this, _, event, _window, cx| {
                if matches!(event, TextInputEvent::Changed(_)) && this.edits_fenced() {
                    this.restore_fenced_editor_input(3, cx);
                }
            },
        ));
        self.editor_inputs = Some(inputs);
        self.fenced_editor_inputs = None;
        self.set_editor_inputs_disabled(false, cx);
        let editor_input = self
            .editor_inputs
            .as_ref()
            .map(|inputs| inputs.progress.entity_id());
        let account = self.profile.as_ref().map(|user| user.id);
        let generation = self.generation;
        let core = self.core.clone();
        let worker = core.clone();
        let job = core.spawn(async move { worker.get_recommendations(id).await });
        self.replace_reads("editor-recs", vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.read_scope_current(generation, account) {
                    return;
                }
                if this
                    .editor_inputs
                    .as_ref()
                    .map(|inputs| inputs.progress.entity_id())
                    != editor_input
                    || this
                        .editor
                        .as_ref()
                        .is_none_or(|editor| editor.media_id != id)
                {
                    if let Ok(recs) = &result {
                        this.refresh_cached_catalog(recs, window, cx);
                    }
                    return;
                }
                match result {
                    Ok(recs) => {
                        this.apply_catalog_totals(&recs, window, cx);
                        this.ensure_cover_scale(window.scale_factor());
                        for media in recs.iter().take(12) {
                            if let Some(url) = media.cover_medium.as_deref() {
                                this.request_cover_for(
                                    CoverOwner::Editor,
                                    (media.id, 96, 128),
                                    url,
                                );
                            }
                        }
                        this.editor_recs = recs;
                        this.editor_recs_error.clear();
                    }
                    Err(_) => this.editor_recs_error.clear(),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn editor_controls_disabled(&self) -> bool {
        self.edits_fenced()
            || self.active_modal() != Some(ModalLayer::Editor)
            || self.editor.as_ref().is_none_or(|editor| editor.busy)
    }

    pub(super) fn leave_clean_editor(&mut self, cx: &mut Context<Self>) -> bool {
        if self.editor_controls_disabled() {
            return false;
        }
        let invalid = self.read_editor_inputs(cx).is_err();
        if invalid
            || self.editor.as_ref().is_some_and(|editor| {
                self.editor_is_dirty(editor)
                    || !editor.error.is_empty()
                    || editor.review_progress.is_some()
            })
        {
            self.editor.as_mut().unwrap().show_discard_hint = true;
            cx.notify();
            return false;
        }
        self.close_editor(cx);
        true
    }

    pub(super) fn dismiss_editor(&mut self, cx: &mut Context<Self>) {
        if !self.editor_controls_disabled() {
            self.close_editor(cx);
        }
    }

    pub(super) fn capture_fenced_editor_inputs(&mut self, cx: &gpui::App) {
        if self.fenced_editor_inputs.is_none()
            && let Some(inputs) = self.editor_inputs.as_ref()
        {
            self.fenced_editor_inputs =
                Some(editor_fields(inputs).map(|field| field.read(cx).value().to_owned()));
        }
    }

    pub(super) fn sync_fenced_editor_inputs(&mut self, cx: &gpui::App) {
        if self.fenced_editor_inputs.is_some()
            && let Some(inputs) = self.editor_inputs.as_ref()
        {
            self.fenced_editor_inputs =
                Some(editor_fields(inputs).map(|field| field.read(cx).value().to_owned()));
        }
    }

    fn restore_fenced_editor_input(&self, index: usize, cx: &mut Context<Self>) {
        let Some(inputs) = self.editor_inputs.as_ref() else {
            return;
        };
        let fallback = || {
            self.editor.as_ref().map(|editor| match index {
                0 => editor.progress.to_string(),
                1 => optional_score(editor.score),
                2 => editor.repeat.to_string(),
                3 => editor.notes.clone(),
                4 => optional_number(editor.started_at.year),
                5 => optional_number(editor.started_at.month),
                6 => optional_number(editor.started_at.day),
                7 => optional_number(editor.completed_at.year),
                8 => optional_number(editor.completed_at.month),
                9 => optional_number(editor.completed_at.day),
                _ => String::new(),
            })
        };
        if let Some(value) = self
            .fenced_editor_inputs
            .as_ref()
            .map(|values| values[index].clone())
            .or_else(fallback)
        {
            editor_fields(inputs)[index].update(cx, |input, cx| input.set_value(value, cx));
        }
    }

    pub(super) fn close_editor(&mut self, cx: &mut Context<Self>) {
        if self.editor.as_ref().is_some_and(|editor| editor.busy) {
            return;
        }
        self.editor = None;
        self.retain_cover_route();
        self.cancel_reads("editor-recs");
        self.cancel_reads("editor-details");
        self.editor_status_open = false;
        self.editor_inputs = None;
        self.fenced_editor_inputs = None;
        self.editor_subscriptions.clear();
        self.editor_recs.clear();
        cx.notify();
    }

    pub(super) fn requeue_editor_covers(&mut self) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let mut visible = Vec::with_capacity(13);
        if let Some(url) = editor
            .media
            .as_ref()
            .and_then(|media| media.cover_medium.as_deref())
        {
            visible.push(((editor.media_id, 48, 64), url.to_string()));
        }
        for media in self.editor_recs.iter().take(12) {
            if let Some(url) = media.cover_medium.as_deref() {
                visible.push(((media.id, 96, 128), url.to_string()));
            }
        }
        self.replace_cover_region(CoverOwner::Editor, visible, Vec::new());
    }

    pub(super) fn resume_editor_details(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editor_details_open
            && !self.edits_fenced()
            && self.profile.is_some()
            && self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.details_error.is_empty())
        {
            self.load_editor_details(window, cx);
        }
    }

    fn load_editor_details(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.stopping || self.core.generation() != self.generation {
            return;
        }
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if self.editor_details_loading || editor.details.is_some() {
            return;
        }
        editor.details_error.clear();
        let id = editor.media_id;
        let target = EntryEditTarget {
            account_id: self.profile.as_ref().map(|user| user.id),
            identity: editor.saved_identity(),
        };
        let editor_input = self
            .editor_inputs
            .as_ref()
            .map(|inputs| inputs.progress.entity_id());
        let generation = self.generation;
        self.editor_details_loading = true;
        let core = self.core.clone();
        let worker = core.clone();
        let job = core.spawn(async move { worker.get_editor_entry_details(id, target).await });
        let job_id = job.id();
        self.replace_reads("editor-details", vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.stopping
                    || generation != this.generation
                    || this.core.generation() != generation
                    || this
                        .read_aborts
                        .get("editor-details")
                        .is_none_or(|handles| handles[0].id() != job_id)
                    || this
                        .editor_inputs
                        .as_ref()
                        .map(|inputs| inputs.progress.entity_id())
                        != editor_input
                    || this
                        .editor
                        .as_ref()
                        .is_none_or(|editor| editor.media_id != id)
                {
                    return;
                }
                this.cancel_reads("editor-details");
                this.editor_details_loading = false;
                match result {
                    Ok(details) => {
                        if let Some(inputs) = this.editor_inputs.as_ref() {
                            set_detail_inputs(inputs, &details, cx);
                        }
                        this.sync_fenced_editor_inputs(cx);
                        this.editor.as_mut().unwrap().apply_details(details);
                    }
                    Err(error) => {
                        this.editor.as_mut().unwrap().details_error =
                            format!("Entry details are unavailable. {error}")
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn review_editor_progress(&mut self, cx: &mut Context<Self>) {
        if self.editor_controls_disabled() {
            return;
        }
        if let Some(editor) = self.editor.as_mut().filter(|editor| !editor.busy) {
            let previous = editor.progress;
            editor.review_progress();
            if editor.progress != previous
                && let Some(inputs) = self.editor_inputs.as_ref()
                && inputs.progress.read(cx).value().trim().parse::<i64>() == Ok(previous)
            {
                inputs.progress.update(cx, |input, cx| {
                    input.set_value(editor.progress.to_string(), cx)
                });
            }
            cx.notify();
        }
    }

    pub(super) fn clear_editor_score(&mut self, cx: &mut Context<Self>) {
        if self.edits_fenced() {
            return;
        }
        if let Some(editor) = self
            .editor
            .as_mut()
            .filter(|editor| !editor.busy && editor.score_available())
        {
            editor.score = None;
            editor.score_cleared = true;
            if let Some(inputs) = self.editor_inputs.as_ref() {
                inputs.score.update(cx, |input, cx| input.set_value("", cx));
            }
        }
    }

    pub(super) fn read_editor_inputs(&mut self, cx: &gpui::App) -> Result<(), String> {
        let Some(inputs) = self.editor_inputs.as_ref() else {
            return Err("Editor is closed.".into());
        };
        let Some(editor) = self.editor.as_mut() else {
            return Err("Editor is closed.".into());
        };
        let progress = inputs
            .progress
            .read(cx)
            .value()
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|value| (0..=i64::from(i32::MAX)).contains(value))
            .ok_or_else(|| "Enter a valid episode progress.".to_string())?;
        let repeat = inputs
            .repeat
            .read(cx)
            .value()
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|value| (0..=1000).contains(value))
            .ok_or_else(|| "Enter a valid rewatch count.".to_string())?;
        if editor.progress != progress {
            editor.edit_progress(progress);
        }
        editor.repeat = repeat;
        if editor.score_available() {
            let score = inputs.score.read(cx).value().trim();
            let score = if score.is_empty() {
                None
            } else {
                let score = score
                    .parse::<f64>()
                    .map_err(|_| "Enter a valid score.".to_string())?;
                if !score.is_finite() {
                    return Err("Enter a valid score.".into());
                }
                Some(score)
            };
            let format = editor.displayed_format.clone();
            editor.read_score(score, format.as_deref());
        } else if inputs.score.read(cx).value() != optional_score(editor.score) {
            return Err(
                "Reconnect to AniList to load your score format before editing a score.".into(),
            );
        }
        if editor.details.is_some() {
            editor.notes = inputs.notes.read(cx).value().to_string();
            if editor.notes.chars().count() > 6000 {
                return Err("Notes must be 6000 characters or less.".into());
            }
            editor.started_at = FuzzyDate {
                year: parse_part(inputs.started_year.read(cx).value(), 1, 9999)?,
                month: parse_part(inputs.started_month.read(cx).value(), 1, 12)?,
                day: parse_part(inputs.started_day.read(cx).value(), 1, 31)?,
            };
            editor.completed_at = FuzzyDate {
                year: parse_part(inputs.completed_year.read(cx).value(), 1, 9999)?,
                month: parse_part(inputs.completed_month.read(cx).value(), 1, 12)?,
                day: parse_part(inputs.completed_day.read(cx).value(), 1, 31)?,
            };
        }
        Ok(())
    }

    fn submit_editor(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editor_controls_disabled() {
            return;
        }
        self.save_editor(window, cx);
    }

    fn needs_score_correction(&self, id: i64) -> bool {
        self.pending.iter().any(|change| {
            change.media_id == id
                && self
                    .profile
                    .as_ref()
                    .is_some_and(|user| user.id == change.account_id)
                && change.needs_score_correction
        })
    }

    pub(super) fn editor_basic_patch(&self, editor: &EditorState) -> EntryPatch {
        let mut basic_patch = editor.basic_patch(editor.score_available());
        if basic_patch.progress.is_none()
            && let Some(progress) = editor.entered_progress()
            && self.pending.iter().any(|change| {
                change.media_id == editor.media_id
                    && self
                        .profile
                        .as_ref()
                        .is_some_and(|user| user.id == change.account_id)
                    && change.needs_progress_correction
            })
        {
            basic_patch.progress = Some(progress);
        }
        if editor.score_edited
            && editor.score_available()
            && self.needs_score_correction(editor.media_id)
        {
            basic_patch.score = Some(editor.score.unwrap_or(0.0));
        }
        if basic_patch.status.is_none()
            && let Some(status @ ("CURRENT" | "REPEATING" | "COMPLETED")) = editor.chosen_status()
            && self.pending.iter().any(|change| {
                change.media_id == editor.media_id
                    && change.conflict
                    && change.status.as_deref() == Some(status)
                    && (change.progress == Some(editor.progress)
                        || status == "COMPLETED" && change.progress.is_none())
            })
        {
            basic_patch.status = Some(status.into());
        }
        basic_patch
    }

    pub(super) fn editor_is_dirty(&self, editor: &EditorState) -> bool {
        !self.editor_basic_patch(editor).is_empty() || !editor.details_patch().is_empty()
    }

    pub(super) fn save_editor(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.close_ready || self.editor.as_ref().is_none_or(|editor| editor.busy) {
            return;
        }
        if let Err(error) = self.read_editor_inputs(cx) {
            self.editor.as_mut().unwrap().error = error;
            cx.notify();
            return;
        }
        let details_patch = self.editor.as_ref().unwrap().details_patch();
        let basic_patch = self.editor_basic_patch(self.editor.as_ref().unwrap());
        if details_patch.is_empty() && basic_patch.is_empty() {
            self.close_editor(cx);
            return;
        }
        let offline = self.offline;
        let editor = self.editor.as_mut().unwrap();
        if offline && !details_patch.is_empty() {
            editor.error =
                "Reconnect to AniList before saving notes, dates or custom lists.".into();
            cx.notify();
            return;
        }
        editor.busy = true;
        self.editor_status_open = false;
        editor.error.clear();
        editor.show_discard_hint = false;
        let id = editor.media_id;
        let expected_progress = editor.saved_progress();
        let displayed_format = editor.displayed_format.clone();
        let submitted = EditorSubmission {
            editor: editor.clone(),
            inputs: self
                .editor_inputs
                .as_ref()
                .map(|inputs| editor_fields(inputs).map(|field| field.read(cx).value().to_owned())),
        };
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let target = EntryEditTarget {
            account_id: account,
            identity: editor.saved_identity(),
        };
        let editor_input = self
            .editor_inputs
            .as_ref()
            .map(|inputs| inputs.progress.entity_id());
        let previous = self.list.entry(id).cloned();
        self.set_editor_inputs_disabled(true, cx);
        self.active_writes += 1;
        cx.notify();
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let worker = core.clone();
            let result = core
                .spawn(async move {
                    let mut saved_details = None;
                    if !details_patch.is_empty() {
                        match worker
                            .update_editor_entry_details(
                                id,
                                target.clone(),
                                details_patch.notes,
                                details_patch.started_at,
                                details_patch.completed_at,
                                details_patch.custom_lists,
                            )
                            .await
                        {
                            Ok(value) => saved_details = Some(value),
                            Err(error) => return (saved_details, Err(error), None),
                        }
                    }
                    let basic = if basic_patch.is_empty() {
                        Ok(None)
                    } else {
                        worker
                            .update_editor_entry(
                                id,
                                target,
                                basic_patch.status,
                                basic_patch.progress,
                                basic_patch.score,
                                basic_patch.repeat,
                                expected_progress,
                                displayed_format,
                            )
                            .await
                            .map(Some)
                    };
                    let current = if basic.is_err() {
                        worker.get_entry(id).await.ok().flatten()
                    } else {
                        None
                    };
                    (saved_details, basic, current)
                })
                .await;
            #[cfg(all(test, feature = "fixture-runtime"))]
            {
                let gate = tests::SAVE_ACK_GATE.lock().unwrap().take();
                if let Some(gate) = gate {
                    tests::SAVE_ACK_WAITING.store(true, std::sync::atomic::Ordering::SeqCst);
                    gate.await.unwrap();
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.active_writes = this.active_writes.saturating_sub(1);
                let same_editor = this.profile.as_ref().map(|user| user.id) == account
                    && this
                        .editor_inputs
                        .as_ref()
                        .map(|inputs| inputs.progress.entity_id())
                        == editor_input
                    && this
                        .editor
                        .as_ref()
                        .is_some_and(|editor| editor.media_id == id);
                if generation != this.generation || !same_editor {
                    // Session changes can restore or stash the editor before acknowledgement.
                    if let Ok((details, basic, _)) = result {
                        let draft = if same_editor {
                            Some((this.editor.as_mut().unwrap(), this.editor_inputs.as_ref()))
                        } else {
                            account
                                .and_then(|account| this.editor_drafts.get_mut(&account))
                                .filter(|draft| {
                                    draft.editor.media_id == id
                                        && draft
                                            .inputs
                                            .as_ref()
                                            .map(|inputs| inputs.progress.entity_id())
                                            == editor_input
                                })
                                .map(|draft| (&mut draft.editor, draft.inputs.as_ref()))
                        };
                        if let Some((editor, inputs)) = draft {
                            submitted.accept(
                                editor,
                                inputs,
                                details,
                                basic.as_ref().ok().and_then(|entry| entry.as_ref()),
                                cx,
                            );
                            if same_editor {
                                this.sync_fenced_editor_inputs(cx);
                            }
                        }
                    }
                    this.check_barrier(window, cx);
                    cx.notify();
                    return;
                }
                this.editor.as_mut().unwrap().busy = false;
                match result {
                    Ok((saved_details, basic, current)) => {
                        submitted.accept(
                            this.editor.as_mut().unwrap(),
                            this.editor_inputs.as_ref(),
                            saved_details,
                            basic.as_ref().ok().and_then(|entry| entry.as_ref()),
                            cx,
                        );
                        this.sync_fenced_editor_inputs(cx);
                        match basic {
                            Ok(entry) => {
                                if let Some(entry) = entry {
                                    if this.list.entry_matches(id, previous.as_ref()) {
                                        let change =
                                            this.list.apply_one(entry.clone(), now_seconds());
                                        this.progress.reconcile_entry(generation, &entry);
                                        this.update_step_error();
                                        this.apply_list_change(change);
                                        this.discovery_list_changed();
                                        this.reconcile_open_entries(Some(&[id]), cx);
                                    } else {
                                        // A later snapshot owns the visible entry, including deletion.
                                        this.queue_list_refresh(Some(vec![id]), window, cx);
                                    }
                                }
                                this.close_editor(cx);
                            }
                            Err(error) => {
                                let editor = this.editor.as_mut().unwrap();
                                if let Some(entry) = &current {
                                    editor.adopt_queued_entry(entry);
                                }
                                editor.review_progress = current
                                    .filter(|entry| {
                                        editor.matches_entry(entry)
                                            && entry.progress != editor.saved_progress()
                                    })
                                    .map(|entry| entry.progress);
                                editor.error = error;
                            }
                        }
                    }
                    Err(error) => this.editor.as_mut().unwrap().error = error.to_string(),
                }
                if this.editor.is_some() {
                    this.set_editor_inputs_disabled(this.edits_fenced(), cx);
                }
                this.check_barrier(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_editor(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editor_controls_disabled() {
            return;
        }
        if self.offline {
            if let Some(editor) = self.editor.as_mut() {
                editor.error = "Reconnect to AniList before removing this entry.".into();
            }
            cx.notify();
            return;
        }
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if editor.busy || self.progress.busy(self.generation, editor.media_id) {
            return;
        }
        if !editor.confirming_delete {
            editor.confirming_delete = true;
            self.editor_action_revision = self.editor_action_revision.wrapping_add(1);
            let confirmation = self.editor_action_revision;
            let id = editor.media_id;
            let generation = self.generation;
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = this.update_in(cx, |this, _window, cx| {
                    if this.generation == generation
                        && this.editor_action_revision == confirmation
                        && this
                            .editor
                            .as_ref()
                            .is_some_and(|editor| editor.media_id == id)
                    {
                        this.editor.as_mut().unwrap().confirming_delete = false;
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
            return;
        }
        editor.confirming_delete = false;
        let id = editor.media_id;
        if !self.progress.begin_delete(self.generation, id) {
            return;
        }
        editor.busy = true;
        self.editor_status_open = false;
        self.set_editor_inputs_disabled(true, cx);
        cx.notify();
        self.perform_delete(window, cx);
    }

    pub(super) fn perform_delete(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let id = editor.media_id;
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let target = EntryEditTarget {
            account_id: account,
            identity: editor.saved_identity(),
        };
        let entry_revision = self.list.revision();
        let editor_input = self
            .editor_inputs
            .as_ref()
            .map(|inputs| inputs.progress.entity_id());
        self.active_writes += 1;
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let worker = core.clone();
            let result = joined(
                core.spawn(async move { worker.delete_editor_entry(id, target).await })
                    .await,
            );
            #[cfg(all(test, feature = "fixture-runtime"))]
            {
                let gate = tests::DELETE_ACK_GATE.lock().unwrap().take();
                if let Some(gate) = gate {
                    tests::DELETE_ACK_WAITING.store(true, std::sync::atomic::Ordering::SeqCst);
                    gate.await.unwrap();
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.active_writes = this.active_writes.saturating_sub(1);
                this.progress.finish_delete(generation, id, result.is_ok());
                if generation == this.generation {
                    this.list.step_error = this
                        .progress
                        .first_error(generation)
                        .unwrap_or_default()
                        .into();
                }
                // Expiry can stash the editor before deletion is acknowledged.
                if result.is_ok()
                    && let Some(account) = account
                    && this.editor_drafts.get(&account).is_some_and(|draft| {
                        draft.editor.media_id == id
                            && draft
                                .inputs
                                .as_ref()
                                .map(|inputs| inputs.progress.entity_id())
                                == editor_input
                    })
                {
                    this.editor_drafts.remove(&account);
                }
                if this.profile.as_ref().map(|user| user.id) != account
                    || this
                        .editor_inputs
                        .as_ref()
                        .map(|inputs| inputs.progress.entity_id())
                        != editor_input
                    || this
                        .editor
                        .as_ref()
                        .is_none_or(|editor| editor.media_id != id)
                {
                    this.check_barrier(window, cx);
                    cx.notify();
                    return;
                }
                this.editor.as_mut().unwrap().busy = false;
                match result {
                    Ok(()) => {
                        if generation == this.generation && this.list.revision() == entry_revision {
                            let change = this.list.apply_scoped(&[id], vec![None], now_seconds());
                            this.apply_list_change(change);
                            this.discovery_list_changed();
                            this.reconcile_open_entries(Some(&[id]), cx);
                        } else if generation == this.generation {
                            this.queue_list_refresh(Some(vec![id]), window, cx);
                        }
                        this.close_editor(cx);
                    }
                    Err(error) => this.editor.as_mut().unwrap().error = error,
                }
                if this.editor.is_some() {
                    this.set_editor_inputs_disabled(this.edits_fenced(), cx);
                }
                this.check_barrier(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_editor_detail(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.route != Route::Anime(id)
            && self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.media_id == id)
            && self.leave_clean_editor(cx)
        {
            self.navigate(Route::Anime(id), window, cx);
        }
    }

    fn editor_next_file(&self, id: i64) -> Option<&LibraryFile> {
        let editor = self
            .editor
            .as_ref()
            .filter(|editor| editor.media_id == id)?;
        self.library_files
            .episode(id, editor.progress.checked_add(1)?)
    }

    fn open_editor_episode(
        &mut self,
        id: i64,
        episode: i64,
        path: &str,
        generation: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor_controls_disabled()
            || self.generation != generation
            || self.core.generation() != generation
            || !self
                .editor_next_file(id)
                .is_some_and(|file| file.episode == Some(episode) && file.path == path)
        {
            return;
        }
        let path = std::path::PathBuf::from(path);
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        #[cfg(test)]
        let controlled = tests::take_open_path_hook(&path);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(
                core.spawn(async move {
                    #[cfg(test)]
                    if let Some(controlled) = controlled {
                        return controlled.await.map_err(|error| error.to_string())?;
                    }
                    tokio::task::spawn_blocking(move || {
                        crate::platform::NativePlatform.open_path(&path)
                    })
                    .await
                    .map_err(|error| error.to_string())?
                })
                .await,
            );
            let _ = this.update_in(cx, |this, _, cx| {
                if !this.stopping
                    && !this.close_ready
                    && this.generation == generation
                    && this.core.generation() == generation
                    && this.profile.as_ref().map(|user| user.id) == account
                    && let Err(error) = result
                {
                    this.global_error = error;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn choose_editor_status(&mut self, status: &'static str, cx: &mut Context<Self>) {
        if self.editor_controls_disabled() {
            return;
        }
        let Some(editor) = self.editor.as_mut().filter(|editor| !editor.busy) else {
            return;
        };
        let previous = editor.progress;
        if editor.choose_status(status)
            && let Some(inputs) = self.editor_inputs.as_ref()
            && (status == "COMPLETED"
                || inputs.progress.read(cx).value().trim().parse::<i64>() == Ok(previous))
        {
            inputs.progress.update(cx, |input, cx| {
                input.set_value(editor.progress.to_string(), cx)
            });
        }
        self.editor_status_open = false;
        cx.notify();
    }

    pub(super) fn render_editor(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(editor) = self.editor.as_ref() else {
            return div().into_any();
        };
        let Some(inputs) = self.editor_inputs.as_ref() else {
            return div().into_any();
        };
        let disabled = self.editor_controls_disabled();
        if self.editor_status_open
            && (disabled
                || (self.editor_status_focus_subscription.is_some()
                    && !self.editor_status_focus.contains_focused(window, cx)))
        {
            self.editor_status_open = false;
        }
        let id = editor.media_id;
        let title = editor
            .media
            .as_ref()
            .map(Media::display_title)
            .unwrap_or_else(|| format!("#{id}"));
        let max_height = (f32::from(window.viewport_size().height) - 64.).max(300.);
        let mut form = dialog("entry-editor", "Edit entry")
            .debug_selector(|| "entry-editor".into())
            .w(px(510.))
            .max_w_full()
            .max_h(px(max_height))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.))
            .on_any_mouse_down(cx.listener(|this, _, _, cx| {
                if this.editor_status_open {
                    this.editor_status_open = false;
                    cx.notify();
                }
            }));
        let mut header = div().w_full().flex().items_start().gap(px(12.)).mb(px(4.));
        if let Some(cover) = self.cover_images.get(&(id, 48, 64)).cloned() {
            header = header.child(
                gpui::img(cover)
                    .w(px(48.))
                    .h(px(64.))
                    .flex_shrink_0()
                    .rounded(px(4.))
                    .object_fit(gpui::ObjectFit::Cover),
            );
        }
        let watched = editor.total().map_or_else(
            || format!("{} eps watched", editor.saved_progress()),
            |total| format!("{}/{total} eps watched", editor.saved_progress()),
        );
        header = header.child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child({
                    let disabled = disabled || self.route == Route::Anime(id);
                    let mut heading = div()
                        .id("editor-title")
                        .debug_selector(|| "editor-title".into())
                        .role(gpui::Role::Button)
                        .aria_label(format!("Open details for {title}"))
                        .tab_stop(!disabled)
                        .font(serif_font())
                        .text_size(px(21.))
                        .line_height(px(26.))
                        .w_full()
                        .truncate()
                        .child(title);
                    if disabled {
                        heading = heading
                            .opacity(0.45)
                            .aria_description("Unavailable")
                            .a11y_synthetic_children(|builder| {
                                crate::components::disable_control_node(builder.parent_node())
                            })
                            .capture_any_mouse_down(|_, _, cx| cx.stop_propagation());
                    } else {
                        heading = heading
                            .focusable()
                            .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_editor_detail(id, window, cx)
                            }));
                    }
                    heading
                })
                .child(div().text_size(px(12.)).text_color(rgb(DIM)).child(watched)),
        );
        if let Some(file) = self.editor_next_file(id)
            && let Some(next_episode) = file.episode
        {
            let path = file.path.clone();
            let generation = self.generation;
            header = header.child(
                button(
                    format!("editor-play-next-{generation}-{id}-{next_episode}-{path}"),
                    format!("Play Ep {next_episode}"),
                    disabled,
                )
                .debug_selector(|| "editor-play-next".into())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_editor_episode(id, next_episode, &path, generation, window, cx);
                })),
            );
        }
        form = form.child(header);
        if !editor.error.is_empty() {
            form = form.child(
                div()
                    .id("editor-save-error")
                    .role(gpui::Role::Alert)
                    .aria_label(editor.error.clone())
                    .text_color(rgb(ERROR))
                    .child(editor.error.clone()),
            );
        } else if editor.show_discard_hint {
            form = form.child(
                div()
                    .id("editor-discard-hint")
                    .role(gpui::Role::Alert)
                    .text_color(rgb(ACCENT))
                    .child("Save your changes or choose Discard changes before leaving."),
            );
        }
        form = form.child(div().text_size(px(14.)).child("Status"));
        let mut status = select_with_disabled("editor-status", "Status", disabled)
            .when(!disabled, |control| {
                control.track_focus(&self.editor_status_focus)
            })
            .aria_expanded(self.editor_status_open && !disabled)
            .debug_selector(|| "editor-status".into())
            .relative()
            .w_full()
            .h(px(42.))
            .flex()
            .items_center()
            .justify_between()
            .child(status_label(&editor.status))
            .child("▾")
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.editor_controls_disabled() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" | "arrowup" | "down" | "arrowdown" => {
                        cx.stop_propagation();
                        let current = this.editor.as_ref().map(|editor| editor.status.as_str());
                        let index = STATUSES
                            .iter()
                            .position(|status| Some(*status) == current)
                            .unwrap_or(0);
                        let next = if matches!(event.keystroke.key.as_str(), "up" | "arrowup") {
                            index.saturating_sub(1)
                        } else {
                            (index + 1).min(STATUSES.len() - 1)
                        };
                        this.choose_editor_status(STATUSES[next], cx);
                    }
                    _ => {}
                }
            }))
            .on_click(cx.listener(|this, _, window, cx| {
                if this.editor_controls_disabled() {
                    return;
                }
                if this.editor_status_focus_subscription.is_none() {
                    let focus = this.editor_status_focus.clone();
                    this.editor_status_focus_subscription =
                        Some(cx.on_focus_out(&focus, window, |this, _, _, cx| {
                            if this.editor_status_open {
                                this.editor_status_open = false;
                                cx.notify();
                            }
                        }));
                }
                this.editor_status_open = !this.editor_status_open;
                cx.notify();
            }));
        if self.editor_status_open && self.active_modal() == Some(ModalLayer::Editor) {
            let mut choices = div()
                .id("editor-status-choices")
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                .absolute()
                .top(px(42.))
                .left(px(0.))
                .w_full()
                .occlude()
                .bg(rgb(PANEL_2))
                .border_1()
                .border_color(rgb(EDGE))
                .flex()
                .flex_col();
            for value in STATUSES {
                choices = choices.child(
                    button(
                        format!("edit-status-{value}"),
                        status_label(value),
                        disabled,
                    )
                    .debug_selector(move || format!("edit-status-choice-{value}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if this.editor_controls_disabled() {
                            return;
                        }
                        this.choose_editor_status(value, cx);
                        window.focus(&this.editor_status_focus, cx);
                    })),
                );
            }
            status = status.child(deferred(choices).priority(1));
        }
        form = form.child(
            div()
                .relative()
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                .child(status),
        );
        let score_format = editor.displayed_format.as_deref().unwrap_or("");
        let mut fields = div().flex().gap(px(10.));
        fields = fields.child(input_field(
            "Progress",
            inputs.progress.clone(),
            editor.total().map(|total| format!("/ {total}")),
        ));
        fields = fields.child(if matches!(score_format, "POINT_3" | "POINT_5") {
            div()
                .flex_1()
                .child(format!("Score {}", score_unit(score_format)))
                .into_any()
        } else {
            input_field(
                &if editor.score_available() {
                    format!("Score {}", score_unit(score_format))
                } else {
                    "Score unavailable".into()
                },
                inputs.score.clone(),
                None,
            )
        });
        fields = fields.child(div().w(px(96.)).flex_shrink_0().child(input_field(
            "Rewatches",
            inputs.repeat.clone(),
            None,
        )));
        form = form.child(fields);
        if !editor.score_available() {
            form =
                form.child(div().text_color(rgb(DIM)).child(
                    "Reconnect to AniList to load your score format before editing a score.",
                ));
        }
        if let Some(current) = editor.review_progress {
            form = form.child(
                button(
                    "review-editor-progress",
                    format!("Review current progress: {current}"),
                    disabled,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.review_editor_progress(cx);
                })),
            );
        }
        if matches!(score_format, "POINT_3" | "POINT_5") {
            let mut ratings = div().flex().gap(px(4.));
            ratings = ratings.child(button("score-clear", "Clear score", disabled).on_click(
                cx.listener(|this, _, _, cx| {
                    if !this.editor_controls_disabled() {
                        this.clear_editor_score(cx);
                        cx.notify();
                    }
                }),
            ));
            let limit = if score_format == "POINT_3" { 3 } else { 5 };
            for rating in 1..=limit {
                let label = if score_format == "POINT_3" {
                    ["😞", "😐", "😊"][(rating - 1) as usize]
                } else {
                    "★"
                };
                ratings = ratings.child(
                    button(
                        format!("score-choice-{rating}"),
                        format!("{label} {rating}"),
                        disabled,
                    )
                    .debug_selector(move || format!("score-choice-{rating}"))
                    .bg(rgb(if editor.score == Some(rating as f64) {
                        ACCENT
                    } else {
                        PANEL_2
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.editor_controls_disabled() {
                            return;
                        }
                        let correcting = this.needs_score_correction(id);
                        if let Some(editor) =
                            this.editor.as_mut().filter(|editor| editor.media_id == id)
                        {
                            let rating = rating as f64;
                            let score =
                                (correcting || editor.score != Some(rating)).then_some(rating);
                            let format = this
                                .profile
                                .as_ref()
                                .and_then(|u| u.score_format.as_deref());
                            editor.set_score(score, format);
                            if let Some(inputs) = this.editor_inputs.as_ref() {
                                inputs.score.update(cx, |input, cx| {
                                    input.set_value(optional_score(editor.score), cx)
                                });
                            }
                        }
                        cx.notify();
                    })),
                );
            }
            form = form.child(ratings);
        }
        form = form.child(
            div()
                .border_t_1()
                .border_color(rgb(EDGE))
                .pt(px(12.))
                .flex()
                .child(
                    button(
                        "edit-extra",
                        if self.editor_details_open {
                            "Notes, viewing dates and custom lists ▴"
                        } else {
                            "Notes, viewing dates and custom lists ▾"
                        },
                        disabled,
                    )
                    .bg(rgb(PANEL))
                    .border_color(rgb(PANEL))
                    .text_color(rgb(ACCENT))
                    .px(px(0.))
                    .py(px(0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.editor_controls_disabled() {
                            return;
                        }
                        this.editor_details_open = !this.editor_details_open;
                        if this.editor_details_open {
                            this.load_editor_details(window, cx);
                        }
                        cx.notify();
                    })),
                ),
        );
        if self.editor_details_open {
            if self.editor_details_loading {
                form = form.child(div().text_color(rgb(DIM)).child("Loading entry details…"));
            }
            if !editor.details_error.is_empty() {
                form = form.child(
                    div()
                        .text_color(rgb(ERROR))
                        .text_size(px(12.))
                        .child(editor.details_error.clone()),
                );
            }
            if let Some(details) = editor.details.as_ref() {
                if let Some(warning) = details.warning.as_ref() {
                    form = form.child(div().text_color(rgb(DIM)).child(format!(
                        "Showing saved entry details. Reconnect before saving changes. {warning}"
                    )));
                }
                form = form
                    .child(eyebrow("Notes"))
                    .child(inputs.notes.clone())
                    .child(
                        div()
                            .text_color(rgb(DIM))
                            .text_size(px(11.))
                            .child("Notes follow your AniList list privacy settings."),
                    );
                form = form
                    .child(eyebrow("Started viewing"))
                    .child(date_inputs(
                        "started",
                        &inputs.started_year,
                        &inputs.started_month,
                        &inputs.started_day,
                    ))
                    .child(eyebrow("Completed viewing"))
                    .child(date_inputs(
                        "completed",
                        &inputs.completed_year,
                        &inputs.completed_month,
                        &inputs.completed_day,
                    ))
                    .child(
                        div()
                            .text_color(rgb(DIM))
                            .text_size(px(11.))
                            .child("Leave unknown date parts blank."),
                    );
                if details.available_custom_lists.is_empty() {
                    form = form.child(div().text_color(rgb(DIM)).text_size(px(12.)).child("Create custom list names in your AniList list settings to assign them here."));
                } else {
                    form = form.child(eyebrow("Custom lists"));
                    let mut lists = div().flex().flex_wrap().gap(px(6.));
                    for name in &details.available_custom_lists {
                        let selected = editor.custom_lists.contains(name);
                        let label = name.clone();
                        lists = lists.child(
                            button(
                                format!("custom-{name}"),
                                format!("{} {name}", if selected { "☑" } else { "☐" }),
                                disabled,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if this.editor_controls_disabled() {
                                        return;
                                    }
                                    if let Some(editor) = this.editor.as_mut() {
                                        if let Some(index) = editor
                                            .custom_lists
                                            .iter()
                                            .position(|item| item == &label)
                                        {
                                            editor.custom_lists.remove(index);
                                        } else {
                                            editor.custom_lists.push(label.clone());
                                        }
                                    }
                                    cx.notify();
                                },
                            )),
                        );
                    }
                    form = form.child(lists);
                }
            }
        }
        let confirming = editor.confirming_delete;
        let revision = self.editor_action_revision;
        form = form.child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .mt(px(8.))
                .child(
                    button(
                        (
                            if confirming {
                                "confirm-delete-entry"
                            } else {
                                "delete-entry"
                            },
                            revision,
                        ),
                        if confirming {
                            "Confirm remove"
                        } else {
                            "Remove from list"
                        },
                        disabled
                            || self.offline
                            || self.progress.busy(self.generation, editor.media_id),
                    )
                    .text_color(rgb(ERROR))
                    .bg(rgb(PANEL))
                    .border_color(rgb(PANEL))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.editor_action_revision == revision
                            && this.editor.as_ref().is_some_and(|editor| {
                                editor.media_id == id && editor.confirming_delete == confirming
                            })
                        {
                            this.delete_editor(window, cx);
                        }
                    })),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            button(
                                ("cancel-editor", revision),
                                if editor.error.is_empty() && !editor.show_discard_hint {
                                    "Cancel"
                                } else {
                                    "Discard changes"
                                },
                                disabled,
                            )
                            .bg(rgb(PANEL_2))
                            .border_color(rgb(PANEL_2))
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_editor(cx))),
                        )
                        .child(
                            button(
                                ("save-editor", revision),
                                if editor.busy { "Saving…" } else { "Save" },
                                disabled,
                            )
                            .bg(rgb(ACCENT))
                            .border_color(rgb(ACCENT))
                            .text_color(rgb(INK))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit_editor(window, cx)),
                            ),
                        ),
                ),
        );
        if !self.editor_recs.is_empty() {
            form = form.child(eyebrow("You might also like"));
            let mut recs = div()
                .id("editor-recommendations")
                .debug_selector(|| "editor-recommendations".into())
                .w_full()
                .min_w_0()
                .flex()
                .gap(px(8.))
                .overflow_x_scroll()
                .pb(px(4.));
            for media in self.editor_recs.iter().take(12) {
                let rec_id = media.id;
                let added = self.added_recommendations.contains(&rec_id);
                let origin = Some(ModalLayer::Editor);
                let busy = self.add_media_blocked(rec_id, origin);
                let title = media.display_title();
                let cover = self.cover_images.get(&(rec_id, 96, 128)).cloned();
                let cover = if let Some(image) = cover {
                    img(image)
                        .w(px(96.))
                        .h(px(128.))
                        .object_fit(gpui::ObjectFit::Cover)
                        .into_any()
                } else {
                    div().w(px(96.)).h(px(128.)).bg(rgb(PANEL_2)).into_any()
                };
                let mut rec = div()
                    .id(format!("editor-rec-{rec_id}"))
                    .debug_selector(move || format!("editor-rec-{rec_id}"))
                    .role(gpui::Role::Button)
                    .aria_label(format!("{title} — add to Plan to Watch"))
                    .tab_stop(!busy)
                    .w(px(96.))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !busy && !this.add_media_blocked(rec_id, origin) {
                            this.add_media(rec_id, "PLANNING", origin, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .w(px(96.))
                            .h(px(128.))
                            .overflow_hidden()
                            .rounded(px(4.))
                            .child(cover),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .mt(px(4.))
                            .text_size(px(12.))
                            .text_color(rgb(DIM))
                            .whitespace_normal()
                            .line_clamp(2)
                            .child(if added { "✓ Added".into() } else { title }),
                    );
                if busy {
                    rec = rec
                        .aria_description("Unavailable")
                        .a11y_synthetic_children(|builder| {
                            crate::components::disable_control_node(builder.parent_node())
                        })
                        .capture_any_mouse_down(|_, _, cx| cx.stop_propagation());
                } else {
                    let weak = cx.weak_entity();
                    rec = rec
                        .on_a11y_action(gpui::AccessibleAction::Click, move |_, window, app| {
                            let _ = weak.update(app, |this, cx| {
                                if this
                                    .editor
                                    .as_ref()
                                    .is_some_and(|editor| editor.media_id == id)
                                    && this
                                        .editor_recs
                                        .iter()
                                        .take(12)
                                        .any(|media| media.id == rec_id)
                                {
                                    this.add_media(rec_id, "PLANNING", origin, window, cx);
                                }
                            });
                        })
                        .focusable()
                        .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                        .cursor_pointer();
                }
                recs = recs.child(rec);
            }
            form = form.child(recs);
        }
        if !self.editor_recs_error.is_empty() {
            form = form.child(
                div()
                    .text_color(rgb(ERROR))
                    .child(self.editor_recs_error.clone()),
            );
        }
        form.into_any()
    }
}

fn set_detail_inputs(inputs: &EditorInputs, details: &EntryDetails, cx: &mut Context<Workspace>) {
    inputs
        .notes
        .update(cx, |input, cx| input.set_value(details.notes.clone(), cx));
    let started = details.started_at.clone().unwrap_or_default();
    let completed = details.completed_at.clone().unwrap_or_default();
    for (field, value) in [
        (&inputs.started_year, started.year),
        (&inputs.started_month, started.month),
        (&inputs.started_day, started.day),
        (&inputs.completed_year, completed.year),
        (&inputs.completed_month, completed.month),
        (&inputs.completed_day, completed.day),
    ] {
        field.update(cx, |input, cx| input.set_value(optional_number(value), cx));
    }
}

fn input_field(label: &str, input: Entity<TextInput>, hint: Option<String>) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(14.))
                .child(format!("{label} {}", hint.unwrap_or_default())),
        )
        .child(input)
        .into_any()
}

fn date_inputs(
    id: &str,
    year: &Entity<TextInput>,
    month: &Entity<TextInput>,
    day: &Entity<TextInput>,
) -> AnyElement {
    div()
        .id(format!("{id}-date"))
        .flex()
        .gap(px(7.))
        .child(input_field("Year", year.clone(), None))
        .child(input_field("Month", month.clone(), None))
        .child(input_field("Day", day.clone(), None))
        .into_any()
}

fn score_unit(format: &str) -> &'static str {
    match format {
        "POINT_3" => "(smileys)",
        "POINT_5" => "(1–5)",
        "POINT_10" | "POINT_10_DECIMAL" => "(0–10)",
        _ => "(0–100)",
    }
}

fn optional_score(value: Option<f64>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

#[cfg(all(test, feature = "fixture-runtime"))]
pub(super) fn hold_editor_acknowledgement() -> tokio::sync::oneshot::Sender<()> {
    let (release, gate) = tokio::sync::oneshot::channel();
    *tests::SAVE_ACK_GATE.lock().unwrap() = Some(gate);
    release
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "fixture-runtime")]
    use super::super::fixture_server::{child_gate, fixture_cases};
    #[cfg(feature = "fixture-runtime")]
    use super::EditorState;
    use kurisu_core::models::{ListEntry, Media};

    use super::Workspace;
    use std::{path::Path, sync::Arc};

    use crate::screens::workspace_tests::fixture as editor_fixture;
    #[cfg(feature = "fixture-runtime")]
    use crate::screens::workspace_tests::{TestPlatform, database_fixture};

    fn total_entry(status: &str, progress: i64) -> ListEntry {
        ListEntry {
            id: Some(22),
            media_id: 71,
            progress,
            status: status.into(),
            repeat: 2,
            score: Some(70.0),
            media: Some(Media {
                id: 71,
                episodes: Some(12),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn replacement_accepts_explicit_same_score_without_resending_other_fields(
        tc: &mut gpui::TestAppContext,
    ) {
        use super::super::workspace_tests::settle;
        use serde_json::json;
        use std::time::{Duration, Instant};

        let (dir, runtime, db) = database_fixture();
        let user = kurisu_core::User {
            id: 7,
            score_format: Some("POINT_5".into()),
            ..Default::default()
        };
        db.replace_account("fixture", &user).unwrap();
        let mut entry = total_entry("CURRENT", 3);
        entry.id = Some(33);
        entry.repeat = 1;
        entry.score = Some(4.0);
        db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(&entry).unwrap();
        let mut base = entry.clone();
        base.id = Some(22);
        base.score = Some(70.0);
        db.0.lock().execute(
            "INSERT INTO pending_change (account_id,media_id,payload) VALUES (7,71,?1)",
            [json!({
                "media_id":71, "base":base, "score_format":"POINT_100",
                "patch":{"score":90.0, "progress":15, "repeat":2, "review_target":{"entry_id":33}},
                "error":"AniList replaced this entry while a change was waiting. Choose which version to keep.",
                "conflict":true, "revision":"score"
            }).to_string()]
        ).unwrap();
        let core = dir.open_core(&runtime);
        let (view, cx) = tc.add_window_view(|win, cx| {
            Workspace::new_with_session_restore(core.clone(), win, cx, false)
        });
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(user);
            w.offline = true;
            w.pending = runtime.block_on(core.get_pending_changes()).unwrap();
            assert!(w.pending[0].needs_score_correction);
            w.list.replace(vec![entry], 0);
            w.open_editor(71, win, cx);
            w.escape_active_modal(win, cx);
            assert!(w.editor.is_none() && w.active_writes == 0);
            w.open_editor(71, win, cx);
            w.read_editor_inputs(cx).unwrap();
            assert!(w.editor_basic_patch(w.editor.as_ref().unwrap()).is_empty());
            w.request_close(super::super::CloseIntent::Window, win, cx);
            assert!(w.close_ready && w.barrier_error.is_empty());
            w.resume_after_close(win, cx);
            w.editor_inputs
                .as_ref()
                .unwrap()
                .progress
                .update(cx, |field, cx| field.set_value("6", cx));
            w.read_editor_inputs(cx).unwrap();
            let patch = w.editor_basic_patch(w.editor.as_ref().unwrap());
            assert_eq!(
                (patch.progress, patch.repeat, patch.score),
                (Some(6), None, None)
            );
            w.dismiss_editor(cx);
            w.open_editor(71, win, cx);
            w.clear_editor_score(cx);
            w.read_editor_inputs(cx).unwrap();
            assert_eq!(
                w.editor_basic_patch(w.editor.as_ref().unwrap()).score,
                Some(0.0)
            );
            w.dismiss_editor(cx);
            w.open_editor(71, win, cx);
            w.cancel_reads("editor-recs");
        });
        cx.run_until_parked();
        let fourth = cx.debug_bounds("score-choice-4").unwrap().center();
        cx.simulate_click(fourth, gpui::Modifiers::default());
        view.update_in(cx, |w, win, cx| {
            let patch = w.editor_basic_patch(w.editor.as_ref().unwrap());
            assert_eq!(
                (patch.score, patch.repeat, patch.progress, patch.status),
                (Some(4.0), None, None, None)
            );
            w.save_editor(win, cx);
            assert_eq!(w.active_writes, 1);
        });
        let deadline = Instant::now() + Duration::from_secs(4);
        while view.read_with(cx, |w, _| w.active_writes > 0) {
            assert!(Instant::now() < deadline);
            settle(cx, &runtime);
        }
        view.read_with(cx, |w, _| {
            assert!(
                w.editor.is_none(),
                "{:?}",
                w.editor.as_ref().map(|editor| &editor.error)
            )
        });
        let pending = runtime.block_on(core.get_pending_changes()).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(!pending[0].needs_score_correction);
        assert_eq!(
            (pending[0].score, pending[0].repeat, pending[0].progress),
            (Some(4.0), Some(2), Some(15))
        );
        assert!(pending[0].needs_progress_correction);
        let revision = pending[0].revision.clone();
        view.update_in(cx, |w, win, cx| {
            w.pending = pending;
            w.open_editor(71, win, cx);
            w.cancel_reads("editor-recs");
            assert!(w.editor_basic_patch(w.editor.as_ref().unwrap()).is_empty());
        });
        for value in ["4", "3"] {
            view.update_in(cx, |w, win, cx| {
                use gpui::{EntityInputHandler, Focusable};
                w.editor_inputs
                    .as_ref()
                    .unwrap()
                    .progress
                    .update(cx, |input, cx| {
                        win.focus(&input.focus_handle(cx), cx);
                        input.replace_text_in_range(Some(0..1), value, win, cx);
                    });
            });
        }
        view.update_in(cx, |w, win, cx| {
            let patch = w.editor_basic_patch(w.editor.as_ref().unwrap());
            assert_eq!(
                (patch.progress, patch.repeat, patch.score, patch.status),
                (Some(3), None, None, None)
            );
            w.save_editor(win, cx);
            assert_eq!(w.active_writes, 1);
        });
        while view.read_with(cx, |w, _| w.active_writes > 0) {
            assert!(Instant::now() < deadline);
            settle(cx, &runtime);
        }
        let corrected = runtime.block_on(core.get_pending_changes()).unwrap();
        assert_eq!(corrected.len(), 1);
        let change = &corrected[0];
        assert!(change.conflict && !change.needs_progress_correction);
        assert_ne!(change.revision, revision);
        assert_eq!(
            (change.progress, change.repeat, change.score),
            (Some(3), Some(2), Some(4.0))
        );
    }

    #[gpui::test]
    fn search_totals_reach_completed_before_save(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = editor_fixture();
        let (view, cx) = cx.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        view.update_in(cx, |w, window, cx| {
            for (old, found) in [(None, 12), (Some(12), 13)] {
                let mut entry = total_entry("CURRENT", 3);
                entry.media.as_mut().unwrap().episodes = old;
                w.list.replace(vec![entry], 0);
                w.route = super::Route::Search;
                let mut media = Media {
                    id: 71,
                    episodes: Some(found),
                    ..Default::default()
                };
                w.apply_catalog_totals(std::slice::from_ref(&media), window, cx);
                w.navigate(super::Route::MyList, window, cx);
                w.open_editor(71, window, cx);
                w.choose_editor_status("COMPLETED", cx);
                let input = w.editor_inputs.as_ref().unwrap().progress.clone();
                assert_eq!(input.read(cx).value(), found.to_string());
                media.episodes = Some(found + 1);
                w.apply_catalog_totals(std::slice::from_ref(&media), window, cx);
                assert_eq!(input.read(cx).value(), (found + 1).to_string());
                media.episodes = None;
                w.apply_catalog_totals(&[media], window, cx);
                assert_eq!(w.editor.as_ref().unwrap().total(), None);
                assert_eq!(input.read(cx).value(), "3");
                assert_eq!(w.active_writes, 0);
                w.dismiss_editor(cx);
            }
        });
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn seasonal_totals_reproject_queued_completion_and_refresh_open_editor(
        tc: &mut gpui::TestAppContext,
    ) {
        catalog_total_case(tc, "season", "KURISU_SEASONAL_COMPLETION");
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn recommendation_and_relation_totals_refresh_loaded_and_queued_entries(
        tc: &mut gpui::TestAppContext,
    ) {
        fixture_cases(
            &[
                "editor",
                "detail",
                "relation",
                "retry",
                "editor-closed",
                "detail-left",
                "relation-left",
            ],
            |source, child| catalog_total_case(tc, source, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn leaving_catalog_after_cache_commit_refreshes_only_the_same_account(
        tc: &mut gpui::TestAppContext,
    ) {
        fixture_cases(
            &[
                "search-left",
                "season-left",
                "primary-left",
                "search-switched",
                "season-replaced",
            ],
            |source, child| catalog_total_case(tc, source, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn calendar_totals_refresh_completed_even_after_navigation(tc: &mut gpui::TestAppContext) {
        fixture_cases(
            &["calendar", "calendar-left", "calendar-switched"],
            |source, child| catalog_total_case(tc, source, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    fn catalog_total_case(tc: &mut gpui::TestAppContext, source: &str, child: &str) {
        use super::super::fixture_server::serve;
        use super::super::search::catalog_fixture;
        use super::super::workspace_tests::{accessible_button, click_button, settle};
        use serde_json::json;
        use std::time::{Duration, Instant};

        if child_gate(child).is_none() {
            let mut retried = false;
            serve(
                std::thread::current().name().unwrap(),
                child,
                "KURISU_FIXTURE_GRAPHQL",
                |mut http, _| {
                    let request = http.json();
                    let query = request["query"].as_str().unwrap();
                    let mut unknown = catalog_fixture(73, "Unannounced", 12);
                    unknown["episodes"] = json!(null);
                    let media = [
                        catalog_fixture(71, "Series", 13),
                        catalog_fixture(72, "Another", 14),
                        unknown,
                        catalog_fixture(74, "Announced", 13),
                    ];
                    let data = if query.contains("airingSchedules") {
                        let at = request["variables"]["startExclusive"].as_i64().unwrap() + 1;
                        let rows = media
                            .into_iter()
                            .map(|mut item| {
                                item["isAdult"] = json!(false);
                                json!({"media":item,"airingAt":at,"episode":4})
                            })
                            .collect::<Vec<_>>();
                        json!({"Page":{"airingSchedules":rows,"pageInfo":{"currentPage":1,"hasNextPage":false}}})
                    } else if !request["variables"]["season"].is_null()
                        || !request["variables"]["search"].is_null()
                    {
                        json!({"Page":{"media":media,"pageInfo":{"currentPage":1,"hasNextPage":false}}})
                    } else if query.contains("recommendations(") {
                        let recs = if request["variables"]["mediaId"] != 70
                            || source.starts_with("relation")
                        {
                            json!([])
                        } else if source == "retry" && !std::mem::replace(&mut retried, true) {
                            json!(null)
                        } else {
                            json!(
                                media
                                    .into_iter()
                                    .map(|m| json!({"mediaRecommendation":m}))
                                    .collect::<Vec<_>>()
                            )
                        };
                        json!({"Page":{"recommendations":recs}})
                    } else if query.contains("relations") {
                        let mut detail = if source == "primary-left" {
                            media[0].clone()
                        } else {
                            catalog_fixture(70, "Source", 12)
                        };
                        for key in ["bannerImage", "genres", "duration", "source", "studios"] {
                            detail[key] = json!(null);
                        }
                        let edges = if source.starts_with("relation") || source == "primary-left" {
                            media
                                .into_iter()
                                .filter(|m| m["id"] != detail["id"])
                                .map(|mut m| {
                                    m["type"] = json!("ANIME");
                                    json!({"relationType":"SEQUEL","node":m})
                                })
                                .collect::<Vec<_>>()
                        } else {
                            vec![]
                        };
                        detail["relations"] = json!({"edges":edges});
                        detail["characters"] = json!({"edges":[]});
                        detail["staff"] = json!({"edges":[]});
                        json!({"Media":detail})
                    } else {
                        return;
                    };
                    http.reply_json(200, json!({"data":data})).unwrap();
                },
            );
            return;
        }
        let changed_session = matches!(
            source,
            "search-switched" | "season-replaced" | "calendar-switched"
        );
        let newer_total = matches!(source, "search-left" | "calendar-left");
        let (dir, runtime, db) = database_fixture();
        let user = kurisu_core::User {
            id: 7,
            offline: true,
            score_format: Some("POINT_100".into()),
            ..Default::default()
        };
        db.replace_account("fixture", &user).unwrap();
        let make_entry = |id, episodes| {
            let mut entry = total_entry("CURRENT", 3);
            entry.id = Some(id + 100);
            entry.media_id = id;
            let media = entry.media.as_mut().unwrap();
            media.id = id;
            media.episodes = episodes;
            entry
        };
        let entries = vec![
            total_entry("COMPLETED", 12),
            make_entry(72, Some(12)),
            make_entry(73, Some(12)),
            make_entry(74, None),
            make_entry(70, Some(12)),
        ];
        for entry in &entries {
            db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
            db.upsert_entry(entry).unwrap();
        }
        db.0.lock()
            .execute(
                "INSERT INTO pending_change (account_id,media_id,payload) VALUES (7,71,?1)",
                [json!({
                    "media_id":71, "base":total_entry("CURRENT", 3),
                    "patch":{"status":"COMPLETED","progress":12,"explicit_completion":{}},
                    "error":"offline", "conflict":false
                })
                .to_string()],
            )
            .unwrap();
        let core = dir.open_core(&runtime);
        let (view, cx) =
            tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(user);
            w.offline = true;
            w.list.replace(entries, 0);
            match source {
                "search-left" | "search-switched" => {
                    w.route = super::Route::Search;
                    w.search.resume = Some(("Series".into(), false));
                    w.enter_search(win, cx);
                }
                "calendar" | "calendar-left" | "calendar-switched" => {
                    w.route = super::Route::Calendar;
                    w.enter_calendar(win, cx);
                }
                "season" | "season-left" | "season-replaced" => {
                    w.route = super::Route::Seasons;
                    w.enter_seasons(win, cx);
                }
                "editor" | "editor-closed" => {
                    w.route = super::Route::MyList;
                    w.open_editor(70, win, cx);
                }
                _ => {
                    let id = if source == "primary-left" { 71 } else { 70 };
                    w.route = super::Route::Anime(id);
                    w.load_detail(id, win, cx);
                }
            }
            if source.ends_with("-left") || source == "editor-closed" || changed_session {
                let group = match source {
                    "editor-closed" => "editor-recs",
                    "search-left" | "search-switched" => "search",
                    "season-left" | "season-replaced" => "seasons",
                    "calendar-left" | "calendar-switched" => "calendar",
                    _ => "detail",
                };
                let deadline = Instant::now() + Duration::from_secs(4);
                while !w.read_aborts[group].iter().all(|job| job.is_finished()) {
                    assert!(Instant::now() < deadline);
                    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
                }
                assert_eq!(db.get_media(71).unwrap().unwrap().episodes, Some(13));
                if matches!(source, "search-switched" | "calendar-switched") {
                    w.profile.as_mut().unwrap().id = 8;
                } else if source == "season-replaced" {
                    w.generation += 1;
                }
                if newer_total {
                    let newer = make_entry(72, Some(16));
                    db.upsert_media(newer.media.as_ref().unwrap()).unwrap();
                    w.list.apply_one(newer, 0);
                }
                if w.editor.is_some() {
                    w.dismiss_editor(cx);
                } else {
                    w.navigate(super::Route::MyList, win, cx);
                }
            }
            if !changed_session && !matches!(source, "editor" | "retry") {
                w.open_editor(71, win, cx);
                w.cancel_reads("editor-recs");
                assert_eq!(
                    w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                    "12"
                );
            }
        });
        let wait = |cx: &mut gpui::VisualTestContext| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while view.read_with(cx, |w, _| {
                w.seasons.loading
                    || w.calendar.loading
                    || w.list_read.is_some()
                    || w.route == super::Route::Anime(70)
                        && (w.detail.loading || w.detail.recommendations_loading)
                    || source == "editor" && w.editor_recs.is_empty()
            }) {
                assert!(Instant::now() < deadline);
                settle(cx, &runtime);
            }
        };
        cx.run_until_parked();
        if newer_total {
            view.read_with(cx, |w, _| {
                assert_eq!(
                    w.list.entry(72).unwrap().media.as_ref().unwrap().episodes,
                    Some(16)
                );
                if source == "search-left" {
                    assert!(w.search.results.is_empty() && w.search.resume.is_some());
                } else {
                    assert!(w.calendar.items.is_empty());
                }
            });
        }
        settle(cx, &runtime);
        wait(cx);
        if changed_session {
            view.read_with(cx, |w, _| {
                assert_eq!(
                    w.list.entry(71).unwrap().media.as_ref().unwrap().episodes,
                    Some(12)
                );
                assert_eq!(w.list_request, 0);
                assert!(w.list.error.is_empty());
            });
            return;
        }
        if source == "retry" {
            cx.simulate_accessibility_activation();
            let retry = accessible_button(cx, "Retry recommendations");
            click_button(cx, retry);
            wait(cx);
        }
        view.update_in(cx, |w, win, cx| {
            assert!(w.seasons.error.is_empty(), "{}", w.seasons.error);
            assert!(w.calendar.error.is_empty(), "{}", w.calendar.error);
            if source.starts_with("calendar") {
                assert_eq!(w.calendar.loaded_once, source == "calendar");
            }
            assert!(w.list.error.is_empty(), "{}", w.list.error);
            let entry = w.list.entry(71).unwrap();
            assert_eq!(entry.status, "COMPLETED");
            assert_eq!(entry.media.as_ref().unwrap().episodes, Some(13));
            assert_eq!(entry.progress, 13);
            assert_eq!(db.get_entry(71).unwrap().unwrap().progress, 13);
            if !matches!(source, "editor" | "retry") {
                assert_eq!(
                    w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                    "13"
                );
            }
            if w.editor.is_some() {
                w.dismiss_editor(cx);
            }
            w.route = super::Route::MyList;
            let another = if newer_total {
                (72, Some(16), "16")
            } else {
                (72, Some(14), "14")
            };
            for (id, total, expected) in [another, (73, None, "3"), (74, Some(13), "13")] {
                w.open_editor(id, win, cx);
                w.cancel_reads("editor-recs");
                assert_eq!(w.editor.as_ref().unwrap().total(), total);
                w.choose_editor_status("COMPLETED", cx);
                assert_eq!(
                    w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                    expected
                );
                w.dismiss_editor(cx);
            }
        });
    }

    #[gpui::test]
    fn editor_title_preserves_dirty_invalid_and_recovered_drafts(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = editor_fixture();
        let (view, cx) = cx.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        view.update_in(cx, |w, window, cx| {
            let user = kurisu_core::User {
                id: 7,
                offline: true,
                ..Default::default()
            };
            w.set_profile(Some(user.clone()), window, cx);
            for route in [super::Route::Anime(71), super::Route::MyList] {
                w.route = route.clone();
                w.list.replace(vec![total_entry("CURRENT", 3)], 0);
                w.open_editor(71, window, cx);
                let input = w.editor_inputs.as_ref().unwrap().progress.clone();
                for raw in ["5", "oops"] {
                    input.update(cx, |field, cx| field.set_value(raw, cx));
                    w.open_editor_detail(71, window, cx);
                    assert_eq!(w.route, route);
                    assert_eq!(
                        w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                        raw
                    );
                }
                w.set_profile(None, window, cx);
                w.set_profile(Some(user.clone()), window, cx);
                w.open_editor_detail(71, window, cx);
                assert_eq!(
                    w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                    "oops"
                );
                assert_eq!(w.route, route);
                w.dismiss_editor(cx);
            }
            for action in ["title", "escape", "close"] {
                w.route = super::Route::MyList;
                w.list.replace(vec![total_entry("CURRENT", 3)], 0);
                w.open_editor(71, window, cx);
                let input = w.editor_inputs.as_ref().unwrap().progress.clone();
                input.update(cx, |field, cx| field.set_value("5", cx));
                w.open_editor_detail(71, window, cx);
                let editor = w.editor.as_ref().unwrap();
                assert!(editor.show_discard_hint && editor.error.is_empty());
                input.update(cx, |field, cx| field.set_value("3", cx));
                match action {
                    "title" => {
                        w.open_editor_detail(71, window, cx);
                        assert!(w.editor.is_none());
                        assert_eq!(w.route, super::Route::Anime(71));
                    }
                    "escape" => {
                        w.escape_active_modal(window, cx);
                        assert!(w.editor.is_none());
                    }
                    _ => {
                        w.request_close(super::super::CloseIntent::Window, window, cx);
                        assert!(w.close_ready && w.barrier_error.is_empty());
                    }
                }
                assert_eq!(w.active_writes, 0);
            }
        });
    }

    fn click(target_node: gpui::accesskit::NodeId) -> gpui::accesskit::ActionRequest {
        gpui::accesskit::ActionRequest {
            action: gpui::AccessibleAction::Click,
            target_tree: gpui::accesskit::TreeId::ROOT,
            target_node,
            data: None,
        }
    }

    #[gpui::test]
    fn queued_editor_actions_cannot_save_or_discard_a_reopened_draft(
        tc: &mut gpui::TestAppContext,
    ) {
        let (core, _runtime, _dir) = editor_fixture();
        let (view, cx) =
            tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                ..Default::default()
            });
            w.list.replace(vec![total_entry("CURRENT", 3)], 0);
            w.open_editor(71, win, cx);
        });
        cx.simulate_accessibility_activation();
        let actions = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            let tree = cx.take_accessibility_tree_update().unwrap();
            ["Save", "Cancel"].map(|label| {
                tree.nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .unwrap()
                    .0
            })
        };
        let mut previous = actions(cx);
        for (index, stale) in [(0, true), (1, true), (1, false), (0, false)] {
            view.update_in(cx, |w, win, cx| {
                w.dismiss_editor(cx);
                w.open_editor(71, win, cx);
                w.editor_inputs
                    .as_ref()
                    .unwrap()
                    .progress
                    .update(cx, |field, cx| field.set_value("4", cx));
            });
            let current = actions(cx);
            cx.simulate_accessibility_action(click(if stale {
                previous[index]
            } else {
                current[index]
            }));
            view.read_with(cx, |w, cx| {
                assert_eq!(w.active_writes, usize::from(!stale && index == 0));
                assert_eq!(w.editor.is_some(), stale || index == 0);
                if stale {
                    assert_eq!(
                        w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                        "4"
                    );
                }
            });
            previous = current;
        }
    }

    #[gpui::test]
    fn queued_remove_clicks_require_a_fresh_confirmation(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = editor_fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                ..Default::default()
            });
            w.list.replace(vec![total_entry("CURRENT", 3)], 0);
            w.open_editor(71, win, cx);
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let node = |cx: &mut gpui::VisualTestContext, label: &str| {
            cx.take_accessibility_tree_update()
                .unwrap()
                .nodes
                .into_iter()
                .find(|(_, n)| n.label() == Some(label))
                .unwrap()
                .0
        };
        let remove = node(cx, "Remove from list");
        cx.queue_accessibility_action(click(remove));
        cx.queue_accessibility_action(click(remove));
        cx.run_until_parked();
        view.read_with(cx, |w, _| {
            assert!(w.editor.as_ref().unwrap().confirming_delete);
            assert_eq!(w.active_writes, 0);
        });
        let confirm = node(cx, "Confirm remove");
        assert_ne!(remove, confirm);
        cx.simulate_accessibility_action(click(confirm));
        view.read_with(cx, |w, _| {
            assert_eq!(w.active_writes, 1);
            assert!(w.progress.deleting(w.generation, 71));
        });
    }

    #[gpui::test]
    fn accessibility_adds_recommendations_clipped_on_either_edge(cx: &mut gpui::TestAppContext) {
        use gpui::{point, px, size};
        let (core, _runtime, _dir) = editor_fixture();
        let (view, cx) =
            cx.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        cx.simulate_resize(size(px(1100.), px(1200.)));
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                ..Default::default()
            });
            w.list.replace(vec![total_entry("CURRENT", 3)], 0);
            w.open_editor(71, win, cx);
            w.editor_recs = (1..=8)
                .map(|id| Media {
                    id,
                    title_english: Some(format!("Rec {id}")),
                    ..Default::default()
                })
                .collect();
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let strip = cx.debug_bounds("editor-recommendations").unwrap();
        for id in [5, 1] {
            if id == 1 {
                cx.simulate_event(gpui::ScrollEvent {
                    position: strip.center(),
                    delta: gpui::ScrollDelta::Pixels(point(px(-70.), px(0.))),
                    ..Default::default()
                });
                cx.run_until_parked();
            }
            let card = cx
                .debug_bounds(if id == 1 {
                    "editor-rec-1"
                } else {
                    "editor-rec-5"
                })
                .unwrap();
            assert!(card.left() < strip.right() && card.right() > strip.left());
            assert!(
                card.center().x < strip.left() || card.center().x > strip.right(),
                "{card:?} / {strip:?}"
            );
            let tree = cx.take_accessibility_tree_update().unwrap();
            let target = tree
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.label()
                        .is_some_and(|label| label.starts_with(&format!("Rec {id} ")))
                        && !n.is_disabled()
                })
                .unwrap()
                .0;
            cx.simulate_accessibility_action(click(target));
            view.read_with(cx, |w, _| assert!(w.editor_adding.contains(&id)));
        }
    }

    #[gpui::test]
    fn explicit_completion_fills_blank_progress_when_total_arrives(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = editor_fixture();
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        workspace.update_in(cx, |w, window, cx| {
            for progress in [5, 12] {
                let after = total_entry("CURRENT", progress);
                let mut before = after.clone();
                before.media.as_mut().unwrap().episodes = None;
                w.list.replace(vec![before], 0);
                w.open_editor(71, window, cx);
                let input = w.editor_inputs.as_ref().unwrap().progress.clone();
                input.update(cx, |input, cx| input.set_value("", cx));
                w.choose_editor_status("COMPLETED", cx);
                assert_eq!(input.read(cx).value(), "");

                w.list.apply_one(after, 0);
                w.reconcile_open_entries(Some(&[71]), cx);
                assert_eq!(input.read(cx).value(), "12");
                let editor = w.editor.as_ref().unwrap();
                assert_eq!((editor.status.as_str(), editor.progress), ("COMPLETED", 12));
                let patch = w.editor_basic_patch(editor);
                assert_eq!(patch.status.as_deref(), Some("COMPLETED"));
                assert_eq!(patch.progress, None);
                w.dismiss_editor(cx);
            }
        });
        cx.update(|window, _| window.remove_window());
    }

    #[gpui::test]
    fn status_choice_preserves_manual_progress_until_completing(cx: &mut gpui::TestAppContext) {
        use gpui::EntityInputHandler;

        let (core, _runtime, _dir) = editor_fixture();
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        workspace.update_in(cx, |w, window, cx| {
            w.list.replace(vec![total_entry("CURRENT", 11)], 0);
            w.open_editor(71, window, cx);
            let progress = w.editor_inputs.as_ref().unwrap().progress.clone();
            progress.update(cx, |input, cx| {
                window.focus(&gpui::Focusable::focus_handle(input, cx), cx);
                input.replace_text_in_range(Some(0..2), "-", window, cx)
            });
            w.choose_editor_status("PAUSED", cx);
            assert_eq!(progress.read(cx).value(), "-");
            assert_eq!(
                w.read_editor_inputs(cx).unwrap_err(),
                "Enter a valid episode progress."
            );
            w.choose_editor_status("COMPLETED", cx);
            assert_eq!(progress.read(cx).value(), "12");
            let patch = w.editor_basic_patch(w.editor.as_ref().unwrap());
            assert_eq!(patch.status.as_deref(), Some("COMPLETED"));
            assert_eq!(patch.progress, None);
        });
        cx.update(|window, _| window.remove_window());
    }

    #[gpui::test]
    fn keyboard_status_movement_restores_progress_after_completed(cx: &mut gpui::TestAppContext) {
        let (core, _runtime, _dir) = editor_fixture();
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        workspace.update_in(cx, |w, window, cx| {
            w.list.replace(vec![total_entry("CURRENT", 3)], 0);
            w.open_editor(71, window, cx);
            window.focus(&w.editor_status_focus, cx);
        });
        cx.update(|window, app| window.draw(app).clear(app));
        cx.simulate_keystrokes("down down");
        workspace.read_with(cx, |w, cx| {
            let editor = w.editor.as_ref().unwrap();
            assert_eq!((editor.status.as_str(), editor.progress), ("COMPLETED", 12));
            assert_eq!(
                w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                "12"
            );
        });
        cx.simulate_keystrokes("down");
        workspace.update_in(cx, |w, _, cx| {
            w.read_editor_inputs(cx).unwrap();
            let editor = w.editor.as_ref().unwrap();
            let patch = w.editor_basic_patch(editor);
            assert_eq!((editor.status.as_str(), editor.progress), ("PAUSED", 3));
            assert_eq!(patch.status.as_deref(), Some("PAUSED"));
            assert_eq!(patch.progress, None);
        });
        cx.update(|window, _| window.remove_window());
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn stale_progress_review_retains_draft_and_saves_again(cx: &mut gpui::TestAppContext) {
        const CHILD: &str = "KURISU_EDITOR_PROGRESS_REVIEW_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "screens::editor::tests::stale_progress_review_retains_draft_and_saves_again",
                    "--exact",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("KURISU_FIXTURE_GRAPHQL", "http://127.0.0.1:9/graphql")
                .status()
                .unwrap();
            assert!(result.success());
            return;
        }
        let (dir, runtime, db) = database_fixture();
        let user = kurisu_core::User {
            id: 7,
            score_format: Some("POINT_100".into()),
            ..Default::default()
        };
        db.replace_account("synthetic-token", &user).unwrap();
        let first = total_entry("CURRENT", 5);
        db.upsert_media(first.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(&first).unwrap();
        let core = dir.open_core(&runtime);
        let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
        for _ in 0..32 {
            runtime
                .block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1)).await });
            cx.run_until_parked();
        }
        workspace.update_in(cx, |w, window, cx| {
            w.profile = Some(user);
            w.list.replace(vec![first.clone()], 0);
            w.open_editor(71, window, cx);
            w.editor_inputs
                .as_ref()
                .unwrap()
                .score
                .update(cx, |input, cx| input.set_value("80", cx));
        });
        db.upsert_entry(&ListEntry {
            progress: 6,
            ..first
        })
        .unwrap();
        workspace.update_in(cx, |w, window, cx| w.save_editor(window, cx));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while workspace.read_with(cx, |w, _| w.editor.as_ref().unwrap().busy) {
            runtime
                .block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1)).await });
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
        }
        workspace.update_in(cx, |w, window, cx| {
            let editor = w.editor.as_ref().unwrap();
            assert_eq!(editor.saved_progress(), 5);
            assert_eq!(editor.review_progress, Some(6));
            assert_eq!(editor.basic_patch(true).score, Some(80.0));
            assert!(editor.error.contains("Progress changed from 5 to 6"));
            w.review_editor_progress(cx);
            let editor = w.editor.as_ref().unwrap();
            assert_eq!(editor.saved_progress(), 6);
            assert_eq!(editor.progress, 6);
            assert_eq!(editor.basic_patch(true).progress, None);
            assert_eq!(editor.basic_patch(true).score, Some(80.0));
            w.save_editor(window, cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while workspace.read_with(cx, |w, _| w.editor.is_some()) {
            runtime
                .block_on(async { tokio::time::sleep(std::time::Duration::from_millis(1)).await });
            cx.run_until_parked();
            assert!(std::time::Instant::now() < deadline);
        }
        let saved = db.get_entry(71).unwrap().unwrap();
        assert_eq!(saved.progress, 6);
        assert_eq!(saved.score, Some(80.0));
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(runtime);
    }

    #[gpui::test]
    fn removal_confirmation_timeout_respects_reopen_and_retry(cx: &mut gpui::TestAppContext) {
        for retry in [false, true] {
            check_removal_confirmation_timeout(cx, retry);
        }
    }

    fn check_removal_confirmation_timeout(cx: &mut gpui::TestAppContext, retry: bool) {
        use std::time::{Duration, Instant};
        let (core, runtime, _dir) = editor_fixture();
        if retry {
            let db = kurisu_core::Db::open(&_dir.0.join("kurisu.db")).unwrap();
            db.upsert_entry(&ListEntry {
                media_id: 71,
                progress: 3,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        }
        let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
        for _ in 0..16 {
            cx.run_until_parked();
            runtime.block_on(async { tokio::task::yield_now().await });
        }
        workspace.update_in(cx, |w, window, cx| {
            w.list.replace(
                vec![ListEntry {
                    media_id: 71,
                    progress: 3,
                    status: "CURRENT".into(),
                    ..Default::default()
                }],
                0,
            );
            w.open_editor(71, window, cx);
            w.delete_editor(window, cx);
            assert!(w.editor.as_ref().unwrap().confirming_delete);
        });
        cx.run_until_parked();
        if retry {
            workspace.update_in(cx, |w, window, cx| {
                w.delete_editor(window, cx);
                assert!(w.editor.as_ref().unwrap().busy);
            });
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                runtime.block_on(async { tokio::task::yield_now().await });
                cx.run_until_parked();
                if workspace.read_with(cx, |w, _| !w.editor.as_ref().unwrap().busy) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Removal must finish before retrying"
                );
            }
            workspace.read_with(cx, |w, _| {
                assert_eq!(w.editor.as_ref().unwrap().error, "not authenticated");
                assert!(!w.editor.as_ref().unwrap().confirming_delete);
                assert_eq!(w.active_writes, 0);
                assert_eq!(w.list.entry(71).unwrap().progress, 3);
            });
        }
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        workspace.update_in(cx, |w, window, cx| {
            if !retry {
                w.close_editor(cx);
                w.open_editor(71, window, cx);
            }
            w.delete_editor(window, cx);
            assert!(w.editor.as_ref().unwrap().confirming_delete);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(1100));
        cx.run_until_parked();
        workspace.read_with(cx, |w, _| {
            assert!(
                w.editor.as_ref().unwrap().confirming_delete,
                "An old timeout must not expire the current confirmation after 1.1 seconds"
            );
        });
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        workspace.read_with(cx, |w, _| {
            assert!(
                !w.editor.as_ref().unwrap().confirming_delete,
                "The current confirmation must expire after its own four-second window"
            );
            assert!(!w.editor.as_ref().unwrap().busy);
            assert_eq!(w.list.entry(71).unwrap().progress, 3);
        });
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(runtime);
    }
    #[cfg(feature = "fixture-runtime")]
    #[test]
    fn editor_patch_preserves_core_completion_contract() {
        use serde_json::json;
        const CHILD: &str = "KURISU_EDITOR_COMPLETION_CHILD";
        if child_gate(CHILD).is_none() {
            let mut mutations = Vec::new();
            let mut statuses = ["REPEATING"; 7].into_iter().chain(["PAUSED"]);
            run_graphql_fixture(
                CHILD,
                "screens::editor::tests::editor_patch_preserves_core_completion_contract",
                |request| {
                    let query = request["query"].as_str().unwrap();
                    if query.contains("Viewer") {
                        return json!({"Viewer":{"id":47,"name":"Fixture","mediaListOptions":{"scoreFormat":"POINT_100"}}});
                    }
                    if query.contains("mediaListEntry") {
                        return json!({"Media":{"id":71,"episodes":12,"mediaListEntry":{
                            "id":22,"mediaId":71,"status":"REPEATING","progress":11,
                            "repeat":2,"score":70.0,"updatedAt":100
                        }}});
                    }
                    assert!(query.contains("SaveMediaListEntry"));
                    let before_status = statuses.next().unwrap();
                    let variables = &request["variables"];
                    mutations.push(variables.clone());
                    json!({"SaveMediaListEntry":{
                        "id":22, "mediaId":71, "status":variables.get("status").cloned().unwrap_or(json!(before_status)),
                        "progress":variables.get("progress").cloned().unwrap_or(json!(12)),
                        "repeat":variables.get("repeat").cloned().unwrap_or(json!(2)),
                        "score":variables.get("score").cloned().unwrap_or(json!(70.0)),
                        "updatedAt":100
                    }})
                },
            );
            assert_eq!(
                mutations,
                vec![
                    json!({"id":22,"progress":12,"scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"status":"COMPLETED","repeat":3,"scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"status":"REPEATING","scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"status":"PAUSED","scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"status":"COMPLETED","repeat":5,"scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"scoreFormat":"POINT_100"}),
                    json!({"id":22,"progress":12,"status":"COMPLETED","repeat":3,"scoreFormat":"POINT_100"}),
                    json!({"id":22,"score":80.0,"scoreFormat":"POINT_100"}),
                ]
            );
            return;
        }
        let (dir, runtime, db) = database_fixture();
        db.replace_account(
            "synthetic-token",
            &kurisu_core::models::User {
                id: 47,
                name: "Fixture".into(),
                score_format: Some("POINT_100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let core = kurisu_core::Core::from_db(
            db,
            dir.0.clone(),
            runtime.handle().clone(),
            Arc::new(TestPlatform),
        );
        let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
        for (index, (requested, chosen, repeat, expected_status, expected_repeat)) in [
            (13, None, None, "REPEATING", 2),
            (12, None, None, "COMPLETED", 3),
            (12, Some("REPEATING"), None, "REPEATING", 2),
            (12, Some("PAUSED"), None, "PAUSED", 2),
            (12, None, Some(5), "COMPLETED", 5),
            (13, None, None, "REPEATING", 2),
            (13, Some("COMPLETED"), None, "COMPLETED", 3),
            (12, None, None, "PAUSED", 2),
        ]
        .into_iter()
        .enumerate()
        {
            let score_only = index == 7;
            let entry = total_entry(
                if score_only { "PAUSED" } else { "REPEATING" },
                if score_only { 12 } else { 11 },
            );
            db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
            db.upsert_entry(&entry).unwrap();
            let mut editor = EditorState::new(entry);
            if index == 5 {
                editor.set_progress(12);
            }
            editor.set_progress(requested);
            if let Some(status) = chosen {
                editor.choose_status(status);
            }
            if let Some(repeat) = repeat {
                editor.repeat = repeat;
            }
            if score_only {
                editor.set_score(Some(80.0), Some("POINT_100"));
            }
            let patch = editor.basic_patch(true);
            let saved = runtime
                .block_on(core.update_editor_entry(
                    71,
                    kurisu_core::EntryEditTarget {
                        account_id: Some(47),
                        identity: editor.saved_identity(),
                    },
                    patch.status,
                    patch.progress,
                    patch.score,
                    patch.repeat,
                    editor.saved_progress(),
                    Some("POINT_100".into()),
                ))
                .unwrap();
            assert_eq!(
                (saved.status.as_str(), saved.progress, saved.repeat),
                (expected_status, 12, expected_repeat)
            );
            let persisted = db.get_entry(71).unwrap().unwrap();
            assert_eq!(
                (
                    persisted.status.as_str(),
                    persisted.progress,
                    persisted.repeat
                ),
                (expected_status, 12, expected_repeat)
            );
            assert_eq!(persisted.score, Some(if score_only { 80.0 } else { 70.0 }));
        }
    }

    #[cfg(feature = "fixture-runtime")]
    pub(super) static SAVE_ACK_GATE: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>> =
        std::sync::Mutex::new(None);
    #[cfg(feature = "fixture-runtime")]
    pub(super) static SAVE_ACK_WAITING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn save_acknowledgements_preserve_pending_edits(cx: &mut gpui::TestAppContext) {
        use SaveAckCase::*;
        fixture_cases(
            &[
                DetailsExpiry,
                DetailsFailure,
                DetailsOrdinaryExpiry,
                DetailsReplacement,
                BasicExpiry,
                CombinedExpiry,
                BasicReplacement,
                BasicFailure,
                BasicCompletion,
                BasicGenerationChange,
                BasicFormatChange,
                BasicFormatEdit,
                BasicFormatInput,
            ],
            |case, child| save_ack_retry(cx, case, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    #[derive(Clone, Copy, Debug)]
    enum SaveAckCase {
        DetailsExpiry,
        DetailsFailure,
        DetailsOrdinaryExpiry,
        DetailsReplacement,
        BasicExpiry,
        CombinedExpiry,
        BasicReplacement,
        BasicFailure,
        BasicCompletion,
        BasicGenerationChange,
        BasicFormatChange,
        BasicFormatEdit,
        BasicFormatInput,
    }

    #[cfg(feature = "fixture-runtime")]
    fn save_ack_retry(cx: &mut gpui::TestAppContext, scenario: SaveAckCase, child: &str) {
        use serde_json::json;
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        let name = format!("{scenario:?}");
        let format_change = matches!(
            scenario,
            SaveAckCase::BasicFormatChange
                | SaveAckCase::BasicFormatEdit
                | SaveAckCase::BasicFormatInput
        );
        let format_edit = matches!(
            scenario,
            SaveAckCase::BasicFormatEdit | SaveAckCase::BasicFormatInput
        );
        let expire = !matches!(
            scenario,
            SaveAckCase::DetailsFailure
                | SaveAckCase::BasicCompletion
                | SaveAckCase::BasicGenerationChange
        );
        let gate = !matches!(scenario, SaveAckCase::DetailsOrdinaryExpiry);
        let replacement = matches!(
            scenario,
            SaveAckCase::DetailsReplacement | SaveAckCase::BasicReplacement
        );
        let accepted_basic = matches!(
            scenario,
            SaveAckCase::BasicExpiry
                | SaveAckCase::CombinedExpiry
                | SaveAckCase::BasicReplacement
                | SaveAckCase::BasicCompletion
                | SaveAckCase::BasicGenerationChange
                | SaveAckCase::BasicFormatChange
                | SaveAckCase::BasicFormatEdit
                | SaveAckCase::BasicFormatInput
        );
        let with_details = !matches!(
            scenario,
            SaveAckCase::BasicExpiry
                | SaveAckCase::BasicReplacement
                | SaveAckCase::BasicFailure
                | SaveAckCase::BasicCompletion
                | SaveAckCase::BasicGenerationChange
                | SaveAckCase::BasicFormatChange
                | SaveAckCase::BasicFormatEdit
                | SaveAckCase::BasicFormatInput
        );
        if child_gate(child).is_none() {
            let mut remote_note = "remote v0".to_owned();
            let mut note_writes = 0;
            let mut first_failure = false;
            let mut score = 70.0;
            let mut score_writes = 0;
            let mut format = "POINT_100";
            let mut trace = Vec::new();
            run_graphql_response_fixture(
                child,
                "screens::editor::tests::save_acknowledgements_preserve_pending_edits",
                |request| {
                    let q = request["query"].as_str().unwrap();
                    let v = &request["variables"];
                    let entry = json!({"id":22,"mediaId":71,"status":"CURRENT","progress":3,"repeat":0,"score":score,"updatedAt":100,"media":null});
                    let detail = |note: &str| json!({"id":22,"mediaId":71,"notes":note,"startedAt":null,"completedAt":null,"customLists":{}});
                    let data = if q.contains("SaveMediaListEntry") && v.get("notes").is_some() {
                        note_writes += 1;
                        remote_note = v["notes"].as_str().unwrap().to_owned();
                        trace.push(format!("notes mutation {note_writes}: {remote_note}"));
                        json!({"SaveMediaListEntry":detail(&remote_note)})
                    } else if q.contains("mediaListEntry") && q.contains("notes") {
                        trace.push(format!("details read: {remote_note}"));
                        json!({"Media":{"mediaListEntry":detail(&remote_note)},"Viewer":{"mediaListOptions":{"animeList":{"customLists":[]}}}})
                    } else if q.contains("mediaListEntry") {
                        trace.push("basic entry read".to_owned());
                        json!({"Media":{"id":71,"mediaListEntry":entry}})
                    } else if q.contains("Viewer") {
                        if expire && !first_failure && !accepted_basic && note_writes == 1 {
                            first_failure = true;
                            remote_note = "remote v2".to_owned();
                            trace.push(format!(
                                "viewer 401, external score={score}, note={remote_note}"
                            ));
                            return (
                                401,
                                json!({"errors":[{"message":"Invalid token","status":401}]}),
                            );
                        }
                        trace.push(format!("viewer format={format}"));
                        json!({"Viewer":{"id":47,"name":"Controlled","mediaListOptions":{"scoreFormat":format}}})
                    } else if q.contains("MediaListCollection") {
                        if format_change && score_writes == 1 && format == "POINT_100" {
                            format = "POINT_5";
                            score = 4.0;
                            trace.push("external format=POINT_5, score=4".to_owned());
                        }
                        trace.push("list snapshot".to_owned());
                        json!({"MediaListCollection":{"user":{"id":47},"hasNextChunk":false,"lists":[{"entries":[entry]}]}})
                    } else if q.contains("statistics") && accepted_basic {
                        assert_eq!(score_writes, 1);
                        first_failure = true;
                        remote_note = "remote v2".to_owned();
                        if !format_change {
                            score = 90.0;
                        }
                        trace.push(format!(
                            "statistics 401, external score={score}, note=remote v2"
                        ));
                        return (
                            401,
                            json!({"errors":[{"message":"Invalid token","status":401}]}),
                        );
                    } else if q.contains("SaveMediaListEntry") {
                        if matches!(scenario, SaveAckCase::BasicFailure) && !first_failure {
                            first_failure = true;
                            score = 90.0;
                            trace.push("score mutation 401, external score becomes 90".to_owned());
                            return (
                                401,
                                json!({"errors":[{"message":"Invalid token","status":401}]}),
                            );
                        }
                        if matches!(scenario, SaveAckCase::DetailsFailure) && !first_failure {
                            first_failure = true;
                            remote_note = "remote v2".to_owned();
                            trace.push(
                                "score mutation 400, external note becomes remote v2".to_owned(),
                            );
                            return (
                                400,
                                json!({"errors":[{"message":"Controlled basic failure","status":400}]}),
                            );
                        }
                        score_writes += 1;
                        score = v["score"].as_f64().unwrap();
                        let mut saved = entry;
                        saved["score"] = json!(score);
                        trace.push(format!("score mutation {score_writes} accepted: {score}"));
                        json!({"SaveMediaListEntry":saved})
                    } else if q.contains("recommendations") {
                        json!({"Page":{"recommendations":[]}})
                    } else {
                        panic!("Unmodeled request: {request}");
                    };
                    (200, json!({"data":data}))
                },
            );
            eprintln!(
                "SCENARIO {name}\n{}\nFINAL notes={remote_note:?}, accepted notes writes={note_writes}, score={score}, accepted score writes={score_writes}",
                trace.join("\n")
            );
            assert_eq!(
                note_writes,
                if !with_details {
                    0
                } else if replacement {
                    2
                } else {
                    1
                },
                "retry must send only unsaved notes"
            );
            assert_eq!(
                remote_note,
                if !with_details {
                    if accepted_basic && expire {
                        "remote v2"
                    } else {
                        "remote v0"
                    }
                } else if replacement {
                    "replacement draft"
                } else {
                    "remote v2"
                },
                "retry must preserve the newer note unless the user changed it"
            );
            if accepted_basic {
                assert_eq!(score_writes, if replacement || format_edit { 2 } else { 1 });
            }
            assert_eq!(
                score,
                if format_change {
                    if format_edit { 5.0 } else { 4.0 }
                } else if accepted_basic && expire && !replacement {
                    90.0
                } else {
                    80.0
                },
                "retry must send only unsaved basic changes"
            );
            return;
        }
        let (dir, runtime, db) = database_fixture();
        db.replace_account(
            "controlled-old-token",
            &kurisu_core::User {
                id: 47,
                name: "Controlled".into(),
                score_format: Some("POINT_100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let entry = ListEntry {
            repeat: 0,
            ..total_entry("CURRENT", 3)
        };
        db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(&entry).unwrap();
        let core = dir.open_core(&runtime);
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(core.clone(), window, cx));
        let wait = |cx: &mut gpui::VisualTestContext, condition: &dyn Fn(&Workspace) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
                cx.run_until_parked();
                if workspace.read_with(cx, |w, _| condition(w)) {
                    break;
                }
                assert!(Instant::now() < deadline, "Scenario {name} timed out");
            }
        };
        wait(cx, &|w| {
            w.profile.is_some()
                && w.preferences_loaded
                && w.list.loaded
                && w.list.synced_at.is_some()
                && !w.list.syncing
        });
        workspace.update_in(cx, |w, window, cx| {
            w.open_editor(71, window, cx);
            if with_details {
                w.load_editor_details(window, cx);
            }
        });
        if with_details {
            wait(cx, &|w| {
                w.editor.as_ref().is_some_and(|e| e.details.is_some())
            });
        }
        let release = if gate {
            let (tx, rx) = tokio::sync::oneshot::channel();
            *SAVE_ACK_GATE.lock().unwrap() = Some(rx);
            Some(tx)
        } else {
            None
        };
        workspace.update_in(cx, |w, window, cx| {
            if with_details {
                w.editor_inputs
                    .as_ref()
                    .unwrap()
                    .notes
                    .update(cx, |input, cx| input.set_value("draft v1", cx));
            }
            w.editor_inputs
                .as_ref()
                .unwrap()
                .score
                .update(cx, |input, cx| input.set_value("80", cx));
            w.save_editor(window, cx);
            assert_eq!(w.active_writes, 1);
        });
        if gate {
            wait(cx, &|_| SAVE_ACK_WAITING.load(Ordering::SeqCst));
            if accepted_basic {
                assert_eq!(db.get_entry(71).unwrap().unwrap().score, Some(80.0));
                assert!(
                    runtime
                        .block_on(core.get_pending_changes())
                        .unwrap()
                        .is_empty()
                );
                if format_change {
                    workspace.update_in(cx, |w, window, cx| w.sync_list(window, cx));
                    wait(cx, &|w| {
                        !w.list.syncing && w.list.entry(71).is_some_and(|e| e.score == Some(4.0))
                    });
                    workspace.update_in(cx, |w, window, cx| w.restore_session(window, cx));
                    wait(cx, &|w| {
                        w.profile.as_ref().and_then(|u| u.score_format.as_deref())
                            == Some("POINT_5")
                    });
                    workspace.read_with(cx, |w, cx| {
                        let editor = w.editor.as_ref().unwrap();
                        assert_eq!(editor.score, None);
                        assert_eq!(editor.basic_patch(true).score, None);
                        assert_eq!(w.editor_inputs.as_ref().unwrap().score.read(cx).value(), "");
                    });
                    assert_eq!(db.get_entry(71).unwrap().unwrap().score, Some(4.0));
                }
                if expire {
                    assert!(
                        runtime
                            .block_on(core.get_user_stats())
                            .unwrap_err()
                            .contains("expired")
                    );
                }
            }
            if expire {
                wait(cx, &|w| {
                    w.profile.is_none() && w.editor_drafts.contains_key(&47)
                });
            }
            workspace.read_with(cx, |w, _| {
                assert_eq!(w.active_writes, 1);
                if expire {
                    assert!(w.editor.is_none());
                    let saved = &w.editor_drafts[&47].editor;
                    assert_eq!(
                        saved.details_patch().notes.as_deref(),
                        with_details.then_some("draft v1")
                    );
                    assert_eq!(
                        saved.basic_patch(true).score,
                        (!format_change).then_some(80.0)
                    );
                    assert_eq!(saved.details.is_some(), with_details);
                    eprintln!(
                        "BEFORE callback: stashed note patch={:?}, active_writes={}",
                        saved.details_patch().notes,
                        w.active_writes
                    );
                } else {
                    assert!(w.editor.as_ref().unwrap().busy);
                }
            });
            if expire {
                workspace.update_in(cx, |w, _, _| {
                    let mut editor = EditorState::new(total_entry("CURRENT", 3));
                    editor.apply_details(kurisu_core::models::EntryDetails {
                        notes: "other account baseline".into(),
                        ..Default::default()
                    });
                    editor.notes = "other account draft".into();
                    editor.score = Some(77.0);
                    w.editor_drafts.insert(
                        48,
                        super::super::EditorDraft {
                            editor,
                            inputs: None,
                            subscriptions: Vec::new(),
                            details_open: false,
                            recommendations: Vec::new(),
                        },
                    );
                });
            }
            if with_details {
                let persisted: serde_json::Value =
                    serde_json::from_str(&db.get_setting("entry_details:47:71").unwrap().unwrap())
                        .unwrap();
                assert_eq!(persisted["notes"], "draft v1");
                let reopened = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
                assert_eq!(
                    reopened.get_setting("entry_details:47:71").unwrap(),
                    db.get_setting("entry_details:47:71").unwrap()
                );
                eprintln!("PERSISTENCE: accepted note cached and visible on reopen");
            } else {
                assert!(db.get_setting("entry_details:47:71").unwrap().is_none());
            }
            if format_edit {
                workspace.update_in(cx, |w, _, cx| {
                    let draft = w.editor_drafts.get_mut(&47).unwrap();
                    if matches!(scenario, SaveAckCase::BasicFormatEdit) {
                        draft.editor.score = Some(5.0);
                    }
                    draft
                        .inputs
                        .as_ref()
                        .unwrap()
                        .score
                        .update(cx, |input, cx| {
                            input.set_value("5", cx);
                        });
                });
            }
            if replacement {
                workspace.update_in(cx, |w, window, cx| {
                    let progress = super::input("3", "Episodes", window, cx);
                    let draft = w.editor_drafts.get_mut(&47).unwrap();
                    if with_details {
                        draft.editor.notes = "replacement draft".into();
                    }
                    let inputs = draft.inputs.as_mut().unwrap();
                    inputs.progress = progress;
                    if with_details {
                        inputs
                            .notes
                            .update(cx, |input, cx| input.set_value("replacement draft", cx));
                    }
                });
            }
            if matches!(scenario, SaveAckCase::BasicGenerationChange) {
                let generation = workspace.read_with(cx, |w, _| w.generation);
                core.cancel_login();
                workspace.update_in(cx, |w, window, cx| w.restore_session(window, cx));
                wait(cx, &|w| w.generation != generation && w.editor.is_some());
            }
            release.unwrap().send(()).unwrap();
        }
        wait(cx, &|w| {
            w.active_writes == 0
                && (if expire {
                    w.profile.is_none() && w.editor_drafts.contains_key(&47)
                } else if accepted_basic && !matches!(scenario, SaveAckCase::BasicGenerationChange)
                {
                    w.editor.is_none()
                } else {
                    w.editor.as_ref().is_some_and(|e| !e.busy)
                })
        });
        if accepted_basic && !expire {
            if matches!(scenario, SaveAckCase::BasicGenerationChange) {
                workspace.update_in(cx, |w, window, cx| {
                    assert!(w.editor.as_ref().unwrap().basic_patch(true).is_empty());
                    w.save_editor(window, cx);
                    assert!(w.editor.is_none());
                    assert_eq!(w.active_writes, 0);
                });
            }
            assert_eq!(db.get_entry(71).unwrap().unwrap().score, Some(80.0));
            assert!(
                runtime
                    .block_on(core.get_pending_changes())
                    .unwrap()
                    .is_empty()
            );
            cx.update(|window, _| window.remove_window());
            drop(workspace);
            drop(core);
            drop(runtime);
            return;
        }
        if expire {
            workspace.read_with(cx, |w, _| {
                eprintln!(
                    "AFTER callback: stashed patch={:?}",
                    w.editor_drafts[&47].editor.details_patch().notes
                )
            });
            workspace.update_in(cx, |w, window, cx| {
                w.token
                    .update(cx, |input, cx| input.set_value("controlled-new-token", cx));
                w.login_with_token(window, cx);
            });
            wait(cx, &|w| {
                w.profile.as_ref().is_some_and(|u| u.id == 47)
                    && !w.auth_busy
                    && w.editor.is_some()
                    && w.list.loaded
            });
            runtime.block_on(core.sync_my_list()).unwrap();
        }
        workspace.read_with(cx, |w, _| {
            if expire && gate {
                let other = &w.editor_drafts[&48].editor;
                assert_eq!(other.basic_patch(true).score, Some(77.0));
                assert_eq!(
                    other.details.as_ref().unwrap().notes,
                    "other account baseline"
                );
                assert_eq!(
                    other.details_patch().notes.as_deref(),
                    Some("other account draft")
                );
            }
            let e = w.editor.as_ref().unwrap();
            if replacement && with_details {
                assert_eq!(e.notes, "replacement draft");
                assert_eq!(
                    e.details_patch().notes.as_deref(),
                    Some("replacement draft")
                );
            }
            if !accepted_basic || replacement {
                assert_eq!(e.basic_patch(true).score, Some(80.0));
            }
            assert_eq!(e.details.is_some(), with_details);
            assert_eq!(e.progress, 3);
            eprintln!(
                "RETRY: account={:?}, details patch={:?}, basic score={:?}",
                w.profile.as_ref().map(|u| u.id),
                e.details_patch().notes,
                e.basic_patch(true).score
            );
            if !expire {
                assert!(e.details_patch().is_empty());
            }
        });
        workspace.update_in(cx, |w, window, cx| w.save_editor(window, cx));
        wait(cx, &|w| w.active_writes == 0 && w.editor.is_none());
        let persisted = db.get_entry(71).unwrap().unwrap().score;
        if !accepted_basic || replacement {
            assert_eq!(persisted, Some(80.0));
        }
        let reopened = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
        assert_eq!(reopened.get_entry(71).unwrap().unwrap().score, persisted);
        eprintln!("PERSISTENCE: final score={persisted:?}, visible on reopen");
        if format_change {
            assert_eq!(persisted, Some(if format_edit { 5.0 } else { 4.0 }));
        }
        assert!(
            runtime
                .block_on(core.get_pending_changes())
                .unwrap()
                .is_empty()
        );
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(core);
        drop(runtime);
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn save_reconciles_returned_values_and_concurrent_edits(cx: &mut gpui::TestAppContext) {
        use ReturnedValues::*;
        fixture_cases(
            &[
                Completion,
                CompletionEdit,
                CompletionInputEdit,
                CompletionFailure,
                Dates,
                DatesEdit,
                DatesInputEdit,
                DatesBasicFailure,
                DatesFailure,
            ],
            |case, child| save_returned_values(cx, case, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    #[derive(Clone, Copy, Debug)]
    enum ReturnedValues {
        Completion,
        CompletionEdit,
        CompletionInputEdit,
        CompletionFailure,
        Dates,
        DatesEdit,
        DatesInputEdit,
        DatesBasicFailure,
        DatesFailure,
    }

    #[cfg(feature = "fixture-runtime")]
    fn save_returned_values(cx: &mut gpui::TestAppContext, case: ReturnedValues, child: &str) {
        use serde_json::json;
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        let name = format!("{case:?}");
        let completion = matches!(
            case,
            ReturnedValues::Completion
                | ReturnedValues::CompletionEdit
                | ReturnedValues::CompletionInputEdit
                | ReturnedValues::CompletionFailure
        );
        let competing = matches!(
            case,
            ReturnedValues::CompletionEdit
                | ReturnedValues::DatesEdit
                | ReturnedValues::CompletionInputEdit
                | ReturnedValues::DatesInputEdit
        );
        let failure = matches!(
            case,
            ReturnedValues::CompletionFailure
                | ReturnedValues::DatesBasicFailure
                | ReturnedValues::DatesFailure
        );
        let input_only = matches!(
            case,
            ReturnedValues::CompletionInputEdit | ReturnedValues::DatesInputEdit
        );
        if child_gate(child).is_none() {
            let mut entry = json!({"id":22,"mediaId":71,"status":if completion {"REPEATING"} else {"CURRENT"},"progress":if completion {11} else {3},"repeat":2,"score":70,"updatedAt":100,"media":null});
            let mut details = json!({"id":22,"mediaId":71,"notes":"old note","startedAt":null,"completedAt":null,"customLists":{}});
            let mut basic_writes = 0;
            let mut detail_writes = 0;
            let mut rejected = false;
            let mut trace = Vec::new();
            run_graphql_response_fixture(
                child,
                "screens::editor::tests::save_reconciles_returned_values_and_concurrent_edits",
                |request| {
                    let q = request["query"].as_str().unwrap();
                    let v = &request["variables"];
                    let data = if q.contains("statistics") {
                        trace.push("statistics 401 before UI acknowledgement".to_owned());
                        return (
                            401,
                            json!({"errors":[{"message":"Invalid token","status":401}]}),
                        );
                    } else if q.contains("SaveMediaListEntry") {
                        let is_details = q.contains("$notes");
                        trace.push(format!(
                            "{} attempt: {v}",
                            if is_details { "details" } else { "basic" }
                        ));
                        if !rejected
                            && (matches!(case, ReturnedValues::DatesFailure) && is_details
                                || matches!(
                                    case,
                                    ReturnedValues::CompletionFailure
                                        | ReturnedValues::DatesBasicFailure
                                ) && !is_details)
                        {
                            rejected = true;
                            return (
                                400,
                                json!({"errors":[{"message":"Controlled rejection","status":400}]}),
                            );
                        }
                        if is_details {
                            detail_writes += 1;
                            for (variable, field) in [
                                ("notes", "notes"),
                                ("started", "startedAt"),
                                ("completed", "completedAt"),
                            ] {
                                if !v[variable].is_null() {
                                    details[field] = v[variable].clone();
                                }
                            }
                            if let Some(lists) = v["lists"].as_array() {
                                details["customLists"] = serde_json::Value::Object(
                                    lists
                                        .iter()
                                        .map(|name| {
                                            (name.as_str().unwrap().to_owned(), json!(true))
                                        })
                                        .collect(),
                                );
                            }
                            if detail_writes == 1 && !matches!(case, ReturnedValues::DatesFailure) {
                                details["startedAt"] = json!({"year":2024,"month":null,"day":null});
                                details["completedAt"] = json!({"year":2025,"month":2,"day":3});
                                details["customLists"] = json!({"Remote":true});
                            }
                            trace.push(format!("accepted details: {details}"));
                            json!({"SaveMediaListEntry":details})
                        } else {
                            basic_writes += 1;
                            for field in ["status", "progress", "repeat", "score"] {
                                if !v[field].is_null() {
                                    entry[field] = v[field].clone();
                                }
                            }
                            trace.push(format!("accepted basic: {entry}"));
                            json!({"SaveMediaListEntry":entry})
                        }
                    } else if q.contains("mediaListEntry") && q.contains("notes") {
                        json!({"Media":{"mediaListEntry":details},"Viewer":{"mediaListOptions":{"animeList":{"customLists":["Remote","Local"]}}}})
                    } else if q.contains("mediaListEntry") {
                        json!({"Media":{"id":71,"mediaListEntry":entry}})
                    } else if q.contains("Viewer") {
                        json!({"Viewer":{"id":47,"name":"Controlled","mediaListOptions":{"scoreFormat":"POINT_100"}}})
                    } else if q.contains("MediaListCollection") {
                        json!({"MediaListCollection":{"user":{"id":47},"hasNextChunk":false,"lists":[{"entries":[entry]}]}})
                    } else if q.contains("recommendations") {
                        json!({"Page":{"recommendations":[]}})
                    } else {
                        panic!("Unmodeled request: {request}");
                    };
                    (200, json!({"data":data}))
                },
            );
            eprintln!(
                "SCENARIO {name}\n{}\nFINAL basic writes={basic_writes}, details writes={detail_writes}, entry={entry}, details={details}",
                trace.join("\n")
            );
            assert_eq!(basic_writes, if completion && competing { 2 } else { 1 });
            if completion {
                assert_eq!(
                    entry["repeat"],
                    if competing { 5 } else { 3 },
                    "retry must retain accepted completion repeat"
                );
                assert_eq!(entry["progress"], if competing { 10 } else { 12 });
                assert_eq!(
                    entry["status"],
                    if competing { "PAUSED" } else { "COMPLETED" }
                );
                assert_eq!(
                    entry["score"].as_f64(),
                    Some(if competing { 85.0 } else { 80.0 })
                );
                assert_eq!(detail_writes, 0);
            } else {
                assert_eq!(
                    detail_writes,
                    if competing { 2 } else { 1 },
                    "retry must send only unsaved details"
                );
                assert_eq!(
                    details["startedAt"]["year"],
                    if competing {
                        2026
                    } else if matches!(case, ReturnedValues::DatesFailure) {
                        2023
                    } else {
                        2024
                    }
                );
                if !matches!(case, ReturnedValues::DatesFailure) {
                    assert_eq!(
                        details["completedAt"],
                        json!({"year":2025,"month":2,"day":3})
                    );
                }
                if competing {
                    assert_eq!(details["notes"], "later note");
                    assert_eq!(details["startedAt"]["month"], 12);
                    assert_eq!(details["customLists"], json!({"Local":true,"Remote":true}));
                } else if !matches!(case, ReturnedValues::DatesFailure) {
                    assert_eq!(details["customLists"], json!({"Remote":true}));
                }
            }
            return;
        }
        let (dir, runtime, db) = database_fixture();
        db.replace_account(
            "controlled-token",
            &kurisu_core::User {
                id: 47,
                name: "Controlled".into(),
                score_format: Some("POINT_100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let entry = total_entry(
            if completion { "REPEATING" } else { "CURRENT" },
            if completion { 11 } else { 3 },
        );
        db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(&entry).unwrap();
        let core = dir.open_core(&runtime);
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(core.clone(), window, cx));
        let wait = |cx: &mut gpui::VisualTestContext, condition: &dyn Fn(&Workspace) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
                cx.run_until_parked();
                if workspace.read_with(cx, |w, _| condition(w)) {
                    break;
                }
                assert!(Instant::now() < deadline, "Scenario {name} timed out");
            }
        };
        wait(cx, &|w| {
            w.profile.is_some()
                && w.preferences_loaded
                && w.list.loaded
                && w.list.synced_at.is_some()
                && !w.list.syncing
        });
        workspace.update_in(cx, |w, window, cx| {
            w.open_editor(71, window, cx);
            if !completion {
                w.load_editor_details(window, cx);
            }
        });
        if !completion {
            wait(cx, &|w| {
                w.editor.as_ref().is_some_and(|e| e.details.is_some())
            });
        }
        let (release, gate) = tokio::sync::oneshot::channel();
        *SAVE_ACK_GATE.lock().unwrap() = Some(gate);
        workspace.update_in(cx, |w, window, cx| {
            let inputs = w.editor_inputs.as_ref().unwrap();
            inputs
                .score
                .update(cx, |input, cx| input.set_value("80", cx));
            if completion {
                inputs
                    .progress
                    .update(cx, |input, cx| input.set_value("12", cx));
            } else {
                inputs
                    .notes
                    .update(cx, |input, cx| input.set_value("saved note", cx));
                if matches!(case, ReturnedValues::DatesFailure) {
                    inputs
                        .started_year
                        .update(cx, |input, cx| input.set_value("2023", cx));
                }
            }
            w.save_editor(window, cx);
        });
        wait(cx, &|_| SAVE_ACK_WAITING.load(Ordering::SeqCst));
        eprintln!(
            "CORE before callback: entry={:?}, details={:?}",
            db.get_entry(71).unwrap(),
            db.get_setting("entry_details:47:71").unwrap()
        );
        if !failure {
            assert!(
                runtime
                    .block_on(core.get_user_stats())
                    .unwrap_err()
                    .contains("expired")
            );
            wait(cx, &|w| {
                w.profile.is_none() && w.editor_drafts.contains_key(&47)
            });
        }
        if competing {
            workspace.update_in(cx, |w, _, cx| {
                let draft = w.editor_drafts.get_mut(&47).unwrap();
                let e = &mut draft.editor;
                let inputs = draft.inputs.as_ref().unwrap();
                if completion {
                    e.choose_status("PAUSED");
                    if !input_only {
                        e.edit_progress(10);
                        e.repeat = 5;
                        e.score = Some(85.0);
                    }
                    inputs
                        .progress
                        .update(cx, |input, cx| input.set_value("10", cx));
                    inputs
                        .repeat
                        .update(cx, |input, cx| input.set_value("5", cx));
                    inputs
                        .score
                        .update(cx, |input, cx| input.set_value("85", cx));
                } else {
                    if !input_only {
                        e.notes = "later note".into();
                        e.started_at.year = Some(2026);
                        e.started_at.month = Some(12);
                    }
                    e.custom_lists = vec!["Local".into()];
                    inputs
                        .notes
                        .update(cx, |input, cx| input.set_value("later note", cx));
                    inputs
                        .started_year
                        .update(cx, |input, cx| input.set_value("2026", cx));
                    inputs
                        .started_month
                        .update(cx, |input, cx| input.set_value("12", cx));
                }
            });
        }
        release.send(()).unwrap();
        wait(cx, &|w| w.active_writes == 0);
        if !failure {
            workspace.update_in(cx, |w, window, cx| {
                w.token
                    .update(cx, |input, cx| input.set_value("controlled-new-token", cx));
                w.login_with_token(window, cx);
            });
            wait(cx, &|w| {
                w.profile.as_ref().is_some_and(|u| u.id == 47)
                    && !w.auth_busy
                    && w.editor.is_some()
                    && w.list.loaded
            });
            runtime.block_on(core.sync_my_list()).unwrap();
        }
        workspace.read_with(cx,|w,cx| {
            let e=w.editor.as_ref().unwrap();
            let inputs=w.editor_inputs.as_ref().unwrap();
            eprintln!("RESTORED before input read: repeat={}, repeat input={}, started={:?}, started input={}, basic={:?}, details={:?}",e.repeat,inputs.repeat.read(cx).value(),e.started_at,inputs.started_year.read(cx).value(),e.basic_patch(true),e.details_patch());
        });
        workspace.update_in(cx, |w, window, cx| w.save_editor(window, cx));
        wait(cx, &|w| w.active_writes == 0 && w.editor.is_none());
        assert!(
            runtime
                .block_on(core.get_pending_changes())
                .unwrap()
                .is_empty()
        );
        let reopened = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
        assert_eq!(
            reopened.get_entry(71).unwrap().unwrap().repeat,
            db.get_entry(71).unwrap().unwrap().repeat
        );
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(core);
        drop(runtime);
    }

    #[cfg(feature = "fixture-runtime")]
    pub(super) static DELETE_ACK_GATE: std::sync::Mutex<
        Option<tokio::sync::oneshot::Receiver<()>>,
    > = std::sync::Mutex::new(None);
    #[cfg(feature = "fixture-runtime")]
    pub(super) static DELETE_ACK_WAITING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[cfg(feature = "fixture-runtime")]
    #[derive(Clone, Copy, Debug)]
    enum DeleteAckCase {
        CleanExpiry,
        EditedExpiry,
        CleanCompletion,
        EditedCompletion,
        FailedExpiry,
        UncertainExpiry,
        OtherAccount,
        ChangedGeneration,
        RestoredBeforeAck,
        StashedReplacement,
        StashedMedia,
        StashedAccount,
        ActiveReplacement,
        ActiveMedia,
        ActiveAccount,
    }

    #[cfg(feature = "fixture-runtime")]
    #[gpui::test]
    fn delete_acknowledgements_respect_entry_and_account_changes(cx: &mut gpui::TestAppContext) {
        use DeleteAckCase::*;
        fixture_cases(
            &[
                CleanExpiry,
                EditedExpiry,
                CleanCompletion,
                EditedCompletion,
                FailedExpiry,
                UncertainExpiry,
                OtherAccount,
                ChangedGeneration,
                RestoredBeforeAck,
                StashedReplacement,
                StashedMedia,
                StashedAccount,
                ActiveReplacement,
                ActiveMedia,
                ActiveAccount,
            ],
            |case, child| delete_ack_case(cx, case, child),
        );
    }

    #[cfg(feature = "fixture-runtime")]
    fn delete_ack_case(cx: &mut gpui::TestAppContext, case: DeleteAckCase, child: &str) {
        use DeleteAckCase::*;
        use serde_json::json;
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };

        let name = format!("{case:?}");
        let edited = !matches!(case, CleanExpiry | CleanCompletion);
        let failure = matches!(case, FailedExpiry | UncertainExpiry);
        let ordinary = matches!(case, CleanCompletion | EditedCompletion);
        let active_replacement = matches!(case, ActiveReplacement | ActiveMedia | ActiveAccount);
        let stashed_replacement =
            matches!(case, StashedReplacement | StashedMedia | StashedAccount);
        let expire = !ordinary && !active_replacement;
        if child_gate(child).is_none() {
            let mut present = true;
            let mut expired = false;
            let mut deletes = 0;
            let mut trace = Vec::new();
            run_graphql_response_fixture(
                child,
                "screens::editor::tests::delete_acknowledgements_respect_entry_and_account_changes",
                |request| {
                    let query = request["query"].as_str().unwrap();
                    let account = if matches!(case, OtherAccount) && expired {
                        48
                    } else {
                        47
                    };
                    let entry = json!({"id":22,"mediaId":71,"status":"CURRENT","progress":3,"repeat":0,"score":70,"updatedAt":100,"media":null});
                    let data = if query.contains("notifications") {
                        expired = true;
                        trace.push("expiry");
                        return (
                            401,
                            json!({"errors":[{"message":"Invalid token","status":401}]}),
                        );
                    } else if query.contains("Viewer") {
                        trace.push("viewer");
                        json!({"Viewer":{"id":account,"name":"Fixture","mediaListOptions":{"scoreFormat":"POINT_100"}}})
                    } else if query.contains("MediaListCollection") {
                        trace.push("snapshot");
                        assert_eq!(request["variables"]["accountId"], account);
                        let entries = if present && account == 47 {
                            vec![entry]
                        } else {
                            vec![]
                        };
                        json!({"MediaListCollection":{"user":{"id":account},"hasNextChunk":false,"lists":[{"entries":entries}]}})
                    } else if query.contains("DeleteMediaListEntry") {
                        trace.push("delete");
                        deletes += 1;
                        assert_eq!(request["variables"]["id"], 22);
                        if failure && deletes == 1 {
                            if matches!(case, UncertainExpiry) {
                                present = false;
                            }
                            return (
                                if matches!(case, UncertainExpiry) {
                                    500
                                } else {
                                    400
                                },
                                json!({"errors":[{"message":"Removal not acknowledged"}]}),
                            );
                        }
                        present = false;
                        json!({"DeleteMediaListEntry":{"deleted":true}})
                    } else if query.contains("mediaListEntry") {
                        trace.push("lookup");
                        assert_eq!(request["variables"]["mediaId"], 71);
                        json!({"Media":{"id":71,"mediaListEntry":if present {entry} else {json!(null)}}})
                    } else if query.contains("recommendations") {
                        json!({"Page":{"recommendations":[]}})
                    } else {
                        panic!("Unexpected request: {request}");
                    };
                    (200, json!({"data":data}))
                },
            );
            eprintln!("{name}: present={present}, deletes={deletes}, requests={trace:?}");
            assert!(!present);
            assert_eq!(deletes, if matches!(case, FailedExpiry) { 2 } else { 1 });
            return;
        }

        let (dir, runtime, db) = database_fixture();
        db.replace_account(
            "synthetic-original-token",
            &kurisu_core::User {
                id: 47,
                score_format: Some("POINT_100".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let entry = ListEntry {
            repeat: 0,
            ..total_entry("CURRENT", 3)
        };
        db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
        db.upsert_entry(&entry).unwrap();
        let core = dir.open_core(&runtime);
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(core.clone(), window, cx));
        let wait = |cx: &mut gpui::VisualTestContext, ready: &dyn Fn(&Workspace) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
                cx.run_until_parked();
                if workspace.read_with(cx, |w, _| ready(w)) {
                    break;
                }
                assert!(Instant::now() < deadline, "Scenario {name} timed out");
            }
        };
        wait(cx, &|w| {
            w.profile.is_some()
                && w.list.loaded
                && w.preferences_loaded
                && w.list.synced_at.is_some()
                && !w.list.syncing
                && w.active_writes == 0
        });
        workspace.update_in(cx, |w, window, cx| {
            w.open_editor(71, window, cx);
            if edited {
                w.editor_inputs
                    .as_ref()
                    .unwrap()
                    .progress
                    .update(cx, |input, cx| input.set_value("4", cx));
                w.read_editor_inputs(cx).unwrap();
            }
            assert_eq!(w.editor.as_ref().unwrap().is_dirty(true), edited);
            let mut other = EditorState::new(total_entry("CURRENT", 3));
            other.edit_progress(9);
            w.editor_drafts.insert(
                49,
                super::super::EditorDraft {
                    editor: other,
                    inputs: None,
                    subscriptions: Vec::new(),
                    details_open: false,
                    recommendations: Vec::new(),
                },
            );
        });
        let generation = workspace.read_with(cx, |w, _| w.generation);
        let (release, gate) = tokio::sync::oneshot::channel();
        *DELETE_ACK_GATE.lock().unwrap() = Some(gate);
        workspace.update_in(cx, |w, window, cx| {
            w.delete_editor(window, cx);
            assert!(w.editor.as_ref().unwrap().confirming_delete);
            w.delete_editor(window, cx);
            assert!(w.editor.as_ref().unwrap().busy);
        });
        wait(cx, &|_| DELETE_ACK_WAITING.load(Ordering::SeqCst));
        let reopened = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
        assert_eq!(reopened.get_entry(71).unwrap().is_some(), failure);
        let pending_count = || {
            reopened
                .0
                .lock()
                .query_row(
                    "SELECT COUNT(*) FROM pending_change WHERE account_id=47",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(pending_count(), i64::from(failure));
        if expire {
            assert!(
                runtime
                    .block_on(core.get_notifications_page(1))
                    .unwrap_err()
                    .contains("session expired")
            );
            wait(cx, &|w| {
                w.profile.is_none() && w.editor_drafts.contains_key(&47)
            });
            workspace.read_with(cx, |w, _| {
                let draft = &w.editor_drafts[&47].editor;
                assert!(!draft.busy);
                assert_eq!(draft.progress, if edited { 4 } else { 3 });
                assert!(draft.error.contains("Sign-in changed"));
                assert_eq!(w.generation, generation);
            });
        }
        if matches!(case, ChangedGeneration) {
            core.cancel_login();
            workspace.update_in(cx, |w, window, cx| w.restore_session(window, cx));
            wait(cx, &|w| w.generation != generation);
        }
        if matches!(case, RestoredBeforeAck) {
            runtime
                .block_on(core.login_with_token("synthetic-new-token".into()))
                .unwrap();
            workspace.update_in(cx, |w, window, cx| w.restore_session(window, cx));
            wait(cx, &|w| {
                w.editor.is_some() && w.profile.is_some() && w.generation != generation
            });
        }
        if stashed_replacement || active_replacement {
            workspace.update_in(cx, |w, window, cx| {
                if stashed_replacement {
                    let draft = w.editor_drafts.get_mut(&47).unwrap();
                    draft.editor.edit_progress(9);
                    let inputs = draft.inputs.as_mut().unwrap();
                    if matches!(case, StashedReplacement) {
                        inputs.progress = super::input("9", "Episodes", window, cx);
                    } else {
                        inputs
                            .progress
                            .update(cx, |input, cx| input.set_value("9", cx));
                    }
                    if matches!(case, StashedMedia) {
                        draft.editor.media_id = 72;
                    }
                    if matches!(case, StashedAccount) {
                        let draft = w.editor_drafts.remove(&47).unwrap();
                        w.editor_drafts.insert(48, draft);
                    }
                } else {
                    let editor = w.editor.as_mut().unwrap();
                    editor.busy = false;
                    editor.edit_progress(9);
                    editor.error = "Replacement draft".into();
                    let inputs = w.editor_inputs.as_mut().unwrap();
                    if matches!(case, ActiveReplacement) {
                        inputs.progress = super::input("9", "Episodes", window, cx);
                    } else {
                        inputs
                            .progress
                            .update(cx, |input, cx| input.set_value("9", cx));
                    }
                    if matches!(case, ActiveMedia) {
                        editor.media_id = 72;
                    }
                    if matches!(case, ActiveAccount) {
                        w.profile.as_mut().unwrap().id = 48;
                    }
                }
            });
        }
        release.send(()).unwrap();
        wait(cx, &|w| w.active_writes == 0);
        workspace.update_in(cx, |w, window, cx| {
            assert_eq!(
                w.editor_drafts[&49].editor.progress, 9,
                "Unrelated account draft must survive"
            );
            if active_replacement {
                let editor = w.editor.as_ref().expect("Replacement editor must survive");
                assert_eq!(editor.progress, 9);
                assert_eq!(editor.error, "Replacement draft");
                assert_eq!(
                    w.editor_inputs.as_ref().unwrap().progress.read(cx).value(),
                    "9"
                );
            } else if stashed_replacement {
                let account = if matches!(case, StashedAccount) {
                    48
                } else {
                    47
                };
                let draft = &w.editor_drafts[&account];
                assert_eq!(draft.editor.progress, 9);
                assert_eq!(
                    draft.inputs.as_ref().unwrap().progress.read(cx).value(),
                    "9"
                );
            } else if failure {
                assert_eq!(w.editor_drafts[&47].editor.progress, 4);
                assert_eq!(
                    w.editor_drafts[&47]
                        .inputs
                        .as_ref()
                        .unwrap()
                        .progress
                        .read(cx)
                        .value(),
                    "4"
                );
            } else {
                assert!(
                    w.editor.is_none(),
                    "Successful deletion must retire the original active editor"
                );
                assert!(
                    !w.editor_drafts.contains_key(&47),
                    "Successful deletion must retire the original stashed draft"
                );
            }
            if stashed_replacement || failure {
                w.request_close(super::super::CloseIntent::Quit, window, cx);
                assert!(w.barrier_error.contains("Unsaved drafts"));
                w.cancel_barrier(window, cx);
            }
            w.editor_drafts.remove(&49);
            if !failure && !stashed_replacement && !active_replacement {
                w.request_close(super::super::CloseIntent::Window, window, cx);
                assert!(w.barrier.is_none() && w.close_ready);
                assert!(w.barrier_error.is_empty());
                // A window hidden to the tray can accept a later sign-in.
                w.resume_after_close(window, cx);
            }
        });
        if expire && !matches!(case, RestoredBeforeAck) && !stashed_replacement {
            workspace.update_in(cx, |w, window, cx| {
                w.token
                    .update(cx, |input, cx| input.set_value("synthetic-new-token", cx));
                w.login_with_token(window, cx);
            });
            let account = if matches!(case, OtherAccount) { 48 } else { 47 };
            wait(cx, &|w| {
                w.profile.as_ref().is_some_and(|u| u.id == account)
                    && !w.auth_busy
                    && w.list.loaded
                    && w.active_writes == 0
            });
            workspace.read_with(cx, |w, _| assert_eq!(w.editor.is_some(), failure));
        }
        if failure {
            assert_eq!(pending_count(), 1);
            let payload: String = reopened
                .0
                .lock()
                .query_row(
                    "SELECT payload FROM pending_change WHERE account_id=47 AND media_id=71",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let pending: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(pending["deleting"], true);
            assert_eq!(pending["conflict"], true);
            workspace.update_in(cx, |w, window, cx| {
                assert_eq!(w.editor.as_ref().unwrap().progress, 4);
                w.request_close(super::super::CloseIntent::Quit, window, cx);
                assert!(!w.barrier_error.is_empty());
                w.cancel_barrier(window, cx);
                w.delete_editor(window, cx);
                w.delete_editor(window, cx);
            });
            wait(cx, &|w| w.active_writes == 0 && w.editor.is_none());
        }
        workspace.update_in(cx, |w, window, cx| {
            if active_replacement {
                w.close_editor(cx);
            }
            w.request_close(super::super::CloseIntent::Quit, window, cx);
            if stashed_replacement {
                w.discard_inactive_drafts(window, cx);
            }
        });
        wait(cx, &|w| w.barrier.is_none() && w.close_ready);
        assert!(reopened.get_entry(71).unwrap().is_none());
        assert_eq!(pending_count(), 0);
        if !active_replacement && !stashed_replacement {
            assert!(runtime.block_on(core.sync_my_list()).unwrap().is_empty());
            assert!(reopened.get_entry(71).unwrap().is_none());
        }
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(core);
        drop(runtime);
    }

    #[cfg(feature = "fixture-runtime")]
    fn run_graphql_fixture(
        child_flag: &str,
        test_name: &str,
        mut data: impl FnMut(serde_json::Value) -> serde_json::Value,
    ) {
        run_graphql_response_fixture(child_flag, test_name, |request| {
            (200, serde_json::json!({"data":data(request)}))
        });
    }

    #[cfg(feature = "fixture-runtime")]
    fn run_graphql_response_fixture(
        child_flag: &str,
        test_name: &str,
        mut response: impl FnMut(serde_json::Value) -> (u16, serde_json::Value),
    ) {
        super::super::fixture_server::serve(
            test_name,
            child_flag,
            "KURISU_FIXTURE_GRAPHQL",
            |mut request, _| {
                let (status, body) = response(request.json());
                request.reply_json(status, body).unwrap();
            },
        );
    }

    #[gpui::test]
    fn editor_actions_and_controls_respect_all_edit_fences(cx: &mut gpui::TestAppContext) {
        let (core, runtime, _dir) = editor_fixture();
        let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
        cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(1400.)));
        for _ in 0..8 {
            cx.run_until_parked();
            runtime.block_on(async { tokio::task::yield_now().await });
        }
        workspace.update_in(cx, |w, window, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                score_format: Some("POINT_5".into()),
                ..Default::default()
            });
            let mut entry = total_entry("CURRENT", 12);
            entry.progress = 3;
            entry.score = Some(4.0);
            w.list.replace(vec![entry], 0);
            w.library_files
                .replace(vec![kurisu_core::models::LibraryFile {
                    path: "/controlled/ep4.mkv".into(),
                    media_id: Some(71),
                    episode: Some(4),
                    ..Default::default()
                }]);
            w.open_editor(71, window, cx);
            let editor = w.editor.as_mut().unwrap();
            editor.review_progress = Some(6);
            editor.apply_details(kurisu_core::models::EntryDetails {
                available_custom_lists: vec!["Favorites".into()],
                ..Default::default()
            });
            w.editor_details_open = true;
            w.editor_recs = vec![Media {
                id: 88,
                title_english: Some("Recommended".into()),
                ..Default::default()
            }];
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        for mode in ["barrier", "auth_busy", "update_busy"] {
            workspace.update_in(cx, |w, window, cx| {
                w.barrier = (mode == "barrier").then_some(super::super::BarrierAction::Close(
                    super::super::CloseIntent::Window,
                ));
                w.auth_busy = mode == "auth_busy";
                w.update_busy = mode == "update_busy";
                w.dismiss_editor(cx);
                assert!(
                    w.editor.is_some(),
                    "dismiss_editor closed editor during {mode}"
                );
                w.choose_editor_status("COMPLETED", cx);
                assert_eq!(
                    w.editor.as_ref().unwrap().status,
                    "CURRENT",
                    "choose_editor_status mutated status during {mode}"
                );
                w.clear_editor_score(cx);
                assert_eq!(
                    w.editor.as_ref().unwrap().score,
                    Some(4.0),
                    "clear_editor_score cleared score during {mode}"
                );
                w.review_editor_progress(cx);
                assert_eq!(
                    w.editor.as_ref().unwrap().review_progress,
                    Some(6),
                    "review_editor_progress ran during {mode}"
                );
                w.open_editor_detail(71, window, cx);
                assert!(
                    w.editor.is_some() && w.route == super::Route::MyList,
                    "open_editor_detail navigated during {mode}"
                );
                cx.notify();
            });
            cx.run_until_parked();
            let tree = cx.take_accessibility_tree_update().unwrap();
            for label in [
                "Status",
                "Play Ep 4",
                "Review current progress: 6",
                "Clear score",
                "★ 5",
                "☐ Favorites",
                "Cancel",
                "Save",
            ] {
                let (_, node) = tree
                    .nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .unwrap_or_else(|| panic!("missing editor control {label} during {mode}"));
                assert!(
                    node.is_disabled(),
                    "editor control {label} stayed enabled during {mode}"
                );
            }
        }
        workspace.update_in(cx, |w, _, cx| {
            w.barrier = None;
            w.auth_busy = false;
            w.update_busy = false;
            cx.notify();
        });
        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(runtime);
        cx.run_until_parked();
    }

    type OpenPathHook =
        Box<dyn FnOnce(&Path) -> tokio::sync::oneshot::Receiver<Result<(), String>> + Send>;

    static EDITOR_OPEN_PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static EDITOR_OPEN_PATH_HOOK: std::sync::Mutex<Option<OpenPathHook>> =
        std::sync::Mutex::new(None);

    pub(super) fn take_open_path_hook(
        path: &Path,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(), String>>> {
        let hook = EDITOR_OPEN_PATH_HOOK.lock().unwrap().take()?;
        Some(hook(path))
    }

    struct OpenPathHookGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl OpenPathHookGuard {
        fn lock() -> Self {
            let lock = EDITOR_OPEN_PATH_LOCK
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *EDITOR_OPEN_PATH_HOOK
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = None;
            Self { _lock: lock }
        }

        fn install(
            &self,
            recorded: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
        ) -> tokio::sync::oneshot::Sender<Result<(), String>> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut slot = EDITOR_OPEN_PATH_HOOK.lock().unwrap();
            assert!(slot.is_none());
            *slot = Some(Box::new(move |path| {
                recorded.lock().unwrap().push(path.to_path_buf());
                rx
            }));
            tx
        }
    }

    impl Drop for OpenPathHookGuard {
        fn drop(&mut self) {
            *EDITOR_OPEN_PATH_HOOK
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = None;
        }
    }

    #[gpui::test]
    fn editor_play_next_runs_off_ui_thread_and_scopes_errors_to_session(
        tc: &mut gpui::TestAppContext,
    ) {
        let _hook = OpenPathHookGuard::lock();
        let (core, runtime, _dir) = editor_fixture();
        let (workspace, cx) = tc.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..16 {
                cx.run_until_parked();
                runtime.block_on(async {
                    tokio::task::yield_now().await;
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                });
                cx.run_until_parked();
            }
        };
        workspace.update_in(cx, |w, window, cx| {
            w.profile = Some(kurisu_core::User {
                id: 7,
                score_format: Some("POINT_100".into()),
                ..Default::default()
            });
            let mut entry = total_entry("CURRENT", 3);
            entry.progress = 3;
            w.list.replace(vec![entry], 0);
            w.library_files
                .replace(vec![kurisu_core::models::LibraryFile {
                    path: "/controlled/ep4.mkv".into(),
                    media_id: Some(71),
                    episode: Some(4),
                    ..Default::default()
                }]);
            w.open_editor(71, window, cx);
            w.cancel_reads("editor-recs");
        });

        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tx = _hook.install(opened.clone());
        cx.update(|win, app| win.draw(app).clear(app));
        let bounds = cx
            .debug_bounds("editor-play-next")
            .expect("editor-play-next button");
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            &[std::path::PathBuf::from("/controlled/ep4.mkv")]
        );
        assert!(workspace.read_with(cx, |w, _| w.global_error.is_empty()));
        tx.send(Err("missing player".into())).unwrap();
        settle(cx);
        assert_eq!(
            workspace.read_with(cx, |w, _| w.global_error.clone()),
            "missing player"
        );

        workspace.update_in(cx, |w, _, cx| {
            w.global_error.clear();
            cx.notify();
        });
        let tx = _hook.install(opened.clone());
        cx.update(|win, app| win.draw(app).clear(app));
        let bounds = cx.debug_bounds("editor-play-next").unwrap();
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        assert_eq!(opened.lock().unwrap().len(), 2);
        workspace.update_in(cx, |w, _, cx| w.close_editor(cx));
        tx.send(Err("launch failed after close".into())).unwrap();
        settle(cx);
        assert_eq!(
            workspace.read_with(cx, |w, _| w.global_error.clone()),
            "launch failed after close"
        );

        for case in ["account", "generation", "stopping", "close_ready"] {
            workspace.update_in(cx, |w, window, cx| {
                w.generation = w.core.generation();
                w.stopping = false;
                w.close_ready = false;
                w.global_error.clear();
                w.profile = Some(kurisu_core::User {
                    id: 7,
                    score_format: Some("POINT_100".into()),
                    ..Default::default()
                });
                w.close_editor(cx);
                w.open_editor(71, window, cx);
                w.cancel_reads("editor-recs");
            });
            let before = opened.lock().unwrap().len();
            let tx = _hook.install(opened.clone());
            cx.update(|win, app| win.draw(app).clear(app));
            let bounds = cx.debug_bounds("editor-play-next").unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            assert_eq!(opened.lock().unwrap().len(), before + 1);
            workspace.update_in(cx, |w, _, _| match case {
                "account" => {
                    w.profile = Some(kurisu_core::User {
                        id: 8,
                        ..Default::default()
                    });
                }
                "generation" => w.generation += 1,
                "close_ready" => w.close_ready = true,
                _ => w.stopping = true,
            });
            tx.send(Err(format!("stale {case} error"))).unwrap();
            settle(cx);
            assert!(
                workspace.read_with(cx, |w, _| w.global_error.is_empty()),
                "late error leaked after {case} change"
            );
        }

        let before = opened.lock().unwrap().len();
        let _unused = _hook.install(opened.clone());
        workspace.update_in(cx, |w, window, cx| {
            w.stopping = false;
            w.close_ready = false;
            w.profile = Some(kurisu_core::User {
                id: 7,
                score_format: Some("POINT_100".into()),
                ..Default::default()
            });
            w.close_editor(cx);
            w.open_editor(71, window, cx);
            w.cancel_reads("editor-recs");
            w.editor.as_mut().unwrap().busy = true;
            let generation = w.generation;
            w.open_editor_episode(71, 4, "/controlled/ep4.mkv", generation, window, cx);
            w.editor.as_mut().unwrap().busy = false;
            w.close_ready = true;
            w.open_editor_episode(71, 4, "/controlled/ep4.mkv", generation, window, cx);
            w.close_ready = false;
        });
        assert_eq!(opened.lock().unwrap().len(), before);

        workspace.update_in(cx, |w, window, cx| {
            w.library_files.clear();
            w.open_editor_episode(71, 4, "/controlled/ep4.mkv", w.generation, window, cx);
        });
        settle(cx);
        assert_eq!(opened.lock().unwrap().len(), before);

        cx.update(|window, _| window.remove_window());
        drop(workspace);
        drop(runtime);
        cx.run_until_parked();
    }
}
