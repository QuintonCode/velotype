//! Plain-text find bar (Ctrl+F) over the visible text of the document's blocks.

use std::ops::Range;

use gpui::*;

use super::{Block, Editor};
use crate::components::{FindInDocument, FindNext, FindPrevious, FindReplace, UndoCaptureKind};
use crate::components::single_line_input::{InputChanged, SingleLineInput};
use crate::theme::Theme;

/// Open find bar state.
pub(super) struct FindBar {
    /// Query field.
    pub(super) input: Entity<SingleLineInput>,
    /// Replacement field, shown after Ctrl+H.
    replace: Option<Entity<SingleLineInput>>,
    /// Current match as block id and display-text range.
    current: Option<(EntityId, Range<usize>)>,
    /// Visible index and offset where the search started; typing searches forward from here.
    origin: (usize, usize),
    /// Re-runs the search whenever the query changes.
    _changed: Subscription,
}

impl Editor {
    /// Toggles the find bar.
    pub(crate) fn on_find_in_document(
        &mut self,
        _: &FindInDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.close_find_bar(cx) {
            return;
        }
        self.open_find_bar(window, cx);
    }

    /// Creates and focuses an empty find bar.
    fn open_find_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = self
            .active_entity_id
            .and_then(|id| {
                let index = self.document.visible_index_for_entity_id(id)?;
                let block = self.focusable_entity_by_id(id)?;
                Some((index, block.read(cx).selected_range.start))
            })
            .unwrap_or((0, 0));
        let placeholder = cx
            .global::<crate::i18n::I18nManager>()
            .strings()
            .preferences_shortcut_find
            .clone();
        let input = cx.new(|cx| SingleLineInput::new("", placeholder, cx));
        let changed = cx.subscribe(&input, |this, _, _: &InputChanged, cx| {
            this.find_step(None, cx)
        });
        self.clear_cross_block_selection(cx);
        self.find_bar = Some(FindBar {
            input: input.clone(),
            replace: None,
            current: None,
            origin,
            _changed: changed,
        });
        input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// F3: next match, opening the bar if it is closed.
    pub(crate) fn on_find_next(&mut self, _: &FindNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.find_bar.is_none() {
            self.open_find_bar(window, cx);
        } else {
            self.find_step(Some(true), cx);
        }
    }

    /// Shift+F3: previous match, opening the bar if it is closed.
    pub(crate) fn on_find_previous(
        &mut self,
        _: &FindPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.find_bar.is_none() {
            self.open_find_bar(window, cx);
        } else {
            self.find_step(Some(false), cx);
        }
    }

