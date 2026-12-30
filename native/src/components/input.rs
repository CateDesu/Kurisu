// Adapted from gpui-unofficial 1.27.0 examples/input.rs.
// Copyright 2022 - 2025 Zed Industries, Inc. Licensed under Apache-2.0.
// See the bundled dependency license for the full terms.
use std::{borrow::Cow, cell::Cell, ops::Range, rc::Rc};

use gpui::accesskit::{ActionData, Node, NodeId, TextPosition, TextSelection};
use gpui::{
    AccessibleAction, App, Bounds, ClipboardItem, Context, CursorStyle, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, Role, SharedString, Style, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, actions, div, fill, hsla, point, prelude::*, px, relative,
    rgb, rgba, size,
};
use unicode_segmentation::*;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
        Submit,
        Enter,
    ]
);

pub struct TextInput {
    masked: bool,
    multiline: bool,
    disabled: bool,
    framed: bool,
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    accessible_label: Option<SharedString>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_lines: Vec<WrappedLine>,
    last_display: String,
    last_visual_lines: usize,
    last_line_height: Pixels,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
    scroll: gpui::ScrollHandle,
    follow_caret: bool,
    ime_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

#[derive(Clone)]
struct AccessibleText {
    text: String,
    anchor: usize,
    focus: usize,
    disabled: bool,
}

impl AccessibleText {
    fn run_node(&self) -> Node {
        let mut run = Node::new(Role::TextRun);
        run.set_value(self.text.clone());
        run.set_character_lengths(
            self.text
                .chars()
                .map(|ch| ch.len_utf8() as u8)
                .collect::<Vec<_>>(),
        );
        run
    }

    fn selection(&self, run_id: NodeId) -> TextSelection {
        TextSelection {
            anchor: TextPosition {
                node: run_id,
                character_index: self.anchor,
            },
            focus: TextPosition {
                node: run_id,
                character_index: self.focus,
            },
        }
    }

    fn write_parent(&self, parent: &mut Node, run_id: NodeId) {
        parent.set_text_selection(self.selection(run_id));
        if self.disabled {
            parent.set_disabled();
            parent.set_read_only();
        }
    }
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("TextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("TextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("TextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("enter", Enter, Some("TextInput")),
        KeyBinding::new("ctrl-enter", Submit, Some("TextInput")),
    ]);
}

#[derive(Clone, Debug, PartialEq)]
pub enum TextInputEvent {
    Changed(String),
    Submitted,
}

impl EventEmitter<TextInputEvent> for TextInput {}

pub(crate) fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

impl TextInput {
    fn sanitize_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.multiline {
            normalize_line_endings(text)
        } else if text.contains(['\r', '\n']) {
            Cow::Owned(text.replace(['\r', '\n'], " "))
        } else {
            Cow::Borrowed(text)
        }
    }

