use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, FontWeight, ListAlignment, ListState, RenderImage, Subscription,
    WeakEntity, Window, div, img, list, prelude::*, px, rgb, svg,
};
use kurisu_core::EntryIdentity;
use kurisu_core::models::{ListEntry, Media, SearchPage};

use super::covers::CoverOwner;
use super::state::status_label;
use super::{Workspace, joined, now_seconds};
use crate::components::input::{TextInput, TextInputEvent};
use crate::components::{button, tracked_mono};
use crate::contracts::Route;
use crate::theme::{ACCENT, BASE, DIM, EDGE, ERROR, INK, PANEL, PANEL_2, RUST, serif_font};

pub(super) const CARD_ROW_HEIGHT: f32 = 302.;
pub(super) const ERROR_BG: u32 = 0x160b0b;
pub(super) const ERROR_EDGE: u32 = 0x502826;

pub(super) fn discovery_heading(
    section: &str,
    title: String,
    description: String,
    actions: Option<AnyElement>,
    compact: bool,
) -> gpui::Div {
    let mut header = div()
        .relative()
        .w_full()
        .min_h(px(94.))
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(20.))
        .gap_y(px(8.))
        .pr(px(if compact { 135. } else { 155. }))
        .pb(px(12.))
        .mb(px(18.))
        .border_b_1()
        .border_color(rgb(EDGE))
        .child(
            div()
                .flex_1()
                .flex_basis(px(205.))
                .min_w_0()
                .min_h(px(82.))
                .flex()
                .flex_col()
                .justify_center()
                .py(px(2.))
                .overflow_hidden()
                .child(
                    tracked_mono(section.to_uppercase(), 13., 13. * 0.14)
                        .line_height(px(19.5))
                        .text_color(rgb(DIM)),
                )
                .child(
                    div()
                        .id("discovery-heading")
                        .debug_selector(|| "discovery-heading".into())
                        .role(gpui::Role::Heading)
                        .aria_level(1)
                        .aria_label(title.clone())
                        .flex()
                        .items_center()
                        .font(serif_font())
                        .text_size(px(30.))
                        .line_height(px(34.5))
                        .my(px(5.))
                        .child(title)
                        .child(div().text_color(rgb(ACCENT)).child(".")),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(18.2))
                        .text_color(rgb(DIM))
                        .child(description),
                ),
        );
    if let Some(actions) = actions {
        header = header.child(
            div()
                .id("discovery-heading-actions")
                .debug_selector(|| "discovery-heading-actions".into())
                .pr(px(16.))
                .child(actions),
        );
    }
    header
        .child(
            svg()
                .path("icons/gearwork.svg")
                .absolute()
                .right(px(0.))
                .top(px(if compact { 4. } else { 0. }))
                .w(px(if compact { 125. } else { 145. }))
                .h(px(if compact { 73.5 } else { 85.3 }))
                .opacity(if compact { 0.75 } else { 0.85 })
                .text_color(rgb(ACCENT)),
        )
        .child(
            div()
                .absolute()
                .right(px(0.))
                .bottom(px(0.))
                .text_color(rgb(RUST))
                .child("＋"),
        )
}

#[derive(Default)]
pub(super) struct SearchState {
    pub query: String,
    pub input: Option<Entity<TextInput>>,
    pub subscriptions: Vec<Subscription>,
    pub results: Vec<Media>,
    pub submitted: String,
    pub page: i64,
    pub has_more: bool,
    pub searched: bool,
    pub searching: bool,
    pub error: String,
    pub action_error: String,
    pub request: u64,
    pub resume: Option<(String, bool)>,
    pub rows: Option<ListState>,
    pub columns: usize,
}

pub(super) fn card_columns(width: f32) -> usize {
    if width < 800. {
        1
    } else if width < 1050. {
        2
    } else {
        3
    }
}

pub(super) fn reset_card_rows(
    rows: &ListState,
    item_count: usize,
    old_columns: usize,
    columns: usize,
) {
    let mut offset = rows.logical_scroll_top();
    let at_end = rows.item_count() > 0 && offset.item_ix >= rows.item_count();
    let first = offset.item_ix.saturating_mul(old_columns.max(1));
    offset.item_ix = first.min(item_count.saturating_sub(1)) / columns.max(1);
    if first >= item_count {
        offset.offset_in_item = px(0.);
    }
    let count = item_count.div_ceil(columns.max(1));
    let old_count = rows.item_count();
    if old_columns == columns && count >= old_count {
        if count > old_count {
            rows.splice(old_count..old_count, count - old_count);
            rows.clone().with_uniform_item_height(px(CARD_ROW_HEIGHT));
        } else {
            rows.remeasure_items(0..count);
        }
    } else {
        rows.reset_with_uniform_height(count, px(CARD_ROW_HEIGHT));
    }
    if at_end {
        rows.scroll_to_end();
    } else {
        rows.scroll_to(offset);
    }
}