    /// Ctrl+H: opens find with a replace field; closes the bar if already shown.
    pub(crate) fn on_find_replace(&mut self, _: &FindReplace, window: &mut Window, cx: &mut Context<Self>) {
        if self.find_bar.as_ref().is_some_and(|bar| bar.replace.is_some()) {
            self.close_find_bar(cx);
            return;
        }
        if self.find_bar.is_none() {
            self.open_find_bar(window, cx);
        }
        let placeholder = cx
            .global::<crate::i18n::I18nManager>()
            .strings()
            .preferences_shortcut_find_replace
            .clone();
        let replace = cx.new(|cx| SingleLineInput::new("", placeholder, cx));
        if let Some(bar) = self.find_bar.as_mut() {
            bar.replace = Some(replace.clone());
        }
        // Start in the find field when it is empty, else straight in replace.
        let query_empty = self
            .find_bar
            .as_ref()
            .is_some_and(|bar| bar.input.read(cx).value().is_empty());
        if !query_empty {
            replace.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    /// Replaces the current match (or finds one first), then moves to the next.
    fn find_replace_current(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &self.find_bar else {
            return;
        };
        let Some(replace) = &bar.replace else {
            return;
        };
        let text = replace.read(cx).value().to_string();
        let Some((id, range)) = bar.current.clone() else {
            self.find_step(None, cx);
            return;
        };
        let Some(block) = self.focusable_entity_by_id(id) else {
            return;
        };
        let index = self.document.visible_index_for_entity_id(id).unwrap_or(0);
        Self::replace_block_range(&block, range.clone(), &text, cx);
        if let Some(bar) = self.find_bar.as_mut() {
            bar.current = None;
            bar.origin = (index, range.start + text.len());
        }
        self.find_step(None, cx);
    }

    /// Replaces every match; each block is one undo step.
    fn find_replace_all(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &self.find_bar else {
            return;
        };
        let Some(replace) = &bar.replace else {
            return;
        };
        let text = replace.read(cx).value().to_string();
        let query = bar.input.read(cx).value().to_string();
        let matches = self.find_matches(&query, cx);
        self.set_find_match(None, cx);
        // Back to front so earlier ranges in the same block stay valid.
        for (_, block, range) in matches.into_iter().rev() {
            Self::replace_block_range(&block, range, &text, cx);
        }
        cx.notify();
    }

    /// Swaps a display-text range in one block for `text` as an undoable edit.
    fn replace_block_range(block: &Entity<Block>, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        block.update(cx, |block, cx| {
            block.editor_selection_range = None;
            block.prepare_undo_capture(UndoCaptureKind::NonCoalescible, cx);
            block.replace_text_in_visible_range(range, text, None, false, cx);
        });
    }

    /// Every case-insensitive match as (visible index, block, display-text range).
    // shortcut: ASCII-only case folding, one block at a time, table cells skipped; upgrade if users search non-English text or tables.
    pub(super) fn find_matches(
        &self,
        query: &str,
        cx: &App,
    ) -> Vec<(usize, Entity<Block>, Range<usize>)> {
        let mut matches = Vec::new();
        if query.is_empty() {
            return matches;
        }
        // ASCII lowercasing keeps byte offsets identical to the display text.
        let needle = query.to_ascii_lowercase();
        for (index, visible) in self.document.flatten_visible_blocks().into_iter().enumerate() {
            let haystack = visible.entity.read(cx).display_text().to_ascii_lowercase();
            let mut from = 0;
            while let Some(position) = haystack[from..].find(&needle) {
                let start = from + position;
                matches.push((index, visible.entity.clone(), start..start + needle.len()));
                from = start + needle.len();
            }
        }
        matches
    }

    /// Position of the current match within `matches`.
    fn find_current_index(&self, matches: &[(usize, Entity<Block>, Range<usize>)]) -> Option<usize> {
        let (id, range) = self.find_bar.as_ref()?.current.as_ref()?;
        matches
            .iter()
            .position(|(_, block, found)| block.entity_id() == *id && found == range)
    }

    /// Moves to the next (`Some(true)`), previous (`Some(false)`), or first-from-origin (`None`) match.
    pub(super) fn find_step(&mut self, forward: Option<bool>, cx: &mut Context<Self>) {
        let Some(bar) = &self.find_bar else {
            return;
        };
        let query = bar.input.read(cx).value().to_string();
        let origin = bar.origin;
        let matches = self.find_matches(&query, cx);
        let count = matches.len();
        let next = (count > 0).then(|| match (forward, self.find_current_index(&matches)) {
            (Some(true), Some(i)) => (i + 1) % count,
            (Some(false), Some(i)) => (i + count - 1) % count,
            (Some(false), None) => matches
                .iter()
                .rposition(|(index, _, range)| (*index, range.start) < origin)
                .unwrap_or(count - 1),
            _ => matches
                .iter()
                .position(|(index, _, range)| (*index, range.start) >= origin)
                .unwrap_or(0),
        });
        let next = next.map(|i| (matches[i].1.clone(), matches[i].2.clone()));
        self.set_find_match(next, cx);
    }

    /// Highlights a match without taking focus from the find field.
    fn set_find_match(&mut self, next: Option<(Entity<Block>, Range<usize>)>, cx: &mut Context<Self>) {
        let previous = self.find_bar.as_mut().and_then(|bar| bar.current.take());
        if let Some((id, _)) = previous
            && let Some(block) = self.focusable_entity_by_id(id)
        {
            block.update(cx, |block, cx| {
                block.editor_selection_range = None;
                cx.notify();
            });
        }
        if let Some((block, range)) = next {
            block.update(cx, |block, cx| {
                block.selected_range = range.clone();
                block.selection_reversed = false;
                block.editor_selection_range = Some(range.clone());
                cx.notify();
            });
            self.active_entity_id = Some(block.entity_id());
            self.pending_scroll_active_block_into_view = true;
            if let Some(bar) = self.find_bar.as_mut() {
                bar.current = Some((block.entity_id(), range));
            }
        }
        cx.notify();
    }

    /// Closes the find bar, leaving the current match selected in its block.
    pub(super) fn close_find_bar(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(bar) = self.find_bar.take() else {
            return false;
        };
        if let Some((id, range)) = bar.current
            && let Some(block) = self.focusable_entity_by_id(id)
        {
            block.update(cx, |block, cx| {
                block.editor_selection_range = None;
                cx.notify();
            });
            self.focus_block_range(&block, range, cx);
        } else if let Some(id) = self.active_entity_id {
            self.focus_block(id);
        }
        cx.notify();
        true
    }

    /// The current match stands in for the caret (scroll, keep mounted) while the find field has focus.
    pub(super) fn find_target_entity_id(&self, window: &Window, cx: &App) -> Option<EntityId> {
        let bar = self.find_bar.as_ref()?;
        if !bar.input.focus_handle(cx).is_focused(window) {
            return None;
        }
        bar.current.as_ref().map(|(id, _)| *id)
    }

    /// Enter / Shift+Enter step through matches; in the replace field Enter
    /// replaces and Ctrl+Alt+Enter replaces all. Escape closes.
    fn on_find_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let in_replace = self
            .find_bar
            .as_ref()
            .and_then(|bar| bar.replace.as_ref())
            .is_some_and(|replace| replace.focus_handle(cx).is_focused(window));
        let modifiers = event.keystroke.modifiers;
        match event.keystroke.key.as_str() {
            "enter" if in_replace && modifiers.control && modifiers.alt => self.find_replace_all(cx),
            "enter" if in_replace => self.find_replace_current(cx),
            "enter" => self.find_step(Some(!modifiers.shift), cx),
            "escape" => {
                self.close_find_bar(cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Floating find bar in the top-right corner of the editor.
    pub(super) fn render_find_bar(
        &self,
        theme: &Theme,
        top: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let bar = self.find_bar.as_ref()?;
        let c = &theme.colors;
        let query = bar.input.read(cx).value().to_string();
        let label = if query.is_empty() {
            String::new()
        } else {
            let matches = self.find_matches(&query, cx);
            let current = self.find_current_index(&matches).map_or(0, |i| i + 1);
            format!("{current}/{}", matches.len())
        };
        Some(
            div()
                .id("find-bar")
                .absolute()
                .top(px(top + 8.0))
                .right(px(16.0))
                .w(px(320.0))
                .p(px(6.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .bg(c.dialog_surface)
                .border(px(1.0))
                .border_color(c.dialog_border)
                .rounded(px(6.0))
                .shadow_md()
                .occlude()
                .capture_key_down(cx.listener(Self::on_find_key_down))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w(px(0.0)).child(bar.input.clone()))
                        .child(
                            div()
                                .flex_shrink_0()
                                .min_w(px(36.0))
                                .text_size(px(12.0))
                                .text_color(c.dialog_muted)
                                .child(label),
                        ),
                )
                .children(bar.replace.clone().map(|replace| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w(px(0.0)).child(replace))
                        .child(
                            div()
                                .id("find-replace-all")
                                .flex_shrink_0()
                                .min_w(px(36.0))
                                .text_size(px(12.0))
                                .text_color(c.dialog_muted)
                                .cursor_pointer()
                                .child("All")
                                .on_click(cx.listener(|this, _, _, cx| this.find_replace_all(cx))),
                        )
                }))
                .into_any_element(),
        )
    }
}
