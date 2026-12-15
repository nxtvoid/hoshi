//! A block's text input: a textarea for prose, which holds chips, or a code editor for a
//! fenced block, which highlights its language. Code editors take no chips.

use gpui_kit::base::input::RopeExt;
use gpui_kit::component::input::{
    EditorState, InlineToken, InlineTokenSpan, InputContent, TextareaState,
};
use gpui_kit::*;
use std::ops::Range;

#[derive(Clone)]
pub(super) enum BlockInput {
    Text(Entity<TextareaState>),
    Code(Entity<EditorState>),
}

macro_rules! each {
    ($input:expr, |$state:ident| $body:expr) => {
        match $input {
            BlockInput::Text($state) => $body,
            BlockInput::Code($state) => $body,
        }
    };
}

impl BlockInput {
    pub(super) fn text(selection_focus: FocusHandle, window: &mut Window, cx: &mut App) -> Self {
        Self::Text(cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .auto_grow(1, 10_000)
                .submit_on_enter(true);
            state.set_selection_focus(Some(selection_focus), cx);
            state
        }))
    }

    pub(super) fn code(
        language: &str,
        selection_focus: FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        Self::Code(cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(SharedString::from(language.to_owned()))
                .line_number(false)
                .folding(false)
                .indent_guides(false)
                .auto_close(false)
                .smart_indent(false)
                .searchable(false)
                .scroll_beyond_last_line(Some(0))
                .cursor_surrounding_lines(Some(0));
            state.set_selection_focus(Some(selection_focus), cx);
            state
        }))
    }

    pub(super) fn is_code(&self) -> bool {
        matches!(self, Self::Code(_))
    }

    pub(super) fn as_text(&self) -> Option<&Entity<TextareaState>> {
        match self {
            Self::Text(state) => Some(state),
            Self::Code(_) => None,
        }
    }

    pub(super) fn entity_id(&self) -> EntityId {
        each!(self, |state| state.entity_id())
    }

    pub(super) fn value(&self, cx: &App) -> SharedString {
        each!(self, |state| state.read(cx).value())
    }

    pub(super) fn len(&self, cx: &App) -> usize {
        each!(self, |state| state.read(cx).text().len())
    }

    pub(super) fn is_empty(&self, cx: &App) -> bool {
        self.len(cx) == 0
    }

    pub(super) fn cursor(&self, cx: &App) -> usize {
        each!(self, |state| state.read(cx).cursor())
    }

    pub(super) fn selected_range(&self, cx: &App) -> Range<usize> {
        each!(self, |state| state.read(cx).selected_range())
    }

    pub(super) fn is_selection_reversed(&self, cx: &App) -> bool {
        each!(self, |state| state.read(cx).is_selection_reversed())
    }

    pub(super) fn cursor_line_end_affinity(&self, cx: &App) -> bool {
        each!(self, |state| state.read(cx).cursor_line_end_affinity())
    }

    pub(super) fn text_revision(&self, cx: &App) -> u64 {
        each!(self, |state| state.read(cx).text_revision())
    }

    pub(super) fn last_edit_span(&self, cx: &App) -> Option<(Range<usize>, usize)> {
        each!(self, |state| state.read(cx).last_edit_span())
    }

    pub(super) fn can_undo(&self, cx: &App) -> bool {
        each!(self, |state| state.read(cx).can_undo())
    }

    pub(super) fn can_redo(&self, cx: &App) -> bool {
        each!(self, |state| state.read(cx).can_redo())
    }

    pub(super) fn last_edit_was_replay(&self, cx: &App) -> bool {
        each!(self, |state| state.read(cx).last_edit_was_replay())
    }

    pub(super) fn undo_local(&self, window: &mut Window, cx: &mut App) {
        each!(self, |state| state
            .update(cx, |state, cx| state.undo_local(window, cx)))
    }

    pub(super) fn history_checkpoint(&self, cx: &mut App) -> gpui_kit::base::input::LocalHistory {
        each!(self, |state| state
            .update(cx, |state, _| state.history_checkpoint()))
    }

    pub(super) fn take_history(
        &self,
        checkpoint: Option<&gpui_kit::base::input::LocalHistory>,
        keep_redo: bool,
        cx: &mut App,
    ) -> Option<gpui_kit::base::input::LocalHistory> {
        each!(self, |state| state.update(cx, |state, _| state
            .take_history(checkpoint, keep_redo)))
    }

    pub(super) fn restore_history(
        &self,
        history: gpui_kit::base::input::LocalHistory,
        cx: &mut App,
    ) {
        each!(self, |state| state
            .update(cx, |state, _| state.restore_history(history)))
    }

    pub(super) fn index_for_mouse_position(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> (usize, bool) {
        each!(self, |state| state
            .read(cx)
            .index_for_mouse_position(position))
    }

    pub(super) fn input_bounds(&self, cx: &App) -> Bounds<Pixels> {
        each!(self, |state| state.read(cx).input_bounds())
    }

    pub(super) fn tokens(&self, cx: &App) -> Vec<InlineTokenSpan> {
        match self {
            Self::Text(state) => state
                .read(cx)
                .tokens()
                .iter()
                .filter(|span| !super::is_mark_token(span.token()))
                .cloned()
                .collect(),
            Self::Code(_) => Vec::new(),
        }
    }

    pub(super) fn is_focused(&self, window: &Window, cx: &App) -> bool {
        each!(self, |state| state
            .read(cx)
            .focus_handle(cx)
            .is_focused(window))
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        each!(self, |state| state
            .update(cx, |state, cx| state.focus(window, cx)))
    }

    pub(super) fn set_selected_range(&self, range: Range<usize>, cx: &mut App) {
        each!(self, |state| state
            .update(cx, |state, cx| state.set_selected_range(range, cx)))
    }

    pub(super) fn set_selected_range_with_affinity(
        &self,
        range: Range<usize>,
        reversed: bool,
        line_end_affinity: bool,
        cx: &mut App,
    ) {
        each!(self, |state| state.update(cx, |state, cx| {
            state.set_selected_range_with_affinity(range, reversed, line_end_affinity, cx)
        }))
    }

    pub(super) fn set_placeholder(&self, text: SharedString, window: &mut Window, cx: &mut App) {
        each!(self, |state| state.update(cx, |state, cx| state
            .set_placeholder(text, window, cx)))
    }

    /// Where the caret is drawn and the text's bounds, from the last layout.
    pub(super) fn caret_geometry(
        &self,
        cx: &App,
    ) -> Option<(Bounds<Pixels>, Pixels, Bounds<Pixels>)> {
        each!(self, |state| {
            let state = state.read(cx);
            let (caret, line_height) = state.cursor_layout()?;
            Some((caret, line_height, state.text_bounds()?))
        })
    }

    /// Rows the text takes as laid out, wrapped lines counted.
    pub(super) fn rows(&self, cx: &App) -> usize {
        each!(self, |state| {
            let state = state.read(cx);
            state
                .display_map()
                .wrap_row_count()
                .max(state.text().lines_len())
        })
        .max(1)
    }

    pub(super) fn set_language(&self, language: &str, cx: &mut App) {
        if let Self::Code(state) = self {
            let language = SharedString::from(language.to_owned());
            state.update(cx, |state, cx| state.set_highlighter(language, cx));
        }
    }

    /// Replaces `range` with `text`, keeping the chips outside it.
    pub(super) fn replace_range(
        &self,
        range: Range<usize>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let text = SharedString::from(text.to_owned());
        each!(self, |state| state.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace(text, window, cx);
        }))
    }

    /// Sets the text, the chips that fall in it at their places, and the caret. A code editor
    /// keeps the chips' text.
    pub(super) fn set_text(
        &self,
        text: &str,
        tokens: Vec<(Range<usize>, InlineToken)>,
        caret: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            Self::Text(state) => state.update(cx, |input, cx| {
                let mut content = InputContent::new(text.to_owned());
                for (range, token) in tokens {
                    if let Ok(next) = content.clone().with_atomic_token(range, token) {
                        content = next;
                    }
                }
                input.set_value(content, window, cx);
                input.set_selected_range(caret..caret, cx);
            }),
            Self::Code(state) => state.update(cx, |input, cx| {
                input.set_value(text.to_owned(), window, cx);
                input.set_selected_range(caret..caret, cx);
            }),
        }
    }
}