    // IME selection offsets are relative to raw text before CRLF collapse.
    fn map_sanitized_utf16_offset(
        &self,
        raw_text: &str,
        sanitized_len_utf16: usize,
        raw_utf16: usize,
    ) -> usize {
        if !self.multiline {
            return raw_utf16.min(sanitized_len_utf16);
        }
        let mut raw_pos = 0;
        let mut sanitized_pos = 0;
        let mut chars = raw_text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
                if raw_utf16 < raw_pos + 2 {
                    return sanitized_pos;
                }
                raw_pos += 2;
                sanitized_pos += 1;
                continue;
            }
            let len_utf16 = ch.len_utf16();
            if raw_utf16 < raw_pos + len_utf16 {
                return sanitized_pos + (raw_utf16 - raw_pos);
            }
            raw_pos += len_utf16;
            sanitized_pos += len_utf16;
        }
        sanitized_pos
    }

    pub fn new(
        value: impl Into<String>,
        placeholder: impl Into<String>,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let content: String = value.into();
        let len = content.len();
        Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            content: content.into(),
            placeholder: placeholder.into().into(),
            accessible_label: None,
            selected_range: len..len,
            selection_reversed: false,
            marked_range: None,
            last_lines: Vec::new(),
            last_display: String::new(),
            last_visual_lines: 1,
            last_line_height: px(22.),
            last_bounds: None,
            scroll_x: px(0.),
            scroll: gpui::ScrollHandle::new(),
            follow_caret: false,
            ime_bounds: None,
            is_selecting: false,
            masked: false,
            multiline: false,
            disabled: false,
            framed: true,
        }
    }

    pub fn without_frame(mut self) -> Self {
        self.framed = false;
        self
    }

    pub fn value(&self) -> &str {
        &self.content
    }
    pub fn set_accessible_label(&mut self, label: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.accessible_label = Some(label.into());
        cx.notify();
    }
    pub fn set_value(&mut self, value: impl Into<String>, cx: &mut Context<Self>) {
        let content = value.into();
        let content = self.sanitize_text(&content);
        if self.content.as_ref() == content.as_ref() {
            return;
        }
        let content = content.into_owned();
        let len = content.len();
        self.content = content.into();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.is_selecting = false;
        self.marked_range = None;
        self.last_lines.clear();
        self.last_display.clear();
        self.follow_caret = true;
        cx.notify();
    }
    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        cx.notify();
    }
    pub fn set_multiline(&mut self, multiline: bool, cx: &mut Context<Self>) {
        self.multiline = multiline;
        let sanitized = self.sanitize_text(&self.content).into_owned();
        if self.content.as_ref() != sanitized.as_str() {
            let len = sanitized.len();
            self.content = sanitized.into();
            self.selected_range = len..len;
            self.selection_reversed = false;
            self.is_selecting = false;
            self.marked_range = None;
            self.last_lines.clear();
            self.last_display.clear();
        }
        cx.notify();
    }
    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        if self.disabled == disabled {
            return;
        }
        self.disabled = disabled;
        if disabled {
            self.is_selecting = false;
        }
        self.focus_handle = self.focus_handle.clone().tab_stop(!disabled);
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled {
            cx.emit(TextInputEvent::Submitted);
        }
    }

    fn enter(&mut self, _: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.multiline {
            self.replace_text_in_range(None, "\n", window, cx);
        } else {
            cx.emit(TextInputEvent::Submitted);
        }
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx)
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx)
        }
        let range = self.range_to_utf16(&self.selected_range);
        self.marked_range = None;
        self.replace_text_in_range(Some(range), "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx)
        }
        let range = self.range_to_utf16(&self.selected_range);
        self.marked_range = None;
        self.replace_text_in_range(Some(range), "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        self.is_selecting = true;
        window.request_virtual_keyboard();

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.disabled && self.is_selecting {
            if event.pressed_button != Some(MouseButton::Left) {
                self.is_selecting = false;
                return;
            }
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }
    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && !self.masked && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            let range = self.range_to_utf16(&self.selected_range);
            self.marked_range = None;
            self.replace_text_in_range(Some(range), "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.follow_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn display_text(&self) -> String {
        if self.content.is_empty() {
            self.placeholder.to_string()
        } else if self.masked {
            "•".repeat(self.content.chars().count())
        } else {
            self.content.to_string()
        }
    }

    fn accessible_text(&self) -> AccessibleText {
        let text = if self.masked {
            "•".repeat(self.content.chars().count())
        } else {
            self.content.to_string()
        };
        let (anchor, focus) = if self.selection_reversed {
            (self.selected_range.end, self.selected_range.start)
        } else {
            (self.selected_range.start, self.selected_range.end)
        };
        AccessibleText {
            text,
            anchor: utf8_to_codepoint(&self.content, anchor),
            focus: utf8_to_codepoint(&self.content, focus),
            disabled: self.disabled,
        }
    }

    fn accessible_role(&self) -> Role {
        if self.masked {
            Role::PasswordInput
        } else if self.multiline {
            Role::MultilineTextInput
        } else {
            Role::TextInput
        }
    }

    fn accessible_name(&self) -> SharedString {
        self.accessible_label
            .clone()
            .unwrap_or_else(|| self.placeholder.clone())
    }

    fn accessible_value(&self) -> SharedString {
        if self.masked {
            "".into()
        } else {
            self.content.clone()
        }
    }

    fn set_accessible_selection(
        &mut self,
        selection: &TextSelection,
        run_id: NodeId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || selection.anchor.node != run_id || selection.focus.node != run_id {
            return;
        }
        let anchor = codepoint_to_utf8(&self.content, selection.anchor.character_index);
        let focus = codepoint_to_utf8(&self.content, selection.focus.character_index);
        self.selected_range = anchor.min(focus)..anchor.max(focus);
        self.selection_reversed = focus < anchor;
        self.follow_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn set_accessible_value(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let length = self.content.encode_utf16().count();
        self.replace_text(Some(0..length), value, window, cx);
    }

    fn replace_text(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sanitized = self.sanitize_text(new_text);
        let new_text = sanitized.as_ref();
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.follow_caret = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(TextInputEvent::Changed(self.content.to_string()));
        cx.notify();
    }

    fn painted_caret(&self, index: usize) -> Option<Bounds<Pixels>> {
        caret_bounds(
            &self.last_lines,
            &self.last_display,
            self.display_offset(index),
            scrolled_bounds(self.last_bounds?, self.scroll_x),
            self.last_line_height,
        )
    }

    fn follow_multiline_caret(&mut self, window: &Window) {
        if !self.multiline || !self.follow_caret {
            return;
        }
        self.follow_caret = false;
        let Some(caret) = self.painted_caret(self.cursor_offset()) else {
            return;
        };
        let viewport = self.scroll.bounds();
        let offset = self.scroll.offset();
        let delta = (viewport.top() - caret.top()).max(px(0.))
            + (viewport.bottom() - caret.bottom()).min(px(0.));
        let y = (offset.y + delta).clamp(-self.scroll.max_offset().y, px(0.));
        if y != offset.y {
            self.scroll.set_offset(point(offset.x, y));
            window.request_animation_frame();
        }
    }

    fn candidate_bounds(&self) -> Option<Bounds<Pixels>> {
        let Some(marked) = &self.marked_range else {
            return self.painted_caret(self.cursor_offset());
        };
        gpui::PlatformInputHandler::compute_ime_candidate_bounds(
            Some(self.range_to_utf16(marked)),
            &UTF16Selection {
                range: self.range_to_utf16(&self.selected_range),
                reversed: self.selection_reversed,
            },
            |range| self.painted_caret(self.offset_from_utf16(range.start)),
        )
    }

    fn display_offset(&self, source_offset: usize) -> usize {
        if self.masked {
            self.content[..source_offset.min(self.content.len())]
                .chars()
                .count()
                * "•".len()
        } else {
            source_offset.min(self.content.len())
        }
    }

    fn source_offset(&self, display_offset: usize) -> usize {
        if self.masked {
            self.content
                .char_indices()
                .nth(display_offset / "•".len())
                .map(|(index, _)| index)
                .unwrap_or(self.content.len())
        } else {
            display_offset.min(self.content.len())
        }
    }

    fn line_and_offset(display: &str, offset: usize) -> (usize, usize) {
        let mut start = 0;
        for (line, segment) in display.split('\n').enumerate() {
            let end = start + segment.len();
            if offset <= end {
                return (line, offset.saturating_sub(start));
            }
            start = end + 1;
        }
        (0, 0)
    }

    fn display_index_for_point(&self, position: Point<Pixels>) -> Option<usize> {
        let bounds = scrolled_bounds(self.last_bounds?, self.scroll_x);
        if self.last_lines.is_empty() || self.last_display != self.display_text() {
            return None;
        }
        let mut top = bounds.top();
        let mut start = 0;
        for (index, line) in self.last_lines.iter().enumerate() {
            let height = line.size(self.last_line_height).height;
            if position.y < top + height || index + 1 == self.last_lines.len() {
                if position.y >= top + height {
                    return Some(start + line.len());
                }
                let local = point(position.x - bounds.left(), position.y - top);
                let offset = line
                    .closest_index_for_position(local, self.last_line_height)
                    .unwrap_or_else(|offset| offset);
                return Some(start + offset);
            }
            top += height;
            start += line.len() + 1;
        }
        None
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        self.display_index_for_point(position)
            .map(|offset| self.source_offset(offset))
            .unwrap_or(0)
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.follow_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        utf16_to_utf8(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        utf8_to_utf16(&self.content, offset)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        start.min(end)..start.max(end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        previous_grapheme(&self.content, offset)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        next_grapheme(&self.content, offset)
    }
}

fn utf16_to_utf8(text: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        if utf16 >= offset {
            break;
        }
        utf16 += ch.len_utf16();
        utf8 += ch.len_utf8();
    }
    utf8
}

fn utf8_to_utf16(text: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        if utf8 >= offset {
            break;
        }
        utf8 += ch.len_utf8();
        utf16 += ch.len_utf16();
    }
    utf16
}

fn utf8_to_codepoint(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    text[..offset].chars().count()
}

fn codepoint_to_utf8(text: &str, offset: usize) -> usize {
    text.char_indices()
        .nth(offset)
        .map_or(text.len(), |(index, _)| index)
}

fn previous_grapheme(text: &str, offset: usize) -> usize {
    text.grapheme_indices(true)
        .rev()
        .find_map(|(index, _)| (index < offset).then_some(index))
        .unwrap_or(0)
}

fn next_grapheme(text: &str, offset: usize) -> usize {
    text.grapheme_indices(true)
        .find_map(|(index, _)| (index > offset).then_some(index))
        .unwrap_or(text.len())
}

fn scrolled_bounds(mut bounds: Bounds<Pixels>, scroll_x: Pixels) -> Bounds<Pixels> {
    bounds.origin.x -= scroll_x;
    bounds
}

fn caret_bounds(
    lines: &[WrappedLine],
    display: &str,
    offset: usize,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Option<Bounds<Pixels>> {
    let (line_index, local_offset) = TextInput::line_and_offset(display, offset);
    let line = lines.get(line_index)?;
    let preceding_height = lines[..line_index]
        .iter()
        .map(|line| line.size(line_height).height)
        .fold(Pixels::ZERO, |sum, height| sum + height);
    let position = line.position_for_index(local_offset, line_height)?;
    Some(Bounds::new(
        point(
            bounds.left() + position.x,
            bounds.top() + preceding_height + position.y,
        ),
        size(px(2.), line_height),
    ))
}

fn selection_rects(
    lines: &[WrappedLine],
    range: Range<usize>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Vec<Bounds<Pixels>> {
    let mut rectangles = Vec::new();
    let mut text_start = 0;
    let mut top = bounds.top();
    for line in lines {
        let text_end = text_start + line.len();
        let selection_start = range.start.max(text_start).min(text_end) - text_start;
        let selection_end = range.end.max(text_start).min(text_end) - text_start;
        if selection_start < selection_end {
            let mut boundaries = vec![0];
            for boundary in line.wrap_boundaries() {
                if let Some(glyph) = line
                    .runs()
                    .get(boundary.run_ix)
                    .and_then(|run| run.glyphs.get(boundary.glyph_ix))
                {
                    boundaries.push(glyph.index);
                }
            }
            boundaries.push(line.len());
            for (visual_row, pair) in boundaries.windows(2).enumerate() {
                let from = selection_start.max(pair[0]);
                let to = selection_end.min(pair[1]);
                if from >= to {
                    continue;
                }
                let x_start = if from == pair[0] {
                    Pixels::ZERO
                } else {
                    line.position_for_index(from, line_height)
                        .map_or(Pixels::ZERO, |position| position.x)
                };
                let x_end = line
                    .position_for_index(to, line_height)
                    .map_or(Pixels::ZERO, |position| position.x);
                let row_top = top + line_height * visual_row as f32;
                rectangles.push(Bounds::from_corners(
                    point(bounds.left() + x_start, row_top),
                    point(bounds.left() + x_end.max(x_start), row_top + line_height),
                ));
            }
        }
        text_start = text_end + 1;
        top += line.size(line_height).height;
    }
    rectangles
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.masked {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || !self.focus_handle.is_focused(window) {
            return;
        }
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = range_utf16.end < range_utf16.start;
        self.follow_caret = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || !self.focus_handle.is_focused(window) {
            return;
        }
        self.marked_range = None;
        self.follow_caret = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || !self.focus_handle.is_focused(window) {
            return;
        }
        self.replace_text(range_utf16, new_text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || !self.focus_handle.is_focused(window) {
            return;
        }
        let raw_text = new_text;
        let sanitized = self.sanitize_text(raw_text);
        let new_text = sanitized.as_ref();
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        if let Some(selected) = new_selected_range_utf16 {
            let insertion_start_utf16 = self.offset_to_utf16(range.start);
            let sanitized_len_utf16 = new_text.encode_utf16().count();
            let mapped_start =
                self.map_sanitized_utf16_offset(raw_text, sanitized_len_utf16, selected.start);
            let mapped_end =
                self.map_sanitized_utf16_offset(raw_text, sanitized_len_utf16, selected.end);
            let start = self.offset_from_utf16(insertion_start_utf16 + mapped_start);
            let end = self.offset_from_utf16(insertion_start_utf16 + mapped_end);
            self.selected_range = start.min(end)..start.max(end);
            self.selection_reversed = end < start;
        } else {
            let end = range.start + new_text.len();
            self.selected_range = end..end;
            self.selection_reversed = false;
        }

        self.follow_caret = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(TextInputEvent::Changed(self.content.to_string()));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.last_display != self.display_text() {
            // Retry a prepaint IME query even if the marked start stays put.
            self.ime_bounds = None;
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        let start = self.display_offset(range.start);
        let end = self.display_offset(range.end);
        let bounds = scrolled_bounds(bounds, self.scroll_x);
        if start == end {
            return caret_bounds(
                &self.last_lines,
                &self.last_display,
                start,
                bounds,
                self.last_line_height,
            );
        }
        let rectangles =
            selection_rects(&self.last_lines, start..end, bounds, self.last_line_height);
        let first = rectangles.first()?;
        let mut left = first.left();
        let mut top = first.top();
        let mut right = first.right();
        let mut bottom = first.bottom();
        for rect in rectangles.iter().skip(1) {
            left = left.min(rect.left());
            top = top.min(rect.top());
            right = right.max(rect.right());
            bottom = bottom.max(rect.bottom());
        }
        Some(Bounds::from_corners(point(left, top), point(right, bottom)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        if self.last_display != self.display_text() {
            return Vec::new();
        }
        let range = self.range_from_utf16(&range_utf16);
        let display_range = self.display_offset(range.start)..self.display_offset(range.end);
        if display_range.is_empty() {
            return self
                .bounds_for_range(range_utf16, bounds, window, cx)
                .into_iter()
                .collect();
        }
        selection_rects(
            &self.last_lines,
            display_range,
            scrolled_bounds(bounds, self.scroll_x),
            self.last_line_height,
        )
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.display_index_for_point(point)
            .map(|offset| self.offset_to_utf16(self.source_offset(offset)))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    lines: Vec<WrappedLine>,
    display: String,
    scroll_x: Pixels,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        // Keep the scroll range until shaping supplies the new wrapped height.
        let line_count = if input.multiline {
            input.last_visual_lines
        } else {
            1
        };
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = (window.line_height() * line_count as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let display = input.display_text();
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let color = if input.content.is_empty() {
            hsla(0., 0., 0.7, 0.7)
        } else {
            style.color
        };
        let run = TextRun {
            len: display.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked) = input.marked_range.as_ref() {
            let start = input.display_offset(marked.start);
            let end = input.display_offset(marked.end);
            vec![
                TextRun {
                    len: start,
                    ..run.clone()
                },
                TextRun {
                    len: end - start,
                    underline: Some(UnderlineStyle {
                        color: Some(color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display.len() - end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect::<Vec<_>>()
        } else {
            vec![run]
        };
        let wrap_width =
            (input.multiline && bounds.size.width > px(1.)).then_some(bounds.size.width);
        let lines: Vec<_> = window
            .text_system()
            .shape_text(display.clone().into(), font_size, &runs, wrap_width, None)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let offset = input.display_offset(input.cursor_offset());
        let caret = caret_bounds(&lines, &display, offset, bounds, line_height);
        let mut scroll_x = Pixels::ZERO;
        if !input.multiline
            && let (Some(caret), Some(line)) = (caret, lines.first())
        {
            let max_scroll = line.size(line_height).width + caret.size.width - bounds.size.width;
            scroll_x = input
                .scroll_x
                .max(caret.right() - bounds.right())
                .min(caret.left() - bounds.left())
                .min(max_scroll)
                .max(Pixels::ZERO);
        }
        let bounds = scrolled_bounds(bounds, scroll_x);
        let cursor =
            caret.map(|caret| fill(scrolled_bounds(caret, scroll_x), rgb(crate::theme::ACCENT)));
        let mut selection = Vec::new();
        if !input.selected_range.is_empty() {
            let first = input.display_offset(input.selected_range.start);
            let last = input.display_offset(input.selected_range.end);
            selection.extend(
                selection_rects(&lines, first..last, bounds, line_height)
                    .into_iter()
                    .map(|bounds| fill(bounds, rgba(0x613f3080))),
            );
        }
        PrepaintState {
            lines,
            display,
            scroll_x,
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.input.read(cx);
        let focused = !input.disabled && input.focus_handle.is_focused(window);
        if focused {
            window.handle_input(
                &input.focus_handle,
                ElementInputHandler::new(bounds, self.input.clone()),
                cx,
            );
        }
        let line_height = window.line_height();
        let clip = (!input.multiline).then_some(gpui::ContentMask { bounds });
        window.with_content_mask(clip, |window| {
            for selection in prepaint.selection.drain(..) {
                window.paint_quad(selection);
            }
            let mut top = bounds.top();
            for line in &prepaint.lines {
                line.paint(
                    point(bounds.left() - prepaint.scroll_x, top),
                    line_height,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .unwrap();
                top += line.size(line_height).height;
            }
            if focused && let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        });
        self.input.update(cx, |input, _| {
            let visual_lines = prepaint
                .lines
                .iter()
                .map(|line| line.wrap_boundaries().len() + 1)
                .sum::<usize>()
                .max(1);
            let resized = input.last_visual_lines != visual_lines;
            if resized {
                input.last_visual_lines = visual_lines;
                window.request_animation_frame();
            }
            input.last_lines = std::mem::take(&mut prepaint.lines);
            input.last_display = prepaint.display.clone();
            input.last_line_height = line_height;
            input.last_bounds = Some(bounds);
            input.scroll_x = prepaint.scroll_x;
            if !resized {
                input.follow_multiline_caret(window);
            }
            let candidate = focused.then(|| input.candidate_bounds()).flatten();
            if input.ime_bounds != candidate {
                input.ime_bounds = candidate;
                if focused {
                    window.invalidate_character_coordinates();
                }
            }
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let accessible = self.accessible_text();
        let run_id = Rc::new(Cell::new(None));
        let selection_run_id = run_id.clone();
        let selection_input = cx.entity().downgrade();
        let value_input = cx.entity().downgrade();
        let disabled = self.disabled;
        div()
            .flex()
            .id("text-input")
            .role(self.accessible_role())
            .aria_label(self.accessible_name())
            .aria_value(self.accessible_value())
            .aria_placeholder(self.placeholder.clone())
            .a11y_synthetic_children(move |builder| {
                let id = builder.synthetic_node_id("content");
                run_id.set(Some(id));
                builder.push_child(id, accessible.run_node());
                accessible.write_parent(builder.parent_node(), id);
            })
            .when(!disabled, |field| {
                field
                    .tab_stop(true)
                    .track_focus(&self.focus_handle(cx))
                    .on_a11y_action(
                        AccessibleAction::SetTextSelection,
                        move |data, window, cx| {
                            let (Some(ActionData::SetTextSelection(selection)), Some(id)) =
                                (data, selection_run_id.get())
                            else {
                                return;
                            };
                            let _ = selection_input.update(cx, |input, cx| {
                                input.set_accessible_selection(selection, id, window, cx)
                            });
                        },
                    )
                    .on_a11y_action(AccessibleAction::SetValue, move |data, window, cx| {
                        if let Some(ActionData::Value(value)) = data {
                            let _ = value_input.update(cx, |input, cx| {
                                input.set_accessible_value(value, window, cx)
                            });
                        }
                    })
            })
            .key_context("TextInput")
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::enter))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .when(self.framed, |field| {
                field
                    .bg(rgb(crate::theme::PANEL_2))
                    .border_1()
                    .border_color(rgb(crate::theme::EDGE))
                    .focus_visible(|style| style.border_color(rgb(crate::theme::ACCENT)))
            })
            .text_color(rgb(crate::theme::INK))
            .line_height(px(if self.framed { 22. } else { 22.5 }))
            .text_size(px(if self.framed { 14. } else { 15. }))
            .h(px(if self.multiline {
                120.
            } else if self.framed {
                38.
            } else {
                22.5
            }))
            .overflow_y_scroll()
            .when(self.multiline, |field| {
                field.flex_col().track_scroll(&self.scroll)
            })
            .child(
                div()
                    .min_h(px(if self.framed { 38. } else { 22.5 }))
                    .when(self.multiline, |content| content.flex_shrink_0())
                    .w_full()
                    .when(self.framed, |content| {
                        content.p(px(4.)).bg(rgb(crate::theme::PANEL_2))
                    })
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{EntityInputHandler, TestAppContext};

    #[gpui::test]
    fn long_single_line_follows_caret_for_paste_selection_mouse_and_ime(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|win, cx| TextInput::new("", "URL", win, cx));
        cx.simulate_resize(size(px(230.), px(80.)));
        for text in [
            "https://example.invalid/feed?q=long-title-and-more".repeat(4),
            "あいう漢字🙂Wi".repeat(20),
        ] {
            let end = text.encode_utf16().count();
            input.update_in(cx, |input, window, cx| {
                window.focus(&input.focus_handle, cx);
                input.select_all(&SelectAll, window, cx);
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                input.paste(&Paste, window, cx);
            });
            cx.run_until_parked();
            input.update_in(cx, |input, window, cx| {
                let bounds = input.last_bounds.unwrap();
                assert_eq!(input.value(), text);
                assert!(input.scroll_x > px(0.));
                let caret = input
                    .bounds_for_range(end..end, bounds, window, cx)
                    .unwrap();
                assert!((caret.right() - bounds.right()).abs() <= px(1.));
                assert_eq!(
                    input.character_index_for_point(caret.center(), window, cx),
                    Some(end)
                );
                assert_eq!(input.index_for_mouse_position(caret.center()), text.len());
                let last = input.selection_bounds_for_range(end - 1..end, bounds, window, cx);
                assert_eq!(last[0].right(), caret.left());
                input.home(&Home, window, cx);
            });
            cx.run_until_parked();
            input.update_in(cx, |input, window, cx| {
                let bounds = input.last_bounds.unwrap();
                assert_eq!(input.scroll_x, px(0.));
                assert_eq!(
                    input
                        .bounds_for_range(0..0, bounds, window, cx)
                        .unwrap()
                        .left(),
                    bounds.left()
                );
                input.end(&End, window, cx);
            });
            cx.run_until_parked();
            input.update_in(cx, |input, window, cx| {
                let bounds = input.last_bounds.unwrap();
                let pos = bounds.center();
                let expected = input.index_for_mouse_position(pos);
                assert!(expected > text.len() / 2 && expected < text.len());
                assert_eq!(
                    input.character_index_for_point(pos, window, cx),
                    Some(text[..expected].encode_utf16().count())
                );
                input.on_mouse_down(
                    &MouseDownEvent {
                        position: pos,
                        button: MouseButton::Left,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
                assert_eq!(input.cursor_offset(), expected);
                input.select_to(0, window, cx);
            });
            cx.run_until_parked();
            input.read_with(cx, |input, _| {
                assert!(input.selection_reversed && !input.selected_range.is_empty());
                assert_eq!(input.scroll_x, px(0.));
            });
        }
    }

    #[gpui::test]
    fn unfocused_input_accepts_accessibility_values_and_ignores_ime(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|win, cx| TextInput::new("", "URL", win, cx));
        input.update_in(cx, |input, win, cx| {
            win.blur(cx);
            input.set_accessible_value("abc", win, cx);
            input.replace_and_mark_text_in_range(None, "abc", None, win, cx);
            input.replace_text_in_range(None, "def", win, cx);
            assert_eq!(input.value(), "abc");
            assert!(input.marked_range.is_none());
        });
    }

    #[gpui::test]
    fn immediate_preedit_retries_candidate_bounds_after_focus(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|win, cx| {
            let field = TextInput::new("", "Notes", win, cx);
            win.focus(&field.focus_handle, cx);
            field
        });
        cx.run_until_parked();
        let start = input.read_with(cx, |input, _| input.ime_bounds.unwrap());
        assert!(cx.ime_position().is_none());
        cx.update(|win, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "a", Some(0..0), win, cx);
            });
            // Run the focus callback before the preedit redraw.
            assert!(win.simulate_next_frame(cx) > 0);
        });
        assert!(cx.ime_position().is_none());
        cx.run_until_parked();
        cx.update(|win, cx| win.simulate_next_frame(cx));
        assert_eq!(cx.ime_position(), Some(start));
        assert_eq!(cx.update(|win, cx| win.simulate_next_frame(cx)), 0);
    }

    #[gpui::test]
    fn notes_follow_edits_and_selection_but_allow_manual_scroll(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|win, cx| {
            let mut field = TextInput::new("", "Notes", win, cx);
            field.set_multiline(true, cx);
            win.focus(&field.focus_handle, cx);
            field
        });
        cx.simulate_resize(size(px(210.), px(165.)));
        let visible = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            for _ in 0..3 {
                cx.update(|win, cx| win.simulate_next_frame(cx));
                cx.run_until_parked();
            }
            assert_eq!(cx.update(|win, cx| win.simulate_next_frame(cx)), 0);
            let position = cx.ime_position();
            input.read_with(cx, |input, _| {
                let caret = input.painted_caret(input.cursor_offset()).unwrap();
                let viewport = input.scroll.bounds();
                assert!(
                    caret.top() >= viewport.top() && caret.bottom() <= viewport.bottom(),
                    "{caret:?} outside {viewport:?}, scroll {:?}/{:?}",
                    input.scroll.offset(),
                    input.scroll.max_offset()
                );
                assert_eq!(input.ime_bounds, position);
                input.scroll.offset().y
            })
        };
        input.update_in(cx, |input, win, cx| {
            for _ in 0..10 {
                input.enter(&Enter, win, cx);
            }
        });
        assert!(visible(cx) < px(0.));
        input.update_in(cx, |input, win, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("wrapped text ".repeat(100)));
            input.paste(&Paste, win, cx);
        });
        let bottom = visible(cx);
        assert!(bottom < px(-120.));
        let lines = input.read_with(cx, |input, _| input.last_visual_lines);
        input.update_in(cx, |input, win, cx| {
            input.replace_text_in_range(None, "i", win, cx)
        });
        assert_eq!(visible(cx), bottom);
        input.read_with(cx, |input, _| assert_eq!(input.last_visual_lines, lines));
        input.update(cx, |input, cx| {
            input.scroll.set_offset(point(px(0.), px(-15.)));
            cx.notify();
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| assert_eq!(input.scroll.offset().y, px(-15.)));
        input.update_in(cx, |input, win, cx| input.home(&Home, win, cx));
        assert!(visible(cx) >= px(-5.));
        input.update_in(cx, |input, win, cx| input.end(&End, win, cx));
        assert!(visible(cx) < px(-120.));
        input.update_in(cx, |input, win, cx| input.select_to(0, win, cx));
        assert!(visible(cx) >= px(-5.));
        input.update_in(cx, |input, win, cx| {
            input.move_to(0, win, cx);
            input.select_to(input.content.len(), win, cx);
        });
        assert!(visible(cx) < px(-120.));
        input.update_in(cx, |input, win, cx| input.select_all(&SelectAll, win, cx));
        cx.simulate_ime("a", true);
        visible(cx);
        let first = cx.ime_position().unwrap();
        cx.simulate_ime(&"漢字 ".repeat(12), true);
        visible(cx);
        assert!(cx.ime_position().unwrap().top() > first.top());
    }

    #[gpui::test]
    fn multiline_crlf_paste_and_ime_keep_hit_testing_and_editing_clean(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|window, cx| {
            let mut input = TextInput::new("", "Notes", window, cx);
            input.set_multiline(true, cx);
            input
        });
        input.update_in(cx, |input, window, cx| {
            window.focus(&input.focus_handle, cx);
            cx.write_to_clipboard(ClipboardItem::new_string("ab\r\ncd".into()));
            input.paste(&Paste, window, cx);
            assert_eq!(input.value(), "ab\ncd");
        });
        cx.run_until_parked();

        input.update_in(cx, |input, window, cx| {
            let bounds = input.last_bounds.expect("painted bounds");
            let line_zero_right = point(bounds.right(), bounds.top() + input.last_line_height / 2.);
            input.on_mouse_down(
                &MouseDownEvent {
                    position: line_zero_right,
                    button: MouseButton::Left,
                    ..Default::default()
                },
                window,
                cx,
            );
            assert_eq!(input.selected_range, 2..2);

            input.replace_text_in_range(None, "X", window, cx);
            assert_eq!(input.value(), "abX\ncd");
            assert!(!input.value().contains('\r'));

            input.backspace(&Backspace, window, cx);
            assert_eq!(input.value(), "ab\ncd");

            input.delete(&Delete, window, cx);
            assert_eq!(input.value(), "abcd");
            assert!(!input.value().contains('\r'));

            input.replace_and_mark_text_in_range(Some(0..4), "a\r\nb\rc", Some(1..6), window, cx);
            assert_eq!(input.value(), "a\nb\nc");
            assert_eq!(input.marked_range, Some(0..5));
            assert_eq!(input.selected_range, 1..5);
            assert!(!input.selection_reversed);
        });
    }

    #[gpui::test]
    fn reversed_utf16_ranges_and_single_line_ime_newlines_stay_safe(cx: &mut TestAppContext) {
        let (input, cx) =
            cx.add_window_view(|window, cx| TextInput::new("A🙂漢", "Notes", window, cx));
        let reversed = |start, end| Range { start, end };
        input.update_in(cx, |input, window, cx| {
            window.focus(&input.focus_handle, cx);
            let mut actual = None;
            assert_eq!(
                input
                    .text_for_range(reversed(4, 1), &mut actual, window, cx)
                    .as_deref(),
                Some("🙂漢")
            );
            assert_eq!(actual, Some(1..4));

            input.set_selected_text_range(reversed(4, 1), window, cx);
            assert_eq!(input.selected_range, 1.."A🙂漢".len());
            assert!(input.selection_reversed);
            input.copy(&Copy, window, cx);

            input.replace_text_in_range(Some(reversed(4, 1)), "x\r\ny", window, cx);
            assert_eq!(input.value(), "Ax  y");

            input.replace_and_mark_text_in_range(
                Some(reversed(5, 1)),
                "m\nn",
                Some(reversed(3, 1)),
                window,
                cx,
            );
            assert_eq!(input.value(), "Am n");
            assert_eq!(input.marked_range, Some(1..4));
            assert_eq!(input.selected_range, 2..4);
            assert!(input.selection_reversed);
        });
    }

    #[gpui::test]
    fn selection_bounds_rejects_stale_layout_and_disabled_blocks_drag_and_ime_selection(
        cx: &mut TestAppContext,
    ) {
        let (input, cx) =
            cx.add_window_view(|window, cx| TextInput::new("hello world", "Notes", window, cx));
        cx.run_until_parked();
        input.update_in(cx, |input, window, cx| {
            window.focus(&input.focus_handle, cx);
            let bounds = input.last_bounds.expect("painted bounds");
            assert!(
                !input
                    .selection_bounds_for_range(0..5, bounds, window, cx)
                    .is_empty()
            );

            input.replace_text_in_range(Some(0..11), "hi", window, cx);
            assert!(
                input
                    .selection_bounds_for_range(0..2, bounds, window, cx)
                    .is_empty()
            );

            input.selected_range = 1..1;
            input.marked_range = Some(0..2);
            input.is_selecting = true;
            input.set_disabled(true, cx);
            assert!(!input.is_selecting);

            input.on_mouse_move(
                &MouseMoveEvent {
                    position: bounds.origin,
                    ..Default::default()
                },
                window,
                cx,
            );
            input.set_selected_text_range(0..2, window, cx);
            input.unmark_text(window, cx);
            assert_eq!(input.selected_range, 1..1);
            assert_eq!(input.marked_range, Some(0..2));
        });
    }
}