pub(super) fn merge_search_page(
    previous: &[Media],
    found: SearchPage,
    more: bool,
) -> (Vec<Media>, i64, bool) {
    let mut merged = if more { previous.to_vec() } else { Vec::new() };
    let mut seen: HashSet<i64> = merged.iter().map(|media| media.id).collect();
    for media in found.items {
        if let Some(index) = merged.iter().position(|old| old.id == media.id) {
            merged[index] = media;
        } else if seen.insert(media.id) {
            merged.push(media);
        }
    }
    (merged, found.page, found.has_next_page)
}

impl Workspace {
    pub(super) fn enter_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.input.is_none() {
            let query = self.search.query.clone();
            let input = cx.new(|cx| TextInput::new(query, "Anime title…", window, cx));
            self.search.subscriptions.push(cx.subscribe_in(
                &input,
                window,
                |this, _, event, window, cx| match event {
                    TextInputEvent::Changed(value) => {
                        if this.stopping || this.writes_fenced() {
                            let current = this.search.query.clone();
                            if let Some(input) = &this.search.input {
                                input.update(cx, |input, cx| input.set_value(current, cx));
                            }
                            return;
                        }
                        this.search.query = value.clone();
                    }
                    TextInputEvent::Submitted => this.run_search(false, window, cx),
                },
            ));
            self.search.input = Some(input);
        }
        if self.search.rows.is_none() {
            let rows = ListState::new(0, ListAlignment::Top, px(290.))
                .with_uniform_item_height(px(CARD_ROW_HEIGHT));
            self.search.rows = Some(rows);
            self.search.columns = card_columns(window.bounds().size.width.into());
            self.reset_search_rows();
        }
        if !self.stopping
            && !self.writes_fenced()
            && self.core.generation() == self.generation
            && !self.search.searching
            && let Some((term, more)) = self.search.resume.take()
        {
            self.load_search_page(term, more, window, cx);
        }
        self.refresh_search_covers();
    }

    pub(super) fn leave_search(&mut self) {
        self.search.request += 1;
        self.search.searching = false;
        self.cancel_reads("search");
    }

    fn reset_search_rows(&mut self) {
        if let Some(rows) = self.search.rows.as_ref() {
            reset_card_rows(
                rows,
                self.search.results.len(),
                self.search.columns,
                self.search.columns,
            );
        }
    }

    fn run_search(&mut self, more: bool, window: &Window, cx: &mut Context<Self>) {
        let term = if more {
            self.search.submitted.clone()
        } else {
            self.search.query.trim().to_string()
        };
        self.load_search_page(term, more, window, cx);
    }

    fn load_search_page(
        &mut self,
        term: String,
        more: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.stopping
            || self.writes_fenced()
            || self.core.generation() != self.generation
            || self.profile.is_none()
            || self.search.searching
            || term.is_empty()
            || more && !self.search.has_more
        {
            return;
        }
        let page = if more { self.search.page + 1 } else { 1 };
        self.search.request += 1;
        let request = self.search.request;
        self.search.searching = true;
        self.search.resume = Some((term.clone(), more));
        self.search.error.clear();
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let core = self.core.clone();
        let worker = core.clone();
        let searched_term = term.clone();
        let accepted_ids: Vec<_> = if more {
            self.search.results.iter().map(|media| media.id).collect()
        } else {
            Vec::new()
        };
        let job = core.spawn(async move {
            worker
                .search_anime_page_after(searched_term, page, &accepted_ids)
                .await
        });
        self.replace_reads("search", vec![job.abort_handle()]);
        cx.spawn_in(window, async move |this, cx| {
            let result = joined(job.await);
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.read_scope_current(generation, account) {
                    return;
                }
                if this.search.request != request {
                    if let Ok(found) = &result {
                        this.refresh_cached_catalog(&found.items, window, cx);
                    }
                    return;
                }
                this.search.searching = false;
                this.search.resume = None;
                match result {
                    // A concurrent removal can filter the last new title after page validation.
                    Ok(found)
                        if more
                            && found.items.iter().all(|item| {
                                this.search.results.iter().any(|old| old.id == item.id)
                            }) =>
                    {
                        this.refresh_cached_catalog(&found.items, window, cx);
                        this.search.error =
                            "No new titles remain on this page. Try loading it again.".into();
                    }
                    Ok(found) => {
                        this.apply_catalog_totals(&found.items, window, cx);
                        let (results, page, has_more) =
                            merge_search_page(&this.search.results, found, more);
                        this.search.results = results;
                        this.search.submitted = term;
                        this.search.page = page;
                        this.search.has_more = has_more;
                        this.search.searched = true;
                        this.reset_search_rows();
                        if !more && let Some(rows) = &this.search.rows {
                            rows.scroll_to(gpui::ListOffset::default());
                        }
                        this.refresh_search_covers();
                    }
                    Err(error) => this.search.error = error,
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // A late response can identify affected entries but its totals may be stale.
    pub(super) fn refresh_cached_catalog<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a Media>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(account) = self.profile.as_ref().map(|user| user.id) else {
            return;
        };
        let mut ids: Vec<_> = items
            .into_iter()
            .map(|media| media.id)
            .filter(|&id| self.list_or_detail_entry(id).is_some())
            .collect();
        if !ids.is_empty() {
            ids.sort_unstable();
            ids.dedup();
            self.refresh_scoped(ids, account, window, cx);
        }
    }

    pub(super) fn apply_catalog_totals<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a Media>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let mut ids = Vec::new();
        let mut entries = Vec::new();
        for media in items {
            let total = media.known_episodes();
            let Some(entry) = self.list_or_detail_entry(media.id) else {
                continue;
            };
            if entry.media.as_ref().and_then(Media::known_episodes) == total {
                continue;
            }
            let mut entry = entry.clone();
            entry.media.get_or_insert_with(|| media.clone()).episodes = total;
            ids.push(media.id);
            entries.push(Some(entry));
        }
        if !ids.is_empty() {
            let change = self.list.apply_scoped(&ids, entries, now_seconds());
            self.apply_list_change(change);
            self.progress
                .reconcile_scoped_entries(self.generation, &self.list, &ids);
            self.reconcile_open_entries(Some(&ids), cx);
            if let Some(user) = &self.profile {
                self.refresh_scoped(ids, user.id, window, cx);
            }
            cx.notify();
        }
    }

    fn prefetch_search_covers(&mut self, range: std::ops::Range<usize>) {
        let columns = self.search.columns.max(1);
        let start = range.start.saturating_sub(2) * columns;
        let end = range.end.saturating_add(3) * columns;
        let mut visible = Vec::new();
        let mut nearby = Vec::new();
        for (index, media) in self.search.results.iter().enumerate().take(end).skip(start) {
            if let Some(url) = media
                .cover_large
                .as_deref()
                .or(media.cover_medium.as_deref())
            {
                let item = ((media.id, 174, 176), url.to_owned());
                if (range.start * columns..range.end * columns).contains(&index) {
                    visible.push(item);
                } else {
                    nearby.push(item);
                }
            }
        }
        self.replace_cover_region(CoverOwner::Route(Route::Search), visible, nearby);
    }

    pub(super) fn refresh_search_covers(&mut self) {
        if let Some(rows) = self.search.rows.as_ref() {
            self.prefetch_search_covers(super::covers::visible_card_rows(rows));
        }
    }

    pub(super) fn render_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let columns = card_columns(window.bounds().size.width.into());
        if columns != self.search.columns {
            if let Some(rows) = self.search.rows.as_ref() {
                reset_card_rows(
                    rows,
                    self.search.results.len(),
                    self.search.columns,
                    columns,
                );
            }
            self.search.columns = columns;
        }
        let reads_fenced = self.stopping || self.writes_fenced();
        let search_disabled = self.search.searching || reads_fenced;
        let actions = self.search.input.clone().map(|input| {
            div()
                .w(px(288.))
                .max_w_full()
                .flex()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().child(input))
                .child(
                    button(
                        "search-submit",
                        if self.search.searching {
                            "…"
                        } else {
                            "Search"
                        },
                        search_disabled,
                    )
                    .w(px(78.))
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgb(ACCENT))
                    .border_color(rgb(ACCENT))
                    .text_color(rgb(BASE))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run_search(false, window, cx)),
                    ),
                )
                .into_any()
        });
        let mut page = self
            .reconcile_card_covers_on_layout(div(), Route::Search, cx)
            .flex_1()
            .min_h_0()
            .px(px(if f32::from(window.viewport_size().width) <= 960. {
                20.
            } else {
                28.
            }))
            .py(px(20.))
            .flex()
            .flex_col()
            .child(discovery_heading(
                "Discover",
                "Search".into(),
                "Find your next show".into(),
                actions,
                f32::from(window.viewport_size().width) <= 960.,
            ));
        let error = [
            self.search.error.as_str(),
            if self.list.loaded {
                ""
            } else {
                self.list.error.as_str()
            },
            self.search.action_error.as_str(),
        ]
        .into_iter()
        .find(|error| !error.is_empty());
        if let Some(error) = error {
            page = page.child(
                div()
                    .border_1()
                    .border_color(rgb(ERROR_EDGE))
                    .bg(rgb(ERROR_BG))
                    .text_color(rgb(ERROR))
                    .p(px(8.))
                    .mb(px(8.))
                    .child(error.to_string()),
            );
        }
        if !self.list.loaded && !self.list.error.is_empty() {
            let list_retry_disabled = self.list.loading || self.list.syncing || reads_fenced;
            page = page.child(
                button("search-list-retry", "Retry list", list_retry_disabled)
                    .debug_selector(|| "search-list-retry".into())
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !this.list.loading
                            && !this.list.syncing
                            && !this.stopping
                            && !this.writes_fenced()
                        {
                            this.load_list(window, cx);
                        }
                    })),
            );
        }
        if self.search.searched
            && self.search.results.is_empty()
            && !self.search.searching
            && self.search.error.is_empty()
        {
            page = page.child(div().py(px(40.)).text_color(rgb(DIM)).child(format!(
                "No anime found for “{}”. Try another title.",
                self.search.submitted
            )));
        }
        if let Some(rows) = self.search.rows.as_ref() {
            let weak = cx.weak_entity();
            let columns = self.search.columns.max(1);
            page = page.child(
                list(rows.clone(), move |row, _window, app| {
                    let result = weak.read_with(app, |this, _| {
                        this.search
                            .results
                            .iter()
                            .skip(row * columns)
                            .take(columns)
                            .map(|media| {
                                (
                                    media.clone(),
                                    this.list.entry(media.id).cloned(),
                                    this.cover_images.get(&(media.id, 174, 176)).cloned(),
                                    this.discovery_status_blocked(media.id),
                                )
                            })
                            .collect::<Vec<_>>()
                    });
                    let Ok(cards) = result else {
                        return div().into_any();
                    };
                    let count = cards.len();
                    let mut row_view = div().w_full().flex().gap(px(10.)).py(px(5.));
                    for (media, entry, cover, adding) in cards {
                        row_view = row_view.child(media_card(
                            media,
                            entry,
                            cover,
                            adding,
                            true,
                            true,
                            weak.clone(),
                        ));
                    }
                    for _ in count..columns {
                        row_view = row_view.child(div().flex_1().min_w_0());
                    }
                    row_view.into_any()
                })
                .flex_1()
                .min_h_0(),
            );
        }
        if self.search.has_more {
            page = page.child(
                div().flex().justify_center().mt(px(12.)).child(
                    button(
                        "search-more",
                        if self.search.searching {
                            "Loading…"
                        } else {
                            "Load more anime"
                        },
                        search_disabled,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.run_search(true, window, cx))),
                ),
            );
        }
        page.into_any()
    }

    pub(super) fn discovery_status_blocked(&self, media_id: i64) -> bool {
        self.media_write_blocked(media_id) || self.modal_open()
    }

    pub(super) fn accept_discovery_entry(
        &mut self,
        previous: Option<&ListEntry>,
        entry: ListEntry,
        cx: &mut Context<Self>,
    ) {
        let id = entry.media_id;
        if !self.list.entry_matches(id, previous) {
            return;
        }
        self.progress.reconcile_entry(self.generation, &entry);
        self.update_step_error();
        let change = self.list.apply_one(entry, now_seconds());
        self.apply_list_change(change);
        self.discovery_list_changed();
        self.reconcile_open_entries(Some(&[id]), cx);
    }

    pub(super) fn change_discovery_status(
        &mut self,
        media: Media,
        identity: Option<EntryIdentity>,
        status: &'static str,
        origin: Route,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.discovery_status_blocked(media.id) {
            return;
        }
        let id = media.id;
        self.editor_adding.insert(id);
        self.active_writes += 1;
        match origin {
            Route::Search => self.search.action_error.clear(),
            Route::Seasons => self.seasons.action_error.clear(),
            _ => {}
        }
        let generation = self.generation;
        let account = self.profile.as_ref().map(|user| user.id);
        let previous = self.list.entry(id).cloned();
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let worker = core.clone();
            let result = joined(
                core.spawn(async move {
                    worker
                        .update_discovery_status(id, account, identity, status.into())
                        .await
                })
                .await,
            );
            let _ = this.update_in(cx, |this, window, cx| {
                this.active_writes = this.active_writes.saturating_sub(1);
                if this.stopping {
                    return;
                }
                if generation != this.generation
                    || account != this.profile.as_ref().map(|user| user.id)
                {
                    this.check_barrier(window, cx);
                    return;
                }
                this.editor_adding.remove(&id);
                match result {
                    Ok(mut entry) => {
                        if entry.media.is_none() {
                            entry.media = Some(media);
                        }
                        this.accept_discovery_entry(previous.as_ref(), entry, cx);
                        this.queue_list_refresh(Some(vec![id]), window, cx);
                    }
                    Err(error) => {
                        match origin {
                            Route::Search => this.search.action_error = error,
                            Route::Seasons => this.seasons.action_error = error,
                            _ => this.global_error = error,
                        }
                        this.queue_list_refresh(Some(vec![id]), window, cx);
                    }
                }
                this.check_barrier(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn discovery_metadata(media: &Media, show_year: bool) -> Vec<String> {
    let mut metadata = Vec::new();
    if let Some(format) = media.format.as_ref() {
        metadata.push(format.replace('_', " "));
    }
    if show_year && let Some(year) = media.season_year {
        metadata.push(year.to_string());
    }
    if let Some(episodes) = media.known_episodes() {
        metadata.push(format!("{episodes} eps"));
    }
    if let Some(score) = media.average_score.filter(|score| *score > 0) {
        metadata.push(format!("★ {score}"));
    }
    metadata
}

fn discovery_badge(media: &Media, entry: &ListEntry) -> String {
    let mut badge = status_label(&entry.status).to_string();
    if entry.progress > 0 {
        badge.push_str(&media.known_episodes().map_or_else(
            || format!(" · {}", entry.progress),
            |total| format!(" · {}/{total}", entry.progress),
        ));
    }
    badge
}

pub(super) fn media_card(
    media: Media,
    entry: Option<ListEntry>,
    cover: Option<Arc<RenderImage>>,
    adding: bool,
    show_year: bool,
    show_listed_actions: bool,
    weak: WeakEntity<Workspace>,
) -> AnyElement {
    let id = media.id;
    let title = media.display_title();
    let metadata = discovery_metadata(&media, show_year);
    let badge = entry.as_ref().map(|entry| discovery_badge(&media, entry));
    let cover_element: AnyElement = if let Some(image) = cover {
        img(image)
            .w_full()
            .h(px(176.))
            .object_fit(gpui::ObjectFit::Cover)
            .into_any()
    } else {
        div().w_full().h(px(176.)).bg(rgb(PANEL_2)).into_any()
    };
    let origin = if show_listed_actions {
        Route::Search
    } else {
        Route::Seasons
    };
    let mut card = div()
        .w_full()
        .flex_1()
        .min_w_0()
        .min_h(px(292.))
        .overflow_hidden()
        .border_1()
        .border_color(rgb(EDGE))
        .bg(rgb(PANEL))
        .flex()
        .flex_col()
        .child(
            div()
                .id(format!("media-cover-{id}"))
                .role(gpui::Role::Button)
                .aria_label(format!("Open details for {title}"))
                .focusable()
                .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                .tab_stop(true)
                .cursor_pointer()
                .w_full()
                .h(px(176.))
                .flex_shrink_0()
                .overflow_hidden()
                .border_b_1()
                .border_color(rgb(EDGE))
                .capture_key_down({
                    let weak = weak.clone();
                    move |event: &gpui::KeyDownEvent, window, app| {
                        let stroke = &event.keystroke;
                        if !stroke.modifiers.modified()
                            && matches!(stroke.key.as_str(), "enter" | "space" | " ")
                        {
                            app.stop_propagation();
                            if event.is_held {
                                return;
                            }
                            let _ = weak.update(app, |this, cx| {
                                this.navigate(Route::Anime(id), window, cx)
                            });
                        }
                    }
                })
                .on_click({
                    let weak = weak.clone();
                    move |_, window, app| {
                        let _ = weak
                            .update(app, |this, cx| this.navigate(Route::Anime(id), window, cx));
                    }
                })
                .child(cover_element),
        )
        .child(
            div()
                .id(format!("media-title-{id}"))
                .role(gpui::Role::Button)
                .aria_label(format!("Open details for {title}"))
                .focusable()
                .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                .tab_stop(true)
                .cursor_pointer()
                .capture_key_down({
                    let weak = weak.clone();
                    move |event: &gpui::KeyDownEvent, window, app| {
                        let stroke = &event.keystroke;
                        if !stroke.modifiers.modified()
                            && matches!(stroke.key.as_str(), "enter" | "space" | " ")
                        {
                            app.stop_propagation();
                            if event.is_held {
                                return;
                            }
                            let _ = weak.update(app, |this, cx| {
                                this.navigate(Route::Anime(id), window, cx)
                            });
                        }
                    }
                })
                .p(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_normal()
                .on_click({
                    let weak = weak.clone();
                    move |_, window, app| {
                        let _ = weak
                            .update(app, |this, cx| this.navigate(Route::Anime(id), window, cx));
                    }
                })
                .child(title),
        )
        .child(
            div()
                .px(px(10.))
                .text_size(px(11.))
                .text_color(rgb(DIM))
                .child(metadata.join(" · ")),
        );
    if let Some(badge) = badge {
        card = card.child(
            div()
                .px(px(10.))
                .py(px(5.))
                .text_size(px(11.))
                .text_color(rgb(ACCENT))
                .child(if show_listed_actions {
                    badge
                } else {
                    format!("✓ {badge}")
                }),
        );
    }
    if entry.is_none() || show_listed_actions {
        let mut actions = div().flex().flex_wrap().gap(px(4.)).p(px(8.)).mt_auto();
        for (status, label) in [
            ("CURRENT", "Watching"),
            ("PLANNING", "Plan to watch"),
            ("COMPLETED", "Completed"),
        ] {
            let selected = entry.as_ref().is_some_and(|entry| entry.status == status);
            let identity = entry.as_ref().map(ListEntry::identity);
            let media = media.clone();
            let weak = weak.clone();
            let origin = origin.clone();
            actions = actions.child(
                button(format!("media-{id}-{status}"), label, adding)
                    .bg(rgb(if selected { ACCENT } else { PANEL_2 }))
                    .border_color(rgb(if selected { ACCENT } else { PANEL_2 }))
                    .text_color(rgb(if selected { BASE } else { INK }))
                    .text_size(px(12.))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(3.))
                    .capture_key_down({
                        let weak = weak.clone();
                        let media = media.clone();
                        let identity = identity.clone();
                        let origin = origin.clone();
                        move |event: &gpui::KeyDownEvent, window, app| {
                            let stroke = &event.keystroke;
                            if !stroke.modifiers.modified()
                                && matches!(stroke.key.as_str(), "enter" | "space" | " ")
                            {
                                app.stop_propagation();
                                if event.is_held {
                                    return;
                                }
                                let _ = weak.update(app, |this, cx| {
                                    this.change_discovery_status(
                                        media.clone(),
                                        identity.clone(),
                                        status,
                                        origin.clone(),
                                        window,
                                        cx,
                                    )
                                });
                            }
                        }
                    })
                    .on_click(move |_, window, app| {
                        let _ = weak.update(app, |this, cx| {
                            this.change_discovery_status(
                                media.clone(),
                                identity.clone(),
                                status,
                                origin.clone(),
                                window,
                                cx,
                            )
                        });
                    }),
            );
        }
        card = card.child(actions);
    }
    card.child(div().w_full().h(px(2.)).bg(rgb(RUST)))
        .into_any()
}

#[cfg(all(test, feature = "fixture-runtime"))]
pub(super) fn catalog_fixture(id: i64, title: &str, episodes: i64) -> serde_json::Value {
    serde_json::json!({
        "id": id, "idMal": null,
        "title": {"romaji": title, "english": null, "native": null},
        "coverImage": null, "episodes": episodes, "format": null,
        "status": null, "averageScore": null, "season": null, "seasonYear": null,
        "description": null, "nextAiringEpisode": null
    })
}

#[cfg(all(test, feature = "fixture-runtime"))]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn cancelled_search_resumes_without_accepting_a_duplicate_terminal_page(
        tc: &mut TestAppContext,
    ) {
        use super::super::fixture_server::{child_gate, serve};
        use super::super::workspace_tests::{prompt_restore_tests::signed_in_fixture, settle};
        use serde_json::json;
        use std::time::{Duration, Instant};

        const CHILD: &str = "KURISU_RESUME_SEARCH_CHILD";
        if child_gate(CHILD).is_none() {
            let mut pages = [
                (1, 9, true),
                (2, 10, false),
                (2, 9, false),
                (2, 11, false),
                (1, 9, true),
                (2, 10, true),
                (2, 11, true),
                (3, 10, false),
                (1, 9, true),
                (1, 10, true),
                (1, 0, true),
                (2, 10, false),
            ]
            .into_iter();
            serve(
                std::thread::current().name().unwrap(),
                CHILD,
                "KURISU_FIXTURE_GRAPHQL",
                |mut http, _| {
                    let (page, id, more) = pages.next().unwrap();
                    assert_eq!(http.json()["variables"]["page"], page);
                    http.reply_json(
                        200,
                        json!({"data":{"Page":{
                            "media":[catalog_fixture(id, "Series", if page == 2 && id == 9 { 20 } else { 12 })],
                            "pageInfo":{"currentPage":page,"hasNextPage":more}
                        }}}),
                    )
                    .unwrap();
                },
            );
            assert!(pages.next().is_none());
            return;
        }
        let (core, runtime, user) = signed_in_fixture(None);
        let (view, cx) =
            tc.add_window_view(|win, cx| Workspace::new_with_session_restore(core, win, cx, false));
        let wait = |cx: &mut gpui::VisualTestContext| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while view.read_with(cx, |w, _| w.search.searching) {
                assert!(Instant::now() < deadline);
                settle(cx, &runtime);
            }
        };
        view.update_in(cx, |w, win, cx| {
            w.profile = Some(user);
            w.route = Route::Search;
            w.enter_search(win, cx);
            w.search.query = "Series".into();
        });
        let wait_for_core = |w: &Workspace| {
            let page = &w.read_aborts["search"][0];
            // Cancel after core accepted the page, before the UI receives it.
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(4), async {
                    while !page.is_finished() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap();
            });
        };
        for terminal in [true, false] {
            view.update_in(cx, |w, win, cx| w.run_search(false, win, cx));
            wait(cx);
            view.update_in(cx, |w, win, cx| {
                assert!(w.search.error.is_empty(), "{}", w.search.error);
                w.run_search(true, win, cx);
                wait_for_core(w);
                w.leave_search();
                w.enter_search(win, cx);
            });
            wait(cx);
            view.update_in(cx, |w, win, cx| {
                if terminal {
                    assert!(w.search.error.contains("repeated"), "{}", w.search.error);
                    assert_eq!(w.search.page, 1);
                    assert_eq!(w.search.results.len(), 1);
                    assert_eq!(
                        runtime.block_on(w.core.get_media(9)).unwrap().episodes,
                        Some(12)
                    );
                } else {
                    assert!(w.search.error.is_empty(), "{}", w.search.error);
                    assert_eq!(w.search.page, 2);
                    assert_eq!(w.search.results[1].id, 11);
                }
                assert!(w.search.has_more);
                w.run_search(true, win, cx);
            });
            wait(cx);
            view.read_with(cx, |w, _| {
                assert_eq!(w.search.page, if terminal { 2 } else { 3 });
                assert!(
                    !w.search.has_more && w.search.error.is_empty(),
                    "{}",
                    w.search.error
                );
                assert_eq!(
                    w.search
                        .results
                        .iter()
                        .map(|media| media.id)
                        .collect::<Vec<_>>(),
                    if terminal {
                        vec![9, 11]
                    } else {
                        vec![9, 11, 10]
                    }
                );
            });
        }
        view.update_in(cx, |w, win, cx| w.run_search(false, win, cx));
        wait(cx);
        view.update_in(cx, |w, win, cx| {
            w.run_search(false, win, cx);
            wait_for_core(w);
            w.leave_search();
            w.enter_search(win, cx);
        });
        wait(cx);
        view.update_in(cx, |w, win, cx| {
            assert!(!w.search.error.is_empty());
            assert_eq!(w.search.results[0].id, 9);
            w.run_search(true, win, cx);
        });
        wait(cx);
        view.read_with(cx, |w, _| {
            assert!(w.search.error.is_empty(), "{}", w.search.error);
            assert_eq!(w.search.page, 2);
            assert_eq!(
                w.search.results.iter().map(|m| m.id).collect::<Vec<_>>(),
                [9, 10]
            );
        });
    }

    #[gpui::test]
    fn filtered_search_pages_keep_results_and_retry_the_same_page(tc: &mut TestAppContext) {
        use super::super::fixture_server::{child_gate, serve};
        use super::super::workspace_tests::{prompt_restore_tests::signed_in_fixture, settle};
        use serde_json::json;
        use std::time::{Duration, Instant};

        const CHILD: &str = "KURISU_FILTERED_SEARCH_CHILD";
        let Some(gate) = child_gate(CHILD) else {
            let mut held = None;
            let mut attempts = 0;
            serve(
                std::thread::current().name().unwrap(),
                CHILD,
                "KURISU_FIXTURE_GRAPHQL",
                |mut http, child| {
                    let request = http.json();
                    if request["variables"]["page"] == 2 {
                        attempts += 1;
                        if attempts < 3 {
                            held = Some(http);
                            std::fs::write(child.gate.with_extension("waiting"), []).unwrap();
                            return;
                        }
                    } else {
                        assert!(
                            request["query"].as_str().unwrap().contains("relations"),
                            "{request}"
                        );
                        http.reply_json(
                            404,
                            json!({"errors":[{"message":"Not Found","status":404}]}),
                        )
                        .unwrap();
                        child.wait_for_gate();
                        std::fs::remove_file(&child.gate).unwrap();
                        http = held.take().unwrap();
                    }
                    let mut media = vec![catalog_fixture(
                        if attempts < 3 { 10 } else { 11 },
                        "New",
                        12,
                    )];
                    if attempts == 2 {
                        media.push(catalog_fixture(9, "Unaccepted", 12));
                    } else if attempts == 3 {
                        media.push(catalog_fixture(9, "Updated", 12));
                    }
                    http.reply_json(
                        200,
                        json!({"data":{"Page":{
                            "media":media,
                            "pageInfo":{"currentPage":2,"hasNextPage":attempts == 2}
                        }}}),
                    )
                    .unwrap();
                },
            );
            assert_eq!(attempts, 3);
            return;
        };
        let (core, runtime, user) = signed_in_fixture(None);
        let (view, cx) = tc.add_window_view(|win, cx| {
            Workspace::new_with_session_restore(core.clone(), win, cx, false)
        });
        view.update_in(cx, |w, win, cx| {
            w.stop_event_subscription();
            w.profile = Some(user);
            w.route = Route::Search;
            w.search.submitted = "Series".into();
            w.search.results.push(Media {
                id: 9,
                title_english: Some("Original".into()),
                ..Default::default()
            });
            w.search.page = 1;
            w.search.has_more = true;
            w.search.searched = true;
            w.enter_search(win, cx);
        });
        cx.run_until_parked();
        for attempt in 1..=3 {
            view.update_in(cx, |w, win, cx| w.run_search(true, win, cx));
            let deadline = Instant::now() + Duration::from_secs(4);
            if attempt < 3 {
                let waiting = gate.with_extension("waiting");
                while !waiting.exists() {
                    assert!(Instant::now() < deadline);
                    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
                }
                std::fs::remove_file(waiting).unwrap();
                let error = runtime.block_on(core.get_media_detail(10)).unwrap_err();
                assert!(error.contains("no longer has this anime"), "{error}");
                std::fs::write(&gate, []).unwrap();
            }
            while view.read_with(cx, |w, _| w.search.searching) {
                assert!(Instant::now() < deadline);
                settle(cx, &runtime);
            }
            view.read_with(cx, |w, _| {
                assert_eq!(w.search.submitted, "Series");
                assert_eq!(w.search.has_more, attempt < 3);
                assert_eq!(w.search.page, if attempt < 3 { 1 } else { 2 });
                assert_eq!(
                    w.search.error.is_empty(),
                    attempt == 3,
                    "{}",
                    w.search.error
                );
                if attempt < 3 {
                    assert_eq!(w.search.results.len(), 1);
                    assert_eq!(w.search.results[0].display_title(), "Original");
                } else {
                    assert_eq!(w.search.results.len(), 2);
                    assert_eq!(w.search.results[0].display_title(), "Updated");
                    assert_eq!(w.search.results[1].id, 11);
                }
            });
        }
    }

    #[gpui::test]
    fn malformed_search_pages_preserve_results_and_retry_position(tc: &mut TestAppContext) {
        use super::super::fixture_server::{child_gate, serve};
        use super::super::workspace_tests::{prompt_restore_tests::signed_in_fixture, settle};
        use serde_json::json;
        use std::time::{Duration, Instant};

        const CHILD: &str = "KURISU_MALFORMED_SEARCH_CHILD";
        if child_gate(CHILD).is_none() {
            let mut requests = [
                ("Original", 1, Some(9), true),
                ("Original", 2, None, true),
                ("Original", 2, Some(10), false),
                ("Replacement", 1, None, false),
                ("Replacement", 1, Some(11), false),
            ]
            .into_iter();
            serve(
                std::thread::current().name().unwrap(),
                CHILD,
                "KURISU_FIXTURE_GRAPHQL",
                |mut http, _| {
                    let (term, page, id, more) = requests.next().expect("unexpected search");
                    let request = http.json();
                    assert_eq!(request["variables"]["search"], term);
                    assert_eq!(request["variables"]["page"], page);
                    let media = id.map(|id| catalog_fixture(id, term, 12));
                    http.reply_json(
                        200,
                        json!({"data":{"Page":{"media":[media],"pageInfo":{"currentPage":page,"hasNextPage":more}}}}),
                    )
                    .unwrap();
                },
            );
            assert!(requests.next().is_none());
            return;
        }

        let (core, runtime, user) = signed_in_fixture(None);
        let (workspace, cx) = tc.add_window_view(|window, cx| {
            Workspace::new_with_session_restore(core, window, cx, false)
        });
        workspace.update_in(cx, |w, window, cx| {
            w.profile = Some(user);
            w.route = Route::Search;
            w.enter_search(window, cx);
        });
        for (term, more, failed, page, has_more, expected_ids) in [
            ("Original", false, false, 1, true, &[9][..]),
            ("Original", true, true, 1, true, &[9][..]),
            ("Original", true, false, 2, false, &[9, 10][..]),
            ("Replacement", false, true, 2, false, &[9, 10][..]),
            ("Replacement", false, false, 1, false, &[11][..]),
        ] {
            workspace.update_in(cx, |w, window, cx| {
                w.search.query = term.into();
                w.run_search(more, window, cx);
                assert!(w.search.searching);
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while workspace.read_with(cx, |w, _| w.search.searching) {
                assert!(Instant::now() < deadline, "search did not finish");
                settle(cx, &runtime);
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            }
            workspace.read_with(cx, |w, _| {
                assert_eq!(!w.search.error.is_empty(), failed, "{}", w.search.error);
                assert_eq!(w.search.page, page);
                assert_eq!(w.search.has_more, has_more);
                assert_eq!(
                    w.search
                        .results
                        .iter()
                        .map(|media| media.id)
                        .collect::<Vec<_>>(),
                    expected_ids
                );
                assert_eq!(w.search.submitted, if failed { "Original" } else { term });
            });
        }
    }
}
