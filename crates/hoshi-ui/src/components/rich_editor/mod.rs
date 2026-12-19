//! A rich text editor made of blocks: paragraphs, headings, quotes, list items, fenced code
//! and rules, each one a text input of its own. It reads and writes markdown, turns markdown
//! typed at the start of a paragraph into its block, and moves the caret between blocks as one
//! document would.

mod block_input;
mod document;
mod languages;
mod marks;

use block_input::BlockInput;
use document::parse_pasted_markdown;
pub use document::{
    BlockData, BlockKind, BlockSnapshot, ChipData, fence_language, from_markdown, shortcut,
    to_markdown,
};
pub use languages::{
    CODE_LANGUAGES, CodeLanguage, code_language_icon, code_language_id, code_language_label,
    file_path_icon, search_code_languages,
};
pub use marks::{Mark, mark_shortcut};

use crate::components::{
    Align, Popover, PopoverChange, PopoverFocus, Side, code_editor, text_area, text_input,
};
use crate::theme::ActiveTheme;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{
    InlineToken, InlineTokenContext, InlineTokenError, InlineTokenSpan, InputContent, InputEvent,
    InputState, TextDecoration, Textarea, TextareaState,
};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

type TokenRenderer = Rc<dyn Fn(&InlineTokenContext, &mut Window, &mut App) -> AnyElement>;
type TokenClick = Rc<dyn Fn(&InlineToken, &mut Window, &mut App)>;
type PasteHandler = Rc<dyn Fn(&ClipboardItem, &mut Window, &mut App) -> bool>;

/// Where the active caret sits in the document, independent of scroll or window position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaretPosition {
    block_id: u64,
    cursor: usize,
    line_end_affinity: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DocPoint {
    block: usize,
    offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DocHit {
    point: DocPoint,
    line_end_affinity: bool,
}

const MAX_DOC_UNDO: usize = 64;

#[derive(Clone, Debug)]
struct DocSelection {
    anchor: DocPoint,
    focus: DocPoint,
    focus_target: usize,
    focus_revision: u64,
    focus_history: gpui_kit::base::input::LocalHistory,
    projected_range: Range<usize>,
    focus_snapshot: BlockSnapshot,
    block_revisions: Vec<(u64, u64)>,
    whole_document: bool,
}

type BlockHistories = Vec<(usize, gpui_kit::base::input::LocalHistory)>;

struct DocUndoBefore {
    histories: BlockHistories,
    blocks: Vec<BlockSnapshot>,
    selection: Option<(DocPoint, DocPoint)>,
    caret: (usize, usize),
}

struct DocUndoEntry {
    before: DocUndoBefore,
    after_blocks: Vec<BlockSnapshot>,
    after_caret: (usize, usize),
    after_histories: BlockHistories,
    redo_focus: usize,
}

impl DocSelection {
    fn ordered(&self) -> (DocPoint, DocPoint) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    fn block_changed(&self, block_id: u64, revision: u64) -> bool {
        self.block_revisions
            .iter()
            .find_map(|&(id, saved)| (id == block_id).then_some(saved != revision))
            .unwrap_or(true)
    }
}

fn primary_modifier(modifiers: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.platform && !modifiers.control
    } else {
        modifiers.control && !modifiers.platform
    }
}

fn clamp_char_boundary(text: &str, offset: usize) -> usize {
    let mut at = offset.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn snapshots_match_structure(a: &[BlockSnapshot], b: &[BlockSnapshot]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(left, right)| {
            left.kind == right.kind
                && left.text == right.text
                && left.chips.len() == right.chips.len()
                && left
                    .chips
                    .iter()
                    .zip(&right.chips)
                    .all(|(lc, rc)| lc.range == rc.range && lc.id == rc.id && lc.text == rc.text)
        })
}

fn apply_chip_labels(blocks: &mut [BlockSnapshot], labels: &HashMap<String, String>) {
    if labels.is_empty() {
        return;
    }
    for block in blocks {
        for chip in &mut block.chips {
            if let Some(current) = labels.get(&chip.id) {
                chip.label = current.clone();
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DragState {
    anchor_id: u64,
    anchor: DocPoint,
    anchor_range: Option<(usize, usize, usize)>,
    /// True when the press was a double/triple click and `anchor_range` should be read once
    /// the child input has processed the press.
    capture_word_range: bool,
    started_in_block: Option<usize>,
    last_position: Point<Pixels>,
}

#[derive(Clone, Copy, Debug)]
struct BlockLayout {
    id: u64,
    bounds: Bounds<Pixels>,
}

/// What the editor tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RichEditorEvent {
    /// The text, a block's kind or the caret changed.
    Change,
    /// Enter outside a code block, or Ctrl+Enter anywhere.
    Submit,
}

struct Block {
    id: u64,
    kind: BlockKind,
    input: BlockInput,
    _subscription: Subscription,
    /// Redraws the editor when the caret moves, which folds or unfolds the marks around it.
    _caret: Option<Subscription>,
}

pub struct RichEditor {
    blocks: Vec<Block>,
    active: usize,
    next_id: u64,
    focus_handle: FocusHandle,
    placeholder: SharedString,
    /// The placeholder the first block shows now: `placeholder` while the document is empty.
    shown_placeholder: SharedString,
    /// The block showing it; a new first block starts with none.
    placeholder_owner: Option<EntityId>,
    token_renderer: Option<TokenRenderer>,
    paste_handler: Option<PasteHandler>,
    token_click: Option<TokenClick>,
    /// The code block whose language picker is open, by block id.
    picking_language: Option<u64>,
    /// Active selection spanning across blocks, or covering a non-text block.
    selection: Option<DocSelection>,
    /// Suppresses selection clearing while programmatically moving focus across blocks.
    updating_selection: bool,
    /// Active pointer drag gesture inside the editor.
    drag: Option<DragState>,
    /// Last laid-out window bounds of each block, recorded in prepaint.
    block_layouts: Rc<RefCell<Vec<Option<BlockLayout>>>>,
    language_search: Entity<InputState>,
    labels: LanguageLabels,
    /// Room around the text: horizontal, vertical.
    inset: (Pixels, Pixels),
    min_height: Pixels,
    /// Chip renames deferred while an IME composition blocked `set_tokens`.
    pending_relabels: HashMap<String, SharedString>,
    /// Document-level undo/redo stack for structural cross-block edits.
    doc_undo: Vec<DocUndoEntry>,
    doc_redo: Vec<DocUndoEntry>,
    _language_search: Subscription,
}

/// The language picker's text, from the app.
#[derive(Clone)]
pub struct LanguageLabels {
    pub plain: SharedString,
    pub none: SharedString,
}

impl Default for LanguageLabels {
    fn default() -> Self {
        Self {
            plain: "Plain text".into(),
            none: "No matching languages".into(),
        }
    }
}

impl EventEmitter<RichEditorEvent> for RichEditor {}

impl RichEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let language_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search languages"));
        let search_events = cx.subscribe_in(
            &language_search,
            window,
            |this, _, event, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.pick_first_language(window, cx),
                _ => {}
            },
        );
        let mut editor = Self {
            blocks: Vec::new(),
            active: 0,
            next_id: 0,
            focus_handle: cx.focus_handle().tab_stop(false),
            placeholder: SharedString::default(),
            shown_placeholder: SharedString::default(),
            placeholder_owner: None,
            token_renderer: None,
            paste_handler: None,
            token_click: None,
            picking_language: None,
            selection: None,
            updating_selection: false,
            drag: None,
            block_layouts: Rc::new(RefCell::new(Vec::new())),
            language_search,
            labels: LanguageLabels::default(),
            inset: (px(10.), px(8.)),
            min_height: px(0.),
            pending_relabels: HashMap::new(),
            doc_undo: Vec::new(),
            doc_redo: Vec::new(),
            _language_search: search_events,
        };
        let first = editor.new_block(BlockKind::Paragraph, window, cx);
        editor.blocks.push(first);
        editor
    }

    /// Shown in the first block while the document is empty.
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        self.sync_placeholder(window, cx);
    }

    /// The language picker's text: its labels and its search field's placeholder.
    pub fn set_language_labels(
        &mut self,
        labels: LanguageLabels,
        search: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.labels = labels;
        let search = search.into();
        self.language_search
            .update(cx, |state, cx| state.set_placeholder(search, window, cx));
    }

    /// Room around the text, horizontal and vertical.
    pub fn set_inset(&mut self, x: Pixels, y: Pixels) {
        self.inset = (x, y);
    }

    /// Minimum height of the editor area, so clicks and drags below the last block reach it.
    pub fn set_min_height(&mut self, height: Pixels) {
        self.min_height = height;
    }

    pub fn placeholder(&self) -> &SharedString {
        &self.placeholder
    }

    /// How inline tokens (chips) render, in place of the default.
    pub fn set_token_renderer(
        &mut self,
        render: impl Fn(&InlineTokenContext, &mut Window, &mut App) -> AnyElement + 'static,
    ) {
        self.token_renderer = Some(Rc::new(render));
    }

    /// Sees each paste first; `true` keeps it from the editor.
    pub fn set_paste_handler(
        &mut self,
        handler: impl Fn(&ClipboardItem, &mut Window, &mut App) -> bool + 'static,
    ) {
        self.paste_handler = Some(Rc::new(handler));
    }

    /// Runs when a chip is clicked.
    pub fn set_token_click_handler(
        &mut self,
        handler: impl Fn(&InlineToken, &mut Window, &mut App) + 'static,
    ) {
        self.token_click = Some(Rc::new(handler));
    }

    fn new_block(&mut self, kind: BlockKind, window: &mut Window, cx: &mut Context<Self>) -> Block {
        self.next_id += 1;
        let id = self.next_id;
        let selection_focus = self.focus_handle.clone();
        let input = match &kind {
            BlockKind::Code(language) => BlockInput::code(language, selection_focus, window, cx),
            _ => BlockInput::text(selection_focus, window, cx),
        };
        let subscription = match &input {
            BlockInput::Text(state) => {
                cx.subscribe_in(state, window, move |this, _, event, window, cx| {
                    this.on_input(id, event, window, cx)
                })
            }
            BlockInput::Code(state) => {
                cx.subscribe_in(state, window, move |this, _, event, window, cx| {
                    this.on_input(id, event, window, cx)
                })
            }
        };
        let caret = match &input {
            BlockInput::Text(state) => Some(cx.observe(state, move |this, _, cx| {
                this.on_block_state_changed(id, cx);
            })),
            BlockInput::Code(state) => Some(cx.observe(state, move |this, _, cx| {
                this.on_block_state_changed(id, cx);
            })),
        };
        Block {
            id,
            kind,
            input,
            _subscription: subscription,
            _caret: caret,
        }
    }

    fn on_block_state_changed(&mut self, id: u64, cx: &mut Context<Self>) {
        self.flush_pending_relabels(cx);
        if let Some(mut drag) = self.drag
            && drag.capture_word_range
            && let Some(index) = self.index_of(id)
            && drag.started_in_block == Some(index)
        {
            let range = self.blocks[index].input.selected_range(cx);
            if !range.is_empty() {
                drag.capture_word_range = false;
                drag.anchor_range = Some((index, range.start, range.end));
                self.drag = Some(drag);
            }
        }
        if !self.updating_selection
            && let Some(mut selection) = self.selection.clone()
            && let Some(index) = self.index_of(id)
        {
            let current_revision = self.blocks[index].input.text_revision(cx);
            if index == selection.focus_target {
                if current_revision == selection.focus_revision {
                    let input = &self.blocks[index].input;
                    let range = input.selected_range(cx);
                    let reversed = input.is_selection_reversed(cx);
                    let len = input.len(cx);
                    if index == selection.focus.block {
                        let forward = selection.focus >= selection.anchor;
                        let extends = if forward {
                            range.start == 0 && !reversed
                        } else {
                            range.end == len && (range.is_empty() || reversed)
                        };
                        if !extends {
                            self.clear_selection(cx);
                        } else {
                            selection.focus.offset = input.cursor(cx);
                            selection.projected_range = range;
                            selection.whole_document =
                                self.is_whole_document_selected(&selection, cx);
                            self.selection = Some(selection);
                        }
                    } else if range != selection.projected_range {
                        self.clear_selection(cx);
                    }
                }
            } else if selection.block_changed(id, current_revision) {
                self.clear_selection(cx);
            }
        }
        cx.notify();
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.blocks.iter().position(|block| block.id == id)
    }

    fn on_input(
        &mut self,
        id: u64,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_of(id) else {
            return;
        };
        match event {
            InputEvent::Focus => {
                if !self.blocks[index].input.is_focused(window, cx) {
                    return;
                }
                let switched = index != self.active;
                if switched && !self.updating_selection {
                    self.selection = None;
                    self.collapse_other_selections(Some(index), cx);
                }
                self.active = index;
                if switched {
                    cx.emit(RichEditorEvent::Change);
                }
                cx.notify();
            }
            InputEvent::Change => {
                if !self.updating_selection
                    && let Some(selection) = self.selection.clone()
                {
                    let focus_target = selection.focus_target.min(self.blocks.len() - 1);
                    let current_revision = self.blocks[index].input.text_revision(cx);
                    if index == focus_target {
                        if current_revision == selection.focus_revision {
                            return;
                        }
                        let replaces_projection = self.blocks[index]
                            .input
                            .last_edit_span(cx)
                            .is_some_and(|(old_range, _)| {
                                old_range.start <= selection.projected_range.start
                                    && old_range.end >= selection.projected_range.end
                            });
                        if replaces_projection {
                            self.finish_edit_over_selection(selection, index, window, cx);
                            return;
                        }
                        self.clear_selection(cx);
                    } else {
                        if !selection.block_changed(id, current_revision) {
                            return;
                        }
                        self.clear_selection(cx);
                    }
                }
                if !self.blocks[index].input.last_edit_was_replay(cx) {
                    self.doc_redo.clear();
                }
                if self.blocks[index].kind.has_text()
                    && self.blocks[index].input.is_focused(window, cx)
                {
                    self.active = index;
                }
                self.flush_pending_relabels(cx);
                self.apply_shortcut(index, window, cx);
                self.sync_placeholder(window, cx);
                cx.emit(RichEditorEvent::Change);
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {}
            InputEvent::Blur => {
                self.flush_pending_relabels(cx);
            }
        }
    }

    /// Completes an edit (such as IME input or paste) that already replaced the selected part
    /// of `edited_block`, removing the rest of `selection` across the other blocks.
    fn finish_edit_over_selection(
        &mut self,
        selection: DocSelection,
        edited_block: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        let mut before = self.begin_doc_edit(Some(&selection), cx);
        before.blocks[edited_block] = selection.focus_snapshot.clone();
        before.caret = (edited_block, selection.projected_range.end);

        if selection.whole_document {
            let edited = edited_block.min(self.blocks.len() - 1);
            let kept = self.blocks.remove(edited);
            self.blocks.clear();
            self.blocks.push(kept);
            self.active = 0;
            if self.blocks[0].kind != BlockKind::Paragraph {
                self.set_kind(0, BlockKind::Paragraph, window, cx);
            }
            self.flush_pending_relabels(cx);
            self.apply_shortcut(0, window, cx);
            self.reset_active_input_history(window, cx);
            self.record_doc_undo(before, cx);
            self.changed(window, cx);
            return;
        }
        let (start, end) = selection.ordered();
        let s = start.block.min(self.blocks.len() - 1);
        let e = end.block.min(self.blocks.len() - 1);
        if edited_block == s {
            let head_input = self.blocks[s].input.clone();
            let head_text = head_input.value(cx).to_string();
            let caret = clamp_char_boundary(&head_text, head_input.cursor(cx));
            if e > s && self.blocks[e].kind.has_text() {
                let tail_input = self.blocks[e].input.clone();
                let tail_text = tail_input.value(cx).to_string();
                let e_off = clamp_char_boundary(&tail_text, end.offset);
                let tail_tokens =
                    Self::tokens_in(&tail_input, e_off..tail_text.len(), -(e_off as isize), cx);
                if head_input.is_code() && !tail_tokens.is_empty() {
                    self.blocks.drain((s + 1)..e);
                    tail_input.set_text(&tail_text[e_off..], tail_tokens, 0, window, cx);
                } else {
                    let mut tokens = Self::tokens_in(&head_input, 0..head_text.len(), 0, cx);
                    tokens.extend(Self::tokens_in(
                        &tail_input,
                        e_off..tail_text.len(),
                        head_text.len() as isize - e_off as isize,
                        cx,
                    ));
                    let tail = &tail_text[e_off..];
                    self.blocks.drain((s + 1)..=e);
                    if !tail.is_empty() {
                        let joined = format!("{head_text}{tail}");
                        head_input.set_text(&joined, tokens, caret, window, cx);
                    }
                }
            } else if e > s {
                self.blocks.drain((s + 1)..=e);
            }
            self.focus_block(s, Caret::At(caret), window, cx);
        } else if edited_block > s && edited_block <= e {
            let edited_input = self.blocks[edited_block].input.clone();
            if edited_block < e {
                if self.blocks[e].kind.has_text() {
                    let edited_text = edited_input.value(cx).to_string();
                    let edited_caret = clamp_char_boundary(&edited_text, edited_input.cursor(cx));
                    let tail_input = self.blocks[e].input.clone();
                    let tail_text = tail_input.value(cx).to_string();
                    let e_off = clamp_char_boundary(&tail_text, end.offset);
                    let tail_tokens =
                        Self::tokens_in(&tail_input, e_off..tail_text.len(), -(e_off as isize), cx);
                    if edited_input.is_code() && !tail_tokens.is_empty() {
                        self.blocks.drain((edited_block + 1)..e);
                        tail_input.set_text(&tail_text[e_off..], tail_tokens, 0, window, cx);
                    } else {
                        let mut tokens =
                            Self::tokens_in(&edited_input, 0..edited_text.len(), 0, cx);
                        tokens.extend(Self::tokens_in(
                            &tail_input,
                            e_off..tail_text.len(),
                            edited_text.len() as isize - e_off as isize,
                            cx,
                        ));
                        let tail = &tail_text[e_off..];
                        self.blocks.drain((edited_block + 1)..=e);
                        if !tail.is_empty() {
                            let joined = format!("{edited_text}{tail}");
                            edited_input.set_text(&joined, tokens, edited_caret, window, cx);
                        }
                    }
                } else {
                    self.blocks.drain((edited_block + 1)..=e);
                }
            }
            let tail_text = edited_input.value(cx).to_string();
            let tail_caret = clamp_char_boundary(&tail_text, edited_input.cursor(cx));
            if self.blocks[s].kind.has_text() {
                let head_input = self.blocks[s].input.clone();
                let head_text = head_input.value(cx).to_string();
                let s_off = clamp_char_boundary(&head_text, start.offset);
                let tail_tokens = Self::tokens_in(&edited_input, 0..tail_text.len(), 0, cx);
                if head_input.is_code() && !tail_tokens.is_empty() {
                    head_input.set_text(&head_text[..s_off], Vec::new(), s_off, window, cx);
                    self.blocks.drain((s + 1)..edited_block);
                    self.focus_block(s + 1, Caret::At(tail_caret), window, cx);
                } else {
                    let mut tokens = Self::tokens_in(&head_input, 0..s_off, 0, cx);
                    tokens.extend(Self::tokens_in(
                        &edited_input,
                        0..tail_text.len(),
                        s_off as isize,
                        cx,
                    ));
                    let joined = format!("{}{}", &head_text[..s_off], tail_text);
                    self.blocks.drain((s + 1)..=edited_block);
                    head_input.set_text(&joined, tokens, s_off + tail_caret, window, cx);
                    self.focus_block(s, Caret::At(s_off + tail_caret), window, cx);
                }
            } else {
                self.blocks.drain(s..edited_block);
                self.focus_block(s, Caret::At(tail_caret), window, cx);
            }
        } else {
            let edited_input = self.blocks[edited_block].input.clone();
            let edited_text = edited_input.value(cx).to_string();
            let (ins_start, ins_end) = edited_input
                .last_edit_span(cx)
                .map(|(old_range, new_end)| {
                    let from = clamp_char_boundary(&edited_text, old_range.start);
                    let to = clamp_char_boundary(&edited_text, new_end).max(from);
                    (from, to)
                })
                .unwrap_or((0, 0));
            let inserted = edited_text[ins_start..ins_end].to_owned();
            let inserted_tokens =
                Self::tokens_in(&edited_input, ins_start..ins_end, -(ins_start as isize), cx);
            Self::restore_block_snapshot(&edited_input, &selection.focus_snapshot, window, cx);
            let replacement = self.new_block(BlockKind::Paragraph, window, cx);
            let caret = inserted.len();
            replacement
                .input
                .set_text(&inserted, inserted_tokens, caret, window, cx);
            self.blocks.splice(s..=e, std::iter::once(replacement));
            self.focus_block(s, Caret::At(caret), window, cx);
        }
        self.flush_pending_relabels(cx);
        self.apply_shortcut(self.active, window, cx);
        self.reset_active_input_history(window, cx);
        self.record_doc_undo(before, cx);
        self.changed(window, cx);
    }

    fn reset_active_input_history(&self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.active.min(self.blocks.len() - 1);
        let input = self.blocks[active].input.clone();
        if !input.can_undo(cx) && !input.can_redo(cx) {
            return;
        }
        let text = input.value(cx).to_string();
        let caret = clamp_char_boundary(&text, input.cursor(cx));
        let tokens = Self::tokens_in(&input, 0..text.len(), 0, cx);
        input.set_text(&text, tokens, caret, window, cx);
    }

    fn active_block(&self) -> &BlockInput {
        &self.blocks[self.active.min(self.blocks.len() - 1)].input
    }

    /// The prose block the caret is in; `None` in a code block, which takes no chips.
    pub fn active_input(&self) -> Option<&Entity<TextareaState>> {
        self.active_block().as_text()
    }

    /// Types `text` at the caret of the block it is in, code blocks included.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = self.selection.clone() {
            let before = self.begin_doc_edit(Some(&selection), cx);
            let (start, end) = selection.ordered();
            let last = self.blocks.len() - 1;
            let s = start.block.min(last);
            let e = end.block.min(last);
            if !self.blocks[s].kind.has_text() && !self.blocks[e].kind.has_text() {
                self.selection = None;
                let replacement = self.new_block(BlockKind::Paragraph, window, cx);
                let caret = text.len();
                replacement
                    .input
                    .set_text(text, Vec::new(), caret, window, cx);
                self.blocks.splice(s..=e, std::iter::once(replacement));
                self.focus_block(s, Caret::At(caret), window, cx);
                self.apply_shortcut(self.active, window, cx);
                self.reset_active_input_history(window, cx);
                self.record_doc_undo(before, cx);
                self.changed(window, cx);
                return;
            }
            self.delete_selection_recorded(false, window, cx);
            let input = self.active_block().clone();
            let existing = input.value(cx).to_string();
            let selected = input.selected_range(cx);
            let s_off = clamp_char_boundary(&existing, selected.start);
            let e_off = clamp_char_boundary(&existing, selected.end).max(s_off);
            let mut tokens = Self::tokens_in(&input, 0..s_off, 0, cx);
            let caret = s_off + text.len();
            tokens.extend(Self::tokens_in(
                &input,
                e_off..existing.len(),
                caret as isize - e_off as isize,
                cx,
            ));
            let joined = format!("{}{text}{}", &existing[..s_off], &existing[e_off..]);
            input.set_text(&joined, tokens, caret, window, cx);
            self.apply_shortcut(self.active, window, cx);
            self.reset_active_input_history(window, cx);
            self.record_doc_undo(before, cx);
            self.changed(window, cx);
            return;
        }
        let input = self.active_block().clone();
        let selected = input.selected_range(cx);
        input.replace_range(selected, text, window, cx);
    }

    pub fn active_kind(&self) -> &BlockKind {
        &self.blocks[self.active.min(self.blocks.len() - 1)].kind
    }

    /// Whether the caret is in the document's first block.
    pub fn in_first_block(&self) -> bool {
        self.active == 0
    }

    pub fn in_code_block(&self) -> bool {
        matches!(self.active_kind(), BlockKind::Code(_))
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            || self
                .blocks
                .iter()
                .any(|block| block.input.is_focused(window, cx))
    }

    /// Where the active caret sits in the document, independent of scroll or window position.
    pub fn caret_position(&self, cx: &App) -> CaretPosition {
        let block = &self.blocks[self.active.min(self.blocks.len() - 1)];
        CaretPosition {
            block_id: block.id,
            cursor: block.input.cursor(cx),
            line_end_affinity: block.input.cursor_line_end_affinity(cx),
        }
    }

    /// Whether the user is dragging the pointer to select in this editor.
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Last pointer position seen during an active drag gesture.
    pub fn drag_position(&self) -> Option<Point<Pixels>> {
        self.drag.map(|drag| drag.last_position)
    }

    /// Extends an active pointer drag after the enclosing scroll container moved.
    pub fn continue_drag(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag.is_some() {
            self.on_drag_move(position, true, window, cx);
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_block().focus(window, cx);
    }

    pub fn blocks(&self, cx: &App) -> Vec<BlockData> {
        self.blocks
            .iter()
            .map(|block| BlockData::new(block.kind.clone(), block.input.value(cx).to_string()))
            .collect()
    }

    fn block_snapshot(&self, index: usize, cx: &App) -> BlockSnapshot {
        let block = &self.blocks[index];
        let input = &block.input;
        BlockSnapshot {
            kind: block.kind.clone(),
            text: input.value(cx).to_string(),
            chips: input
                .tokens(cx)
                .iter()
                .map(|span| {
                    let id = span.token().id().to_string();
                    let label = self
                        .pending_relabels
                        .get(&id)
                        .unwrap_or_else(|| span.token().label())
                        .to_string();
                    ChipData {
                        range: span.range(),
                        id,
                        text: span.token().text().to_string(),
                        label,
                    }
                })
                .collect(),
        }
    }

    fn restore_block_snapshot(
        input: &BlockInput,
        snapshot: &BlockSnapshot,
        window: &mut Window,
        cx: &mut App,
    ) {
        let caret = snapshot.text.len();
        let chips = snapshot
            .chips
            .iter()
            .filter(|chip| {
                chip.range.end <= snapshot.text.len()
                    && snapshot.text.get(chip.range.clone()) == Some(chip.text.as_str())
            })
            .map(|chip| {
                (
                    chip.range.clone(),
                    InlineToken::new(chip.id.clone(), chip.text.clone())
                        .with_label(chip.label.clone()),
                )
            })
            .collect();
        input.set_text(&snapshot.text, chips, caret, window, cx);
    }

    fn take_histories(
        &self,
        selection: Option<&DocSelection>,
        keep_redo: bool,
        cx: &mut App,
    ) -> BlockHistories {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(index, block)| {
                let checkpoint = selection
                    .filter(|sel| sel.focus_target == index)
                    .map(|sel| &sel.focus_history);
                block
                    .input
                    .take_history(checkpoint, keep_redo, cx)
                    .map(|history| (index, history))
            })
            .collect()
    }

    fn restore_histories(&self, histories: &mut BlockHistories, cx: &mut App) {
        for (index, history) in histories.drain(..) {
            self.blocks[index].input.restore_history(history, cx);
        }
    }

    fn begin_doc_edit(&self, selection: Option<&DocSelection>, cx: &mut App) -> DocUndoBefore {
        DocUndoBefore {
            blocks: self.snapshot(cx),
            selection: selection.map(|sel| (sel.anchor, sel.focus)),
            caret: (
                self.active.min(self.blocks.len() - 1),
                self.active_block().cursor(cx),
            ),
            histories: self.take_histories(selection, false, cx),
        }
    }

    fn record_doc_undo(&mut self, before: DocUndoBefore, cx: &App) {
        let after_blocks = self.snapshot(cx);
        let after_caret = (
            self.active.min(self.blocks.len().saturating_sub(1)),
            self.active_block().cursor(cx),
        );
        self.doc_undo.push(DocUndoEntry {
            before,
            after_blocks,
            after_caret,
            after_histories: Vec::new(),
            redo_focus: after_caret.0,
        });
        if self.doc_undo.len() > MAX_DOC_UNDO {
            self.doc_undo.remove(0);
        }
        self.doc_redo.clear();
    }

    fn current_chip_labels(&self, cx: &App) -> HashMap<String, String> {
        let mut labels = HashMap::new();
        for block in &self.blocks {
            for span in block.input.tokens(cx) {
                let id = span.token().id().to_string();
                let label = self
                    .pending_relabels
                    .get(&id)
                    .unwrap_or_else(|| span.token().label())
                    .to_string();
                labels.insert(id, label);
            }
        }
        for (id, label) in &self.pending_relabels {
            labels.insert(id.clone(), label.to_string());
        }
        labels
    }

    fn undo_doc(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_block().can_undo(cx) {
            return false;
        }
        if self.selection.is_some()
            && !self.doc_redo.is_empty()
            && let Some(index) = self
                .blocks
                .iter()
                .position(|block| block.input.can_undo(cx))
        {
            self.clear_selection(cx);
            self.focus_block(index, Caret::End, window, cx);
            self.blocks[index].input.undo_local(window, cx);
            return true;
        }
        let Some(entry) = self.doc_undo.last() else {
            return false;
        };
        let current = self.snapshot(cx);
        if !snapshots_match_structure(&current, &entry.after_blocks) {
            return false;
        }
        let labels = self.current_chip_labels(cx);
        let mut entry = self.doc_undo.pop().expect("checked above");
        entry.redo_focus = if self.active_block().can_redo(cx) {
            self.active
        } else {
            self.blocks
                .iter()
                .position(|block| block.input.can_redo(cx))
                .unwrap_or(entry.after_caret.0)
        };
        entry.after_histories = self.take_histories(None, true, cx);
        apply_chip_labels(&mut entry.before.blocks, &labels);
        apply_chip_labels(&mut entry.after_blocks, &labels);
        self.restore_blocks(entry.before.blocks.clone(), window, cx);
        self.restore_histories(&mut entry.before.histories, cx);
        if let Some((anchor, focus)) = entry.before.selection {
            self.apply_doc_selection(anchor, focus, window, cx);
        } else {
            self.focus_block(
                entry.before.caret.0,
                Caret::At(entry.before.caret.1),
                window,
                cx,
            );
        }
        self.doc_redo.push(entry);
        self.changed(window, cx);
        true
    }

    fn redo_doc(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_block().can_redo(cx) {
            return false;
        }
        let Some(entry) = self.doc_redo.last() else {
            return false;
        };
        let current = self.snapshot(cx);
        if !snapshots_match_structure(&current, &entry.before.blocks) {
            return false;
        }
        let labels = self.current_chip_labels(cx);
        let mut entry = self.doc_redo.pop().expect("checked above");
        apply_chip_labels(&mut entry.before.blocks, &labels);
        apply_chip_labels(&mut entry.after_blocks, &labels);
        entry.before.histories = self.take_histories(None, false, cx);
        self.restore_blocks(entry.after_blocks.clone(), window, cx);
        self.restore_histories(&mut entry.after_histories, cx);
        let caret = if entry.redo_focus == entry.after_caret.0 {
            Caret::At(entry.after_caret.1)
        } else {
            Caret::End
        };
        self.focus_block(entry.redo_focus, caret, window, cx);
        self.doc_undo.push(entry);
        self.changed(window, cx);
        true
    }

    fn restore_blocks(
        &mut self,
        blocks: Vec<BlockSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        self.drag = None;
        self.pending_relabels.clear();
        self.blocks.clear();
        for item in blocks {
            let block = self.new_block(item.kind.clone(), window, cx);
            Self::restore_block_snapshot(&block.input, &item, window, cx);
            self.blocks.push(block);
        }
        if self.blocks.is_empty() {
            let paragraph = self.new_block(BlockKind::Paragraph, window, cx);
            self.blocks.push(paragraph);
        }
        self.active = self.blocks.len() - 1;
        self.picking_language = None;
    }

    /// The blocks with their chips, for [`RichEditor::restore`].
    pub fn snapshot(&self, cx: &App) -> Vec<BlockSnapshot> {
        (0..self.blocks.len())
            .map(|index| self.block_snapshot(index, cx))
            .collect()
    }

    /// Shows blocks taken with [`RichEditor::snapshot`], chips and all, the caret at the end.
    pub fn restore(
        &mut self,
        blocks: Vec<BlockSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if blocks.is_empty() {
            self.set_markdown("", window, cx);
            return;
        }
        let focused = self.is_focused(window, cx);
        self.doc_undo.clear();
        self.doc_redo.clear();
        self.restore_blocks(blocks, window, cx);
        if focused {
            self.focus_block(self.active, Caret::End, window, cx);
        }
        self.sync_placeholder(window, cx);
        cx.emit(RichEditorEvent::Change);
        cx.notify();
    }

    /// The document as markdown, chips written as their text.
    pub fn markdown(&self, cx: &App) -> String {
        to_markdown(&self.blocks(cx))
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.blocks.len() == 1
            && self.blocks[0].kind == BlockKind::Paragraph
            && self.blocks[0].input.is_empty(cx)
    }

    /// Shows `markdown` as blocks, the caret at its end. Chips come back as plain text.
    pub fn set_markdown(&mut self, markdown: &str, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.is_focused(window, cx);
        self.selection = None;
        self.drag = None;
        self.pending_relabels.clear();
        self.doc_undo.clear();
        self.doc_redo.clear();
        let data = from_markdown(markdown);
        self.blocks.clear();
        for item in data {
            let block = self.new_block(item.kind, window, cx);
            let caret = item.text.len();
            block
                .input
                .set_text(&item.text, Vec::new(), caret, window, cx);
            self.blocks.push(block);
        }
        self.active = self.blocks.len() - 1;
        self.picking_language = None;
        if focused {
            self.focus_block(self.active, Caret::End, window, cx);
        }
        self.sync_placeholder(window, cx);
        cx.emit(RichEditorEvent::Change);
        cx.notify();
    }

    /// Every chip of the document, block by block.
    pub fn tokens(&self, cx: &App) -> Vec<InlineTokenSpan> {
        self.blocks
            .iter()
            .flat_map(|block| block.input.tokens(cx))
            .collect()
    }

    /// Takes the chips with this id out of the text.
    pub fn remove_tokens(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_relabels.remove(id);
        let has_target = self.blocks.iter().any(|block| {
            block.input.as_text().is_some_and(|input| {
                input
                    .read(cx)
                    .tokens()
                    .iter()
                    .any(|span| span.token().id().as_ref() == id)
            })
        });
        if !has_target {
            return;
        }
        self.clear_selection(cx);
        for block in &self.blocks {
            let Some(input) = block.input.as_text() else {
                continue;
            };
            input.update(cx, |input, cx| {
                let ranges: Vec<_> = input
                    .tokens()
                    .iter()
                    .filter(|span| span.token().id().as_ref() == id)
                    .map(|span| span.range())
                    .collect();
                for range in ranges.into_iter().rev() {
                    input.set_selected_range(range, cx);
                    input.replace("", window, cx);
                }
            });
        }
    }

    /// Renames the chips with this id, keeping their position, selection and undo history.
    /// Retries once IME composition finishes if a block is composing.
    pub fn relabel_tokens(
        &mut self,
        id: &str,
        label: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let label = label.into();
        let history = self
            .doc_undo
            .iter_mut()
            .chain(&mut self.doc_redo)
            .flat_map(|entry| {
                entry
                    .before
                    .blocks
                    .iter_mut()
                    .chain(&mut entry.after_blocks)
            });
        let selected = self
            .selection
            .iter_mut()
            .map(|selection| &mut selection.focus_snapshot);
        for block in history.chain(selected) {
            for chip in &mut block.chips {
                if chip.id == id {
                    chip.label = label.to_string();
                }
            }
        }
        if self.apply_relabel(id, &label, cx) {
            self.pending_relabels.insert(id.to_owned(), label);
        } else {
            self.pending_relabels.remove(id);
        }
    }

    /// Returns `true` when at least one block deferred the rename because IME composition is active.
    fn apply_relabel(&self, id: &str, label: &SharedString, cx: &mut Context<Self>) -> bool {
        let mut deferred = false;
        for block in &self.blocks {
            let Some(input) = block.input.as_text() else {
                continue;
            };
            let result = input.update(cx, |input, cx| {
                let has_target = input
                    .tokens()
                    .iter()
                    .any(|span| span.token().id().as_ref() == id && span.token().label() != label);
                if !has_target {
                    return Ok(());
                }
                if matches!(
                    input.set_tokens(input.content(), cx),
                    Err(InlineTokenError::CompositionActive)
                ) {
                    return Err(InlineTokenError::CompositionActive);
                }
                let content = input.tokens().iter().try_fold(
                    InputContent::new(input.value()),
                    |content, span| {
                        let token = if span.token().id().as_ref() == id {
                            span.token().clone().with_label(label.clone())
                        } else {
                            span.token().clone()
                        };
                        if is_mark_token(&token) {
                            content.with_token(span.range(), token)
                        } else {
                            content.with_atomic_token(span.range(), token)
                        }
                    },
                )?;
                input.set_tokens(content, cx)
            });
            if matches!(result, Err(InlineTokenError::CompositionActive)) {
                deferred = true;
            }
        }
        deferred
    }

    fn flush_pending_relabels(&mut self, cx: &mut Context<Self>) {
        if self.pending_relabels.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_relabels);
        for (id, label) in pending {
            if self.apply_relabel(&id, &label, cx) {
                self.pending_relabels.insert(id, label);
            }
        }
    }

    fn sync_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = if self.is_empty(cx) {
            self.placeholder.clone()
        } else {
            SharedString::default()
        };
        let first = self.blocks[0].input.clone();
        if self.shown_placeholder != shown || Some(first.entity_id()) != self.placeholder_owner {
            self.shown_placeholder = shown.clone();
            self.placeholder_owner = Some(first.entity_id());
            first.set_placeholder(shown, window, cx);
        }
    }

    /// The chips of `input` inside `range`, shifted by `shift` bytes.
    fn tokens_in(
        input: &BlockInput,
        range: Range<usize>,
        shift: isize,
        cx: &App,
    ) -> Vec<(Range<usize>, InlineToken)> {
        input
            .tokens(cx)
            .iter()
            .filter(|span| span.range().start >= range.start && span.range().end <= range.end)
            .map(|span| {
                let moved = span.range();
                let start = (moved.start as isize + shift) as usize;
                let end = (moved.end as isize + shift) as usize;
                (start..end, span.token().clone())
            })
            .collect()
    }

    fn apply_shortcut(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.blocks[index].kind != BlockKind::Paragraph {
            return;
        }
        let input = self.blocks[index].input.clone();
        let (text, cursor) = (input.value(cx).to_string(), input.cursor(cx));
        let Some((kind, rest)) = shortcut(&text) else {
            return;
        };
        let marker = text.len() - rest.len();
        if cursor < marker {
            return;
        }
        let tokens = Self::tokens_in(&input, marker..text.len(), -(marker as isize), cx);
        let rest = rest.to_owned();
        self.doc_redo.clear();
        if kind == BlockKind::Rule {
            self.blocks[index].kind = BlockKind::Rule;
            input.set_text("", Vec::new(), 0, window, cx);
            if index + 1 >= self.blocks.len() || !self.blocks[index + 1].kind.has_text() {
                let next = self.new_block(BlockKind::Paragraph, window, cx);
                self.blocks.insert(index + 1, next);
            }
            self.focus_block(index + 1, Caret::Start, window, cx);
            return;
        }
        self.blocks[index].kind = kind;
        input.set_text(&rest, tokens, cursor - marker, window, cx);
    }

    /// Gives the block at `index` another kind, moving its text to the input that kind needs.
    fn set_kind(
        &mut self,
        index: usize,
        kind: BlockKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.doc_redo.clear();
        let code = matches!(kind, BlockKind::Code(_));
        let input = self.blocks[index].input.clone();
        if code == input.is_code() {
            if let BlockKind::Code(language) = &kind {
                input.set_language(language, cx);
            }
            self.blocks[index].kind = kind;
            return;
        }
        let text = input.value(cx).to_string();
        let caret = input.cursor(cx);
        let tokens = Self::tokens_in(&input, 0..text.len(), 0, cx);
        let focused = input.is_focused(window, cx);
        let block = self.new_block(kind, window, cx);
        block.input.set_text(&text, tokens, caret, window, cx);
        self.blocks[index] = block;
        if focused {
            self.focus_block(index, Caret::At(caret), window, cx);
        }
    }

    /// Turns the paragraph at `index` into a code block when it holds only an opening fence.
    fn open_fence(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.blocks[index].kind != BlockKind::Paragraph {
            return false;
        }
        let text = self.blocks[index].input.value(cx).to_string();
        let Some(language) = fence_language(&text) else {
            return false;
        };
        self.doc_redo.clear();
        let block = self.new_block(BlockKind::Code(language), window, cx);
        self.blocks[index] = block;
        if index + 1 == self.blocks.len() {
            let after = self.new_block(BlockKind::Paragraph, window, cx);
            self.blocks.push(after);
        }
        self.focus_block(index, Caret::Start, window, cx);
        self.changed(window, cx);
        true
    }

    fn navigate_to(
        &mut self,
        index: usize,
        caret: Caret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.active;
        self.focus_block(index, caret, window, cx);
        if previous != self.active {
            cx.emit(RichEditorEvent::Change);
        }
    }

    fn focus_block(
        &mut self,
        index: usize,
        caret: Caret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = index.min(self.blocks.len() - 1);
        if !self.blocks[index].kind.has_text() {
            return;
        }
        self.active = index;
        let input = self.blocks[index].input.clone();
        let length = input.len(cx);
        let at = match caret {
            Caret::Start => 0,
            Caret::End => length,
            Caret::At(at) => at.min(length),
        };
        input.set_selected_range(at..at, cx);
        input.focus(window, cx);
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drag.is_some_and(|drag| {
            self.blocks.get(drag.anchor.block).map(|block| block.id) != Some(drag.anchor_id)
        }) {
            self.drag = None;
        }
        self.sync_placeholder(window, cx);
        cx.emit(RichEditorEvent::Change);
        cx.notify();
    }

    /// Splits the block at the caret, the part after it going to a new block below.
    fn split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.doc_redo.clear();
        let index = self.active;
        let kind = self.blocks[index].kind.clone();
        let input = self.blocks[index].input.clone();
        let (text, cursor) = (input.value(cx).to_string(), input.cursor(cx));
        let list = matches!(
            kind,
            BlockKind::Bullet | BlockKind::Ordered | BlockKind::Quote
        );
        if list && text.is_empty() {
            self.set_kind(index, BlockKind::Paragraph, window, cx);
            self.changed(window, cx);
            return;
        }
        let next_kind = if list { kind } else { BlockKind::Paragraph };
        let kept = Self::tokens_in(&input, 0..cursor, 0, cx);
        let moved = Self::tokens_in(&input, cursor..text.len(), -(cursor as isize), cx);
        input.set_text(&text[..cursor], kept, cursor, window, cx);
        let next = self.new_block(next_kind, window, cx);
        next.input.set_text(&text[cursor..], moved, 0, window, cx);
        self.blocks.insert(index + 1, next);
        self.focus_block(index + 1, Caret::Start, window, cx);
        self.changed(window, cx);
    }

    /// Joins the block at `index` onto the one before it.
    fn merge_into_previous(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index == 0 {
            return;
        }
        self.doc_redo.clear();
        if !self.blocks[index - 1].kind.has_text() {
            self.blocks.remove(index - 1);
            self.focus_block(index - 1, Caret::Start, window, cx);
            self.changed(window, cx);
            return;
        }
        let previous = self.blocks[index - 1].input.clone();
        let current = self.blocks[index].input.clone();
        let head = previous.value(cx).to_string();
        let tail = current.value(cx).to_string();
        let mut tokens = Self::tokens_in(&previous, 0..head.len(), 0, cx);
        tokens.extend(Self::tokens_in(
            &current,
            0..tail.len(),
            head.len() as isize,
            cx,
        ));
        let joined = format!("{head}{tail}");
        previous.set_text(&joined, tokens, head.len(), window, cx);
        self.blocks.remove(index);
        self.focus_block(index - 1, Caret::At(head.len()), window, cx);
        self.changed(window, cx);
    }

    fn select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.blocks.is_empty() {
            return;
        }
        let last = self.blocks.len() - 1;
        let last_len = self.blocks[last].input.len(cx);
        self.apply_doc_selection(
            DocPoint {
                block: 0,
                offset: 0,
            },
            DocPoint {
                block: last,
                offset: last_len,
            },
            window,
            cx,
        );
    }

    fn collapse_other_selections(&self, keep: Option<usize>, cx: &mut Context<Self>) {
        for (index, block) in self.blocks.iter().enumerate() {
            if Some(index) == keep || !block.kind.has_text() {
                continue;
            }
            if !block.input.selected_range(cx).is_empty() {
                let cursor = block.input.cursor(cx);
                block.input.set_selected_range(cursor..cursor, cx);
            }
        }
    }

    /// Drops any active cross-block selection without altering the text.
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.selection.take().is_some() {
            let active = self.active.min(self.blocks.len().saturating_sub(1));
            self.collapse_other_selections(Some(active), cx);
            cx.notify();
        }
    }

    fn text_block_near(&self, index: usize, prefer_backward: bool) -> Option<usize> {
        if self.blocks.get(index).is_some_and(|b| b.kind.has_text()) {
            return Some(index);
        }
        if prefer_backward {
            (0..index)
                .rev()
                .find(|&at| self.blocks[at].kind.has_text())
                .or_else(|| {
                    (index + 1..self.blocks.len()).find(|&at| self.blocks[at].kind.has_text())
                })
        } else {
            (index + 1..self.blocks.len())
                .find(|&at| self.blocks[at].kind.has_text())
                .or_else(|| (0..index).rev().find(|&at| self.blocks[at].kind.has_text()))
        }
    }

    fn apply_doc_selection(
        &mut self,
        anchor: DocPoint,
        focus: DocPoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_doc_selection_with_affinity(anchor, focus, false, window, cx);
    }

    fn apply_doc_selection_with_affinity(
        &mut self,
        anchor: DocPoint,
        focus: DocPoint,
        focus_affinity: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.blocks.is_empty() {
            return;
        }
        let last = self.blocks.len() - 1;
        let anchor = DocPoint {
            block: anchor.block.min(last),
            offset: anchor.offset,
        };
        let focus = DocPoint {
            block: focus.block.min(last),
            offset: focus.offset,
        };
        if anchor.block == focus.block && self.blocks[anchor.block].kind.has_text() {
            self.updating_selection = true;
            self.selection = None;
            self.collapse_other_selections(Some(anchor.block), cx);
            let input = self.blocks[anchor.block].input.clone();
            let len = input.len(cx);
            let a = anchor.offset.min(len);
            let f = focus.offset.min(len);
            let (range, reversed) = if f < a { (f..a, true) } else { (a..f, false) };
            if input.selected_range(cx) != range
                || input.is_selection_reversed(cx) != reversed
                || input.cursor_line_end_affinity(cx) != focus_affinity
            {
                input.set_selected_range_with_affinity(range, reversed, focus_affinity, cx);
            }
            let switched = self.active != anchor.block;
            self.active = anchor.block;
            if !input.is_focused(window, cx) {
                input.focus(window, cx);
            }
            self.updating_selection = false;
            if switched {
                cx.emit(RichEditorEvent::Change);
            }
            cx.notify();
            return;
        }

        let forward = focus >= anchor;
        let focus_target = self
            .text_block_near(focus.block, forward)
            .unwrap_or(self.active.min(last));
        let focus_revision = self.blocks[focus_target].input.text_revision(cx);
        let focus_snapshot = self.block_snapshot(focus_target, cx);
        let block_revisions = self
            .blocks
            .iter()
            .map(|block| (block.id, block.input.text_revision(cx)))
            .collect();
        let (start, end) = if anchor <= focus {
            (anchor, focus)
        } else {
            (focus, anchor)
        };
        let whole_document = start.block == 0
            && start.offset == 0
            && end.block == last
            && (!self.blocks[last].kind.has_text()
                || end.offset >= self.blocks[last].input.len(cx));
        let focus_len = self.blocks[focus_target].input.len(cx);
        let projected_range = if focus_target < start.block {
            focus_len..focus_len
        } else if focus_target > end.block {
            0..0
        } else if focus_target == start.block {
            start.offset.min(focus_len)..focus_len
        } else if focus_target == end.block {
            0..end.offset.min(focus_len)
        } else {
            0..focus_len
        };
        let selection = DocSelection {
            anchor,
            focus,
            focus_target,
            focus_revision,
            focus_history: self.blocks[focus_target].input.history_checkpoint(cx),
            projected_range,
            focus_snapshot,
            block_revisions,
            whole_document,
        };
        self.updating_selection = true;
        self.selection = Some(selection);
        for (index, block) in self.blocks.iter().enumerate() {
            if !block.kind.has_text() {
                continue;
            }
            let input = block.input.clone();
            let len = input.len(cx);
            let (range, reversed, affinity) = if index < start.block {
                if index == focus_target {
                    (len..len, false, false)
                } else {
                    if input.selected_range(cx).is_empty() {
                        continue;
                    }
                    (0..0, false, false)
                }
            } else if index > end.block {
                if index == focus_target {
                    (0..0, false, false)
                } else {
                    if input.selected_range(cx).is_empty() {
                        continue;
                    }
                    (0..0, false, false)
                }
            } else if index == start.block {
                let affinity = if index == focus.block {
                    focus_affinity
                } else {
                    false
                };
                (start.offset.min(len)..len, !forward, affinity)
            } else if index == end.block {
                let affinity = if index == focus.block {
                    focus_affinity
                } else {
                    false
                };
                (0..end.offset.min(len), false, affinity)
            } else {
                (0..len, false, false)
            };
            if input.selected_range(cx) != range
                || input.is_selection_reversed(cx) != reversed
                || input.cursor_line_end_affinity(cx) != affinity
            {
                input.set_selected_range_with_affinity(range, reversed, affinity, cx);
            }
        }
        let switched = self.active != focus_target;
        self.active = focus_target;
        let focus_input = self.blocks[focus_target].input.clone();
        if !focus_input.is_focused(window, cx) {
            focus_input.focus(window, cx);
        }
        self.updating_selection = false;
        if switched {
            cx.emit(RichEditorEvent::Change);
        }
        cx.notify();
    }

    fn is_whole_document_selected(&self, selection: &DocSelection, cx: &App) -> bool {
        let (start, end) = selection.ordered();
        let last = self.blocks.len().saturating_sub(1);
        start.block == 0
            && start.offset == 0
            && end.block == last
            && (!self.blocks[last].kind.has_text() || end.offset >= self.blocks[last].input.len(cx))
    }

    /// Markdown of the active selection, whether inside one block or spanning blocks.
    pub fn selected_markdown(&self, cx: &App) -> Option<String> {
        if let Some(selection) = &self.selection {
            if self.is_whole_document_selected(selection, cx) {
                return Some(document::to_markdown_raw(&self.blocks(cx)));
            }
            let (start, end) = selection.ordered();
            let last = self.blocks.len().checked_sub(1)?;
            let start_block = start.block.min(last);
            let end_block = end.block.min(last);
            let mut slice = Vec::with_capacity(end_block - start_block + 1);
            for (offset_index, block) in self.blocks[start_block..=end_block].iter().enumerate() {
                let index = start_block + offset_index;
                let text = block.input.value(cx);
                let (kind, body) = if index == start_block {
                    let from = clamp_char_boundary(&text, start.offset);
                    let kind = if !block.kind.has_text()
                        || (from < text.len() && (from == 0 || block.input.is_code()))
                    {
                        block.kind.clone()
                    } else {
                        BlockKind::Paragraph
                    };
                    (kind, text[from..].to_owned())
                } else if index == end_block {
                    let to = clamp_char_boundary(&text, end.offset);
                    let kind = if to == 0 && block.kind.has_text() {
                        BlockKind::Paragraph
                    } else {
                        block.kind.clone()
                    };
                    (kind, text[..to].to_owned())
                } else {
                    (block.kind.clone(), text.to_string())
                };
                slice.push(BlockData::new(kind, body));
            }
            return Some(document::to_markdown_raw(&slice));
        }
        let input = self.active_block();
        let range = input.selected_range(cx);
        if range.is_empty() {
            return None;
        }
        let text = input.value(cx);
        let end = clamp_char_boundary(&text, range.end);
        let start = clamp_char_boundary(&text, range.start).min(end);
        Some(text[start..end].to_owned())
    }

    /// Deletes the active cross-block selection, merging the remaining start and end blocks.
    fn delete_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.delete_selection_recorded(true, window, cx);
    }

    fn delete_selection_recorded(
        &mut self,
        record_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self.selection.take() else {
            return;
        };
        let before = record_undo.then(|| self.begin_doc_edit(Some(&selection), cx));
        if self.is_whole_document_selected(&selection, cx) {
            self.clear_all_inner(window, cx);
            if let Some(before) = before {
                self.record_doc_undo(before, cx);
            }
            return;
        }
        let (start, end) = selection.ordered();
        let s = start.block.min(self.blocks.len() - 1);
        let e = end.block.min(self.blocks.len() - 1);
        if self.blocks[s].kind.has_text() {
            let head_input = self.blocks[s].input.clone();
            let head_text = head_input.value(cx).to_string();
            let s_off = clamp_char_boundary(&head_text, start.offset);
            if e > s && self.blocks[e].kind.has_text() {
                let tail_input = self.blocks[e].input.clone();
                let tail_text = tail_input.value(cx).to_string();
                let e_off = clamp_char_boundary(&tail_text, end.offset);
                let tail_tokens =
                    Self::tokens_in(&tail_input, e_off..tail_text.len(), -(e_off as isize), cx);
                if head_input.is_code() && !tail_tokens.is_empty() {
                    self.blocks.drain((s + 1)..e);
                    head_input.set_text(&head_text[..s_off], Vec::new(), s_off, window, cx);
                    tail_input.set_text(&tail_text[e_off..], tail_tokens, 0, window, cx);
                    self.focus_block(s, Caret::At(s_off), window, cx);
                } else {
                    let mut tokens = Self::tokens_in(&head_input, 0..s_off, 0, cx);
                    tokens.extend(Self::tokens_in(
                        &tail_input,
                        e_off..tail_text.len(),
                        s_off as isize - e_off as isize,
                        cx,
                    ));
                    let joined = format!("{}{}", &head_text[..s_off], &tail_text[e_off..]);
                    self.blocks.drain((s + 1)..=e);
                    head_input.set_text(&joined, tokens, s_off, window, cx);
                    self.focus_block(s, Caret::At(s_off), window, cx);
                }
            } else {
                let tokens = Self::tokens_in(&head_input, 0..s_off, 0, cx);
                if e > s {
                    self.blocks.drain((s + 1)..=e);
                }
                head_input.set_text(&head_text[..s_off], tokens, s_off, window, cx);
                self.focus_block(s, Caret::At(s_off), window, cx);
            }
        } else if self.blocks[e].kind.has_text() {
            let tail_input = self.blocks[e].input.clone();
            let tail_text = tail_input.value(cx).to_string();
            let e_off = clamp_char_boundary(&tail_text, end.offset);
            let tokens =
                Self::tokens_in(&tail_input, e_off..tail_text.len(), -(e_off as isize), cx);
            self.blocks.drain(s..e);
            tail_input.set_text(&tail_text[e_off..], tokens, 0, window, cx);
            self.focus_block(s, Caret::At(0), window, cx);
        } else {
            self.blocks.drain(s..=e);
            let target = self
                .text_block_near(s.min(self.blocks.len().saturating_sub(1)), true)
                .unwrap_or_else(|| {
                    let paragraph = self.new_block(BlockKind::Paragraph, window, cx);
                    self.blocks.insert(s, paragraph);
                    s
                });
            self.focus_block(target, Caret::Start, window, cx);
        }
        if let Some(before) = before {
            self.record_doc_undo(before, cx);
        }
        self.changed(window, cx);
    }

    /// Empties the document into the block the caret is in, which keeps the focus.
    #[cfg(test)]
    fn clear_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.begin_doc_edit(self.selection.as_ref(), cx);
        self.clear_all_inner(window, cx);
        self.record_doc_undo(before, cx);
    }

    fn clear_all_inner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection = None;
        self.drag = None;
        self.pending_relabels.clear();
        let index = self.active.min(self.blocks.len() - 1);
        let kept = self.blocks.remove(index);
        self.blocks.clear();
        self.blocks.push(kept);
        self.active = 0;
        let input = self.blocks[0].input.clone();
        input.set_text("", Vec::new(), 0, window, cx);
        self.set_kind(0, BlockKind::Paragraph, window, cx);
        self.changed(window, cx);
    }

    fn current_anchor(&self, cx: &App) -> DocPoint {
        if let Some(selection) = &self.selection {
            return selection.anchor;
        }
        let index = self.active.min(self.blocks.len() - 1);
        let input = &self.blocks[index].input;
        let range = input.selected_range(cx);
        let offset = if input.is_selection_reversed(cx) {
            range.end
        } else {
            range.start
        };
        DocPoint {
            block: index,
            offset,
        }
    }

    /// Keys that act while a cross-block selection is active; `None` lets the key go on,
    /// the selection dropped.
    fn selection_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let selection = self.selection.clone()?;
        let modifiers = &keystroke.modifiers;
        let any_ctrl = modifiers.control || modifiers.platform;
        let primary = primary_modifier(modifiers);
        let (start, end) = selection.ordered();
        let focus_block = selection.focus.block.min(self.blocks.len() - 1);
        let focus_has_text = self.blocks[focus_block].kind.has_text();
        let focus_input = &self.blocks[focus_block].input;
        let focus_cursor = focus_input.cursor(cx);
        let focus_len = focus_input.len(cx);

        if mark_shortcut(
            &keystroke.key,
            modifiers.control,
            modifiers.platform,
            modifiers.alt,
            modifiers.shift,
        )
        .is_some()
        {
            return Some(true);
        }

        match keystroke.key.as_str() {
            "backspace" | "delete" if !any_ctrl && !modifiers.alt => {
                self.delete_selection(window, cx);
                Some(true)
            }
            "a" if primary && !modifiers.shift && !modifiers.alt => {
                self.select_all(window, cx);
                Some(true)
            }
            "c" | "x" if primary && !modifiers.shift && !modifiers.alt => {
                if let Some(text) = self.selected_markdown(cx) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                if keystroke.key == "x" {
                    self.delete_selection(window, cx);
                }
                Some(true)
            }
            "v" if primary && !modifiers.alt => Some(false),
            "escape" if !any_ctrl && !modifiers.alt && !modifiers.shift => {
                let target = self
                    .text_block_near(selection.focus.block, true)
                    .unwrap_or(0);
                let offset = if target == selection.focus.block {
                    selection.focus.offset
                } else {
                    0
                };
                self.clear_selection(cx);
                self.navigate_to(target, Caret::At(offset), window, cx);
                Some(true)
            }
            "shift" | "control" | "alt" | "platform" | "function" => Some(false),
            "home" if primary && modifiers.shift && !modifiers.alt => {
                self.apply_doc_selection(
                    selection.anchor,
                    DocPoint {
                        block: 0,
                        offset: 0,
                    },
                    window,
                    cx,
                );
                Some(true)
            }
            "end" if primary && modifiers.shift && !modifiers.alt => {
                let last = self.blocks.len() - 1;
                let last_len = self.blocks[last].input.len(cx);
                self.apply_doc_selection(
                    selection.anchor,
                    DocPoint {
                        block: last,
                        offset: last_len,
                    },
                    window,
                    cx,
                );
                Some(true)
            }
            "up" if primary && modifiers.shift && !modifiers.alt && cfg!(target_os = "macos") => {
                self.apply_doc_selection(
                    selection.anchor,
                    DocPoint {
                        block: 0,
                        offset: 0,
                    },
                    window,
                    cx,
                );
                Some(true)
            }
            "down" if primary && modifiers.shift && !modifiers.alt && cfg!(target_os = "macos") => {
                let last = self.blocks.len() - 1;
                let last_len = self.blocks[last].input.len(cx);
                self.apply_doc_selection(
                    selection.anchor,
                    DocPoint {
                        block: last,
                        offset: last_len,
                    },
                    window,
                    cx,
                );
                Some(true)
            }
            "home" | "end" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                Some(!focus_has_text)
            }
            "left" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                if !focus_has_text || focus_cursor == 0 {
                    if let Some(target) = (0..focus_block)
                        .rev()
                        .find(|&at| self.blocks[at].kind.has_text())
                    {
                        let offset = self.blocks[target].input.len(cx);
                        self.apply_doc_selection(
                            selection.anchor,
                            DocPoint {
                                block: target,
                                offset,
                            },
                            window,
                            cx,
                        );
                    }
                    Some(true)
                } else {
                    Some(false)
                }
            }
            "right" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                if !focus_has_text || focus_cursor >= focus_len {
                    if let Some(target) = (focus_block + 1..self.blocks.len())
                        .find(|&at| self.blocks[at].kind.has_text())
                    {
                        self.apply_doc_selection(
                            selection.anchor,
                            DocPoint {
                                block: target,
                                offset: 0,
                            },
                            window,
                            cx,
                        );
                    }
                    Some(true)
                } else {
                    Some(false)
                }
            }
            "up" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                if !focus_has_text || self.caret_line(cx).0 {
                    if let Some(target) = (0..focus_block)
                        .rev()
                        .find(|&at| self.blocks[at].kind.has_text())
                    {
                        let offset = self.blocks[target].input.len(cx);
                        self.apply_doc_selection(
                            selection.anchor,
                            DocPoint {
                                block: target,
                                offset,
                            },
                            window,
                            cx,
                        );
                    }
                    Some(true)
                } else {
                    Some(false)
                }
            }
            "down" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                if !focus_has_text || self.caret_line(cx).1 {
                    if let Some(target) = (focus_block + 1..self.blocks.len())
                        .find(|&at| self.blocks[at].kind.has_text())
                    {
                        self.apply_doc_selection(
                            selection.anchor,
                            DocPoint {
                                block: target,
                                offset: 0,
                            },
                            window,
                            cx,
                        );
                    }
                    Some(true)
                } else {
                    Some(false)
                }
            }
            "left" | "up" if !modifiers.shift && !any_ctrl && !modifiers.alt => {
                self.clear_selection(cx);
                if let Some(target) = self.text_block_near(start.block, false) {
                    let offset = if target == start.block {
                        start.offset
                    } else {
                        0
                    };
                    self.navigate_to(target, Caret::At(offset), window, cx);
                }
                Some(true)
            }
            "right" | "down" if !modifiers.shift && !any_ctrl && !modifiers.alt => {
                self.clear_selection(cx);
                if let Some(target) = self.text_block_near(end.block, true) {
                    let offset = if target == end.block {
                        end.offset
                    } else {
                        self.blocks[target].input.len(cx)
                    };
                    self.navigate_to(target, Caret::At(offset), window, cx);
                }
                Some(true)
            }
            "left" | "right" | "up" | "down" | "home" | "end" if !modifiers.shift => {
                self.clear_selection(cx);
                None
            }
            "enter" if modifiers.shift && !any_ctrl && !modifiers.alt => {
                let before = self.begin_doc_edit(Some(&selection), cx);
                let starts_at_rule = self.blocks[start.block].kind == BlockKind::Rule;
                let ends_at_rule = self.blocks[end.block].kind == BlockKind::Rule;
                if starts_at_rule && ends_at_rule {
                    self.selection = None;
                    let paragraph = self.new_block(BlockKind::Paragraph, window, cx);
                    self.blocks.splice(start.block..=end.block, [paragraph]);
                    self.focus_block(start.block, Caret::Start, window, cx);
                    self.changed(window, cx);
                } else {
                    self.delete_selection_recorded(false, window, cx);
                    let active = self.active.min(self.blocks.len() - 1);
                    if starts_at_rule && self.blocks[active].input.is_code() {
                        let paragraph = self.new_block(BlockKind::Paragraph, window, cx);
                        self.blocks.insert(active, paragraph);
                        self.focus_block(active, Caret::Start, window, cx);
                        self.changed(window, cx);
                    } else if matches!(self.blocks[active].kind, BlockKind::Code(_)) {
                        let input = self.blocks[active].input.clone();
                        let existing = input.value(cx).to_string();
                        let range = input.selected_range(cx);
                        let s_off = clamp_char_boundary(&existing, range.start);
                        let e_off = clamp_char_boundary(&existing, range.end).max(s_off);
                        let joined = format!("{}\n{}", &existing[..s_off], &existing[e_off..]);
                        input.set_text(&joined, Vec::new(), s_off + 1, window, cx);
                        self.changed(window, cx);
                    } else {
                        self.split(window, cx);
                    }
                }
                self.reset_active_input_history(window, cx);
                self.record_doc_undo(before, cx);
                Some(true)
            }
            _ if keystroke.key_char.is_some() && !any_ctrl && !modifiers.alt => Some(false),
            _ => None,
        }
    }

    fn hit_block_at(&self, position: Point<Pixels>, cx: &App) -> Option<usize> {
        self.blocks.iter().enumerate().find_map(|(index, block)| {
            (block.kind.has_text() && block.input.input_bounds(cx).contains(&position))
                .then_some(index)
        })
    }

    fn doc_point_for_position(&self, position: Point<Pixels>, cx: &App) -> Option<DocHit> {
        let layouts = self.block_layouts.borrow();
        let mut measured: Vec<(usize, Bounds<Pixels>)> = layouts
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let layout = (*slot)?;
                let block = self.blocks.get(index)?;
                (block.id == layout.id).then_some((index, layout.bounds))
            })
            .collect();
        drop(layouts);
        if measured.is_empty() {
            for (index, block) in self.blocks.iter().enumerate() {
                if block.kind.has_text() {
                    let bounds = block.input.input_bounds(cx);
                    if !bounds.is_empty() {
                        measured.push((index, bounds));
                    }
                }
            }
        }
        let &(first_index, first_bounds) = measured.first()?;
        if position.y < first_bounds.top() {
            return Some(DocHit {
                point: DocPoint {
                    block: first_index,
                    offset: 0,
                },
                line_end_affinity: false,
            });
        }
        let &(last_index, last_bounds) = measured.last()?;
        if position.y > last_bounds.bottom() {
            let offset = if self.blocks[last_index].kind.has_text() {
                self.blocks[last_index].input.len(cx)
            } else {
                0
            };
            return Some(DocHit {
                point: DocPoint {
                    block: last_index,
                    offset,
                },
                line_end_affinity: false,
            });
        }

        for pair in measured.windows(2) {
            let (i, a) = pair[0];
            let (j, b) = pair[1];
            if position.y >= a.top() && position.y <= a.bottom() {
                return Some(self.point_in_block(i, position, cx));
            }
            if position.y > a.bottom() && position.y < b.top() {
                let mid = (a.bottom() + b.top()) / 2.;
                return if position.y <= mid {
                    Some(self.point_in_block(i, point(position.x, a.bottom() - px(1.)), cx))
                } else {
                    Some(self.point_in_block(j, point(position.x, b.top() + px(1.)), cx))
                };
            }
        }
        Some(self.point_in_block(last_index, position, cx))
    }

    fn point_in_block(&self, index: usize, position: Point<Pixels>, cx: &App) -> DocHit {
        if !self.blocks[index].kind.has_text() {
            return DocHit {
                point: DocPoint {
                    block: index,
                    offset: 0,
                },
                line_end_affinity: false,
            };
        }
        let (offset, line_end_affinity) = self.blocks[index]
            .input
            .index_for_mouse_position(position, cx);
        DocHit {
            point: DocPoint {
                block: index,
                offset,
            },
            line_end_affinity,
        }
    }

    fn on_capture_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || self.picking_language.is_some() {
            return;
        }
        if self.in_code_header(event.position, cx) {
            return;
        }
        let hit_block = self.hit_block_at(event.position, cx);
        if event.modifiers.shift {
            if !self.is_focused(window, cx) {
                return;
            }
            let Some(target) = self.doc_point_for_position(event.position, cx) else {
                return;
            };
            let anchor = self.current_anchor(cx);
            if target.point.block != anchor.block
                || self.selection.is_some()
                || hit_block != Some(anchor.block)
            {
                gpui_kit::base::GlobalState::suppress_text_selection(cx);
                self.apply_doc_selection_with_affinity(
                    anchor,
                    target.point,
                    target.line_end_affinity,
                    window,
                    cx,
                );
                self.drag = Some(DragState {
                    anchor_id: self.blocks[anchor.block].id,
                    anchor,
                    anchor_range: None,
                    capture_word_range: false,
                    started_in_block: None,
                    last_position: event.position,
                });
                window.prevent_default();
                cx.stop_propagation();
            }
            return;
        }

        if let Some(index) = hit_block {
            let switched = self.active != index;
            self.selection = None;
            self.collapse_other_selections(Some(index), cx);
            self.active = index;
            let (offset, _) = self.blocks[index]
                .input
                .index_for_mouse_position(event.position, cx);
            self.drag = Some(DragState {
                anchor_id: self.blocks[index].id,
                anchor: DocPoint {
                    block: index,
                    offset,
                },
                anchor_range: None,
                capture_word_range: event.click_count >= 2,
                started_in_block: Some(index),
                last_position: event.position,
            });
            if switched {
                cx.emit(RichEditorEvent::Change);
            }
            return;
        }

        // Clicked in padding, a margin gap, a list marker, a rule, or below the last block.
        window.prevent_default();
        gpui_kit::base::GlobalState::suppress_text_selection(cx);
        self.selection = None;
        self.collapse_other_selections(None, cx);
        let Some(target) = self.doc_point_for_position(event.position, cx) else {
            self.focus(window, cx);
            return;
        };
        if let Some(focus_target) = self.text_block_near(target.point.block, true) {
            let (offset, affinity) = if focus_target == target.point.block {
                (target.point.offset, target.line_end_affinity)
            } else if focus_target > target.point.block {
                (0, false)
            } else {
                (self.blocks[focus_target].input.len(cx), false)
            };
            self.navigate_to(focus_target, Caret::At(offset), window, cx);
            if affinity {
                self.blocks[focus_target]
                    .input
                    .set_selected_range_with_affinity(offset..offset, false, true, cx);
            }
        }
        self.drag = Some(DragState {
            anchor_id: self.blocks[target.point.block].id,
            anchor: target.point,
            anchor_range: None,
            capture_word_range: false,
            started_in_block: None,
            last_position: event.position,
        });
    }

    fn in_code_header(&self, position: Point<Pixels>, cx: &App) -> bool {
        let layouts = self.block_layouts.borrow();
        self.blocks.iter().enumerate().any(|(index, block)| {
            if !matches!(block.kind, BlockKind::Code(_)) {
                return false;
            }
            let Some(Some(layout)) = layouts.get(index) else {
                return false;
            };
            if layout.id != block.id || !layout.bounds.contains(&position) {
                return false;
            }
            let input_bounds = block.input.input_bounds(cx);
            if !input_bounds.is_empty() {
                position.y < input_bounds.top()
            } else {
                position.y < layout.bounds.top() + px(28.)
            }
        })
    }

    fn on_drag_move(
        &mut self,
        position: Point<Pixels>,
        force_single: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut drag) = self.drag else {
            return;
        };
        if drag.capture_word_range {
            drag.capture_word_range = false;
            if let Some(index) = drag.started_in_block
                && index < self.blocks.len()
            {
                let range = self.blocks[index].input.selected_range(cx);
                if !range.is_empty() {
                    drag.anchor_range = Some((index, range.start, range.end));
                }
            }
        }
        drag.last_position = position;
        self.drag = Some(drag);

        let Some(target) = self.doc_point_for_position(position, cx) else {
            return;
        };
        if target.point.block == drag.anchor.block {
            if self.selection.is_some()
                || force_single
                || drag.started_in_block != Some(drag.anchor.block)
            {
                let (anchor, focus, affinity) = match drag.anchor_range {
                    Some((block, start, end)) if block == target.point.block => {
                        if target.point.offset < start {
                            (
                                DocPoint { block, offset: end },
                                target.point,
                                target.line_end_affinity,
                            )
                        } else if target.point.offset < end {
                            (
                                DocPoint {
                                    block,
                                    offset: start,
                                },
                                DocPoint { block, offset: end },
                                false,
                            )
                        } else {
                            (
                                DocPoint {
                                    block,
                                    offset: start,
                                },
                                target.point,
                                target.line_end_affinity,
                            )
                        }
                    }
                    _ => (drag.anchor, target.point, target.line_end_affinity),
                };
                self.apply_doc_selection_with_affinity(anchor, focus, affinity, window, cx);
            }
            return;
        }

        let anchor = match drag.anchor_range {
            Some((block, start, end)) => {
                let offset = if target.point.block < block {
                    end
                } else {
                    start
                };
                DocPoint { block, offset }
            }
            None => drag.anchor,
        };
        self.apply_doc_selection_with_affinity(
            anchor,
            target.point,
            target.line_end_affinity,
            window,
            cx,
        );
    }

    fn on_mouse_up(&mut self) {
        self.drag = None;
    }

    /// Whether the caret is on the document's first line as shown.
    pub fn on_first_line(&self, cx: &App) -> bool {
        self.active == 0 && self.caret_line(cx).0
    }

    /// Whether the caret is on the document's last line as shown.
    pub fn on_last_line(&self, cx: &App) -> bool {
        self.active + 1 >= self.blocks.len() && self.caret_line(cx).1
    }

    /// The caret in window coordinates, from the last layout.
    pub fn caret_bounds(&self, cx: &App) -> Option<Bounds<Pixels>> {
        self.active_block()
            .caret_geometry(cx)
            .map(|(caret, _, _)| caret)
    }

    /// Where the caret sits in its block: on the first or the last line as shown.
    fn caret_line(&self, cx: &App) -> (bool, bool) {
        let input = self.active_block();
        let text = input.value(cx);
        let cursor = input.cursor(cx);
        let Some((caret, line_height, bounds)) = input.caret_geometry(cx) else {
            return (
                !text[..cursor].contains('\n'),
                !text[cursor..].contains('\n'),
            );
        };
        let row = ((caret.top() - bounds.top()) / line_height).floor().max(0.) as usize;
        (row == 0, row + 1 >= input.rows(cx))
    }

    /// Keys that move across blocks or shape them. The owner calls this from its keystroke
    /// interceptor, after its own menus had their turn; `true` when the key was used.
    pub fn handle_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_focused(window, cx) {
            return false;
        }
        if self.selection.is_some()
            && let Some(handled) = self.selection_key(keystroke, window, cx)
        {
            return handled;
        }
        let modifiers = &keystroke.modifiers;
        let index = self.active.min(self.blocks.len() - 1);
        let code = matches!(self.blocks[index].kind, BlockKind::Code(_));
        let (cursor, length, selected) = {
            let input = &self.blocks[index].input;
            (
                input.cursor(cx),
                input.len(cx),
                !input.selected_range(cx).is_empty(),
            )
        };
        if !code
            && let Some(mark) = mark_shortcut(
                &keystroke.key,
                modifiers.control,
                modifiers.platform,
                modifiers.alt,
                modifiers.shift,
            )
        {
            self.toggle_mark(index, mark, window, cx);
            return true;
        }
        let any_ctrl = modifiers.control || modifiers.platform;
        let primary = primary_modifier(modifiers);
        match keystroke.key.as_str() {
            "enter" if any_ctrl && !modifiers.alt => {
                cx.emit(RichEditorEvent::Submit);
                true
            }
            "enter" if modifiers.alt => false,
            "enter" if modifiers.shift => {
                if code {
                    return false;
                }
                if !self.open_fence(index, window, cx) {
                    self.split(window, cx);
                }
                true
            }
            "enter" => {
                if code {
                    return false;
                }
                if !self.open_fence(index, window, cx) {
                    cx.emit(RichEditorEvent::Submit);
                }
                true
            }
            "z" if primary && !modifiers.shift && !modifiers.alt => {
                if self.active_block().can_undo(cx) {
                    self.clear_selection(cx);
                    false
                } else {
                    self.undo_doc(window, cx)
                }
            }
            "z" if primary && modifiers.shift && !modifiers.alt => {
                if self.active_block().can_redo(cx) {
                    self.clear_selection(cx);
                    false
                } else {
                    self.redo_doc(window, cx)
                }
            }
            "y" if primary && !modifiers.shift && !modifiers.alt && !cfg!(target_os = "macos") => {
                if self.active_block().can_redo(cx) {
                    self.clear_selection(cx);
                    false
                } else {
                    self.redo_doc(window, cx)
                }
            }
            "a" if primary && !modifiers.shift && !modifiers.alt && self.blocks.len() > 1 => {
                self.select_all(window, cx);
                true
            }
            "home" if primary && modifiers.shift && !modifiers.alt && self.blocks.len() > 1 => {
                let anchor = self.current_anchor(cx);
                self.apply_doc_selection(
                    anchor,
                    DocPoint {
                        block: 0,
                        offset: 0,
                    },
                    window,
                    cx,
                );
                true
            }
            "end" if primary && modifiers.shift && !modifiers.alt && self.blocks.len() > 1 => {
                let anchor = self.current_anchor(cx);
                let last = self.blocks.len() - 1;
                let last_len = self.blocks[last].input.len(cx);
                self.apply_doc_selection(
                    anchor,
                    DocPoint {
                        block: last,
                        offset: last_len,
                    },
                    window,
                    cx,
                );
                true
            }
            "up" if primary
                && modifiers.shift
                && !modifiers.alt
                && cfg!(target_os = "macos")
                && self.blocks.len() > 1 =>
            {
                let anchor = self.current_anchor(cx);
                self.apply_doc_selection(
                    anchor,
                    DocPoint {
                        block: 0,
                        offset: 0,
                    },
                    window,
                    cx,
                );
                true
            }
            "down"
                if primary
                    && modifiers.shift
                    && !modifiers.alt
                    && cfg!(target_os = "macos")
                    && self.blocks.len() > 1 =>
            {
                let anchor = self.current_anchor(cx);
                let last = self.blocks.len() - 1;
                let last_len = self.blocks[last].input.len(cx);
                self.apply_doc_selection(
                    anchor,
                    DocPoint {
                        block: last,
                        offset: last_len,
                    },
                    window,
                    cx,
                );
                true
            }
            _ if any_ctrl || modifiers.alt => false,
            "backspace" if cursor == 0 && !selected => {
                if self.blocks[index].kind != BlockKind::Paragraph {
                    let code_with_text = code && length > 0;
                    if code_with_text {
                        return false;
                    }
                    self.set_kind(index, BlockKind::Paragraph, window, cx);
                    self.changed(window, cx);
                    return true;
                }
                if index == 0 {
                    return false;
                }
                self.merge_into_previous(index, window, cx);
                true
            }
            "delete" if cursor == length && !selected && index + 1 < self.blocks.len() => {
                self.merge_into_previous(index + 1, window, cx);
                true
            }
            "up" if modifiers.shift && index > 0 && self.caret_line(cx).0 => {
                let target = (0..index).rev().find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    let anchor = self.current_anchor(cx);
                    let offset = self.blocks[target].input.len(cx);
                    self.apply_doc_selection(
                        anchor,
                        DocPoint {
                            block: target,
                            offset,
                        },
                        window,
                        cx,
                    );
                    true
                })
            }
            "down" if modifiers.shift && index + 1 < self.blocks.len() && self.caret_line(cx).1 => {
                let target =
                    (index + 1..self.blocks.len()).find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    let anchor = self.current_anchor(cx);
                    self.apply_doc_selection(
                        anchor,
                        DocPoint {
                            block: target,
                            offset: 0,
                        },
                        window,
                        cx,
                    );
                    true
                })
            }
            "left" if modifiers.shift && cursor == 0 && index > 0 => {
                let target = (0..index).rev().find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    let anchor = self.current_anchor(cx);
                    let offset = self.blocks[target].input.len(cx);
                    self.apply_doc_selection(
                        anchor,
                        DocPoint {
                            block: target,
                            offset,
                        },
                        window,
                        cx,
                    );
                    true
                })
            }
            "right" if modifiers.shift && cursor == length && index + 1 < self.blocks.len() => {
                let target =
                    (index + 1..self.blocks.len()).find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    let anchor = self.current_anchor(cx);
                    self.apply_doc_selection(
                        anchor,
                        DocPoint {
                            block: target,
                            offset: 0,
                        },
                        window,
                        cx,
                    );
                    true
                })
            }
            "up" if !modifiers.shift && index > 0 && self.caret_line(cx).0 => {
                let target = (0..index).rev().find(|at| self.blocks[*at].kind.has_text());
                match target {
                    Some(target) => {
                        self.navigate_to(target, Caret::End, window, cx);
                        true
                    }
                    None => false,
                }
            }
            "down" | "right"
                if code
                    && !modifiers.shift
                    && !selected
                    && index + 1 == self.blocks.len()
                    && (keystroke.key == "down" && self.caret_line(cx).1 || cursor == length) =>
            {
                self.doc_redo.clear();
                let after = self.new_block(BlockKind::Paragraph, window, cx);
                self.blocks.push(after);
                self.focus_block(index + 1, Caret::Start, window, cx);
                self.changed(window, cx);
                true
            }
            "down"
                if !modifiers.shift && index + 1 < self.blocks.len() && self.caret_line(cx).1 =>
            {
                let target =
                    (index + 1..self.blocks.len()).find(|at| self.blocks[*at].kind.has_text());
                match target {
                    Some(target) => {
                        self.navigate_to(target, Caret::Start, window, cx);
                        true
                    }
                    None => false,
                }
            }
            "left" if !modifiers.shift && cursor == 0 && !selected && index > 0 => {
                let target = (0..index).rev().find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    self.navigate_to(target, Caret::End, window, cx);
                    true
                })
            }
            "right" if !modifiers.shift && cursor == length && !selected => {
                let target =
                    (index + 1..self.blocks.len()).find(|at| self.blocks[*at].kind.has_text());
                target.is_some_and(|target| {
                    self.navigate_to(target, Caret::Start, window, cx);
                    true
                })
            }
            _ => false,
        }
    }

    /// Wraps the selection of the block at `index` in `mark`'s markers, or unwraps it.
    fn toggle_mark(
        &mut self,
        index: usize,
        mark: Mark,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_selection(cx);
        let input = self.blocks[index].input.clone();
        let text = input.value(cx).to_string();
        let (edits, selection) = marks::toggle(&text, input.selected_range(cx), mark);
        for (range, replacement) in edits {
            input.replace_range(range, replacement, window, cx);
        }
        input.set_selected_range(selection, cx);
        self.changed(window, cx);
    }

    fn set_language(
        &mut self,
        id: u64,
        language: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picking_language = None;
        if let Some(index) = self.index_of(id) {
            self.set_kind(index, BlockKind::Code(language), window, cx);
            self.focus_block(index, Caret::End, window, cx);
        }
        self.changed(window, cx);
    }

    fn language_options(&self, cx: &App) -> Vec<(&'static str, SharedString)> {
        let query = self.language_search.read(cx).value().to_string();
        let plain = query
            .trim()
            .is_empty()
            .then(|| ("", self.labels.plain.clone()));
        plain
            .into_iter()
            .chain(
                search_code_languages(&query)
                    .into_iter()
                    .map(|language| (language.id, SharedString::from(language.label))),
            )
            .collect()
    }

    fn pick_first_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.language_options(cx).first().map(|(id, _)| *id);
        if let (Some(id), Some(language)) = (self.picking_language, first) {
            self.set_language(id, language.to_owned(), window, cx);
        }
    }

    fn open_language_picker(
        &mut self,
        id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picking_language = id;
        self.language_search
            .update(cx, |search, cx| search.set_value("", window, cx));
        cx.notify();
    }

    fn render_language_picker(
        &self,
        id: u64,
        language: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let label: SharedString = if language.is_empty() {
            self.labels.plain.clone()
        } else {
            code_language_label(language).into()
        };
        let current = code_language_id(language);
        let open = self.picking_language == Some(id);
        let options = if open {
            self.language_options(cx)
        } else {
            Vec::new()
        };
        let none = self.labels.none.clone();
        let search = self.language_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let this = cx.weak_entity();
        let muted = colors.muted_foreground;
        let foreground = colors.foreground;
        let (icon, tint) = code_language_icon(language);
        let icon_color = tint(&colors);
        Popover::new(("code-language", id))
            .side(Side::Bottom)
            .align(Align::Start)
            .modal(false)
            .w_56()
            .p_1()
            .gap_1()
            .initial_focus(PopoverFocus::Handle(search_focus))
            .open(open)
            .on_open_change(
                cx.listener(move |this, change: &PopoverChange, window, cx| {
                    this.open_language_picker(change.open.then_some(id), window, cx)
                }),
            )
            .trigger(move |open| {
                div()
                    .id(("code-language-trigger", id))
                    .flex()
                    .items_center()
                    .gap_1()
                    .h_6()
                    .px_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if open { foreground } else { muted })
                    .hover(move |style| style.text_color(foreground))
                    .child(
                        svg()
                            .path(crate::assets::file_icon(icon))
                            .size_3p5()
                            .flex_none()
                            .text_color(icon_color),
                    )
                    .child(div().max_w_40().truncate().child(label))
                    .child(Icon::new(crate::assets::IconName::ChevronDown).size_3())
            })
            .content(move |_, _, cx| {
                let colors = cx.hoshi().clone();
                let rows: Vec<AnyElement> = options
                    .into_iter()
                    .map(|(language, label)| {
                        let this = this.clone();
                        let selected = language == current;
                        let (icon, tint) = code_language_icon(language);
                        div()
                            .id(SharedString::from(format!("code-language-{language}")))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .text_sm()
                            .text_color(colors.popover_foreground)
                            .when(selected, |row| row.font_weight(FontWeight::MEDIUM))
                            .hover(|style| {
                                style.bg(colors.accent).text_color(colors.accent_foreground)
                            })
                            .child(
                                svg()
                                    .path(crate::assets::file_icon(icon))
                                    .size_3p5()
                                    .flex_none()
                                    .text_color(tint(&colors)),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .when(selected, |row| {
                                row.child(
                                    Icon::new(crate::assets::IconName::Check)
                                        .size_3p5()
                                        .flex_none(),
                                )
                            })
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.set_language(id, language.to_owned(), window, cx)
                                })
                                .ok();
                            })
                            .into_any_element()
                    })
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .pb_1()
                            .border_b_1()
                            .border_color(colors.border)
                            .child(
                                Icon::new(crate::assets::IconName::Search)
                                    .size_3p5()
                                    .flex_none()
                                    .text_color(colors.muted_foreground),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .child(text_input(&search).appearance(false)),
                            ),
                    )
                    .child(if rows.is_empty() {
                        div()
                            .px_2()
                            .py_1p5()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(none)
                            .into_any_element()
                    } else {
                        div()
                            .id(("code-language-rows", id))
                            .max_h_64()
                            .overflow_y_scroll()
                            .children(rows)
                            .into_any_element()
                    })
            })
            .into_any_element()
    }
}

impl RichEditor {
    fn paste_clipboard(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(text) = item.text().filter(|text| !text.is_empty()) else {
            return false;
        };
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if !normalized.contains('\n') {
            return false;
        }
        if let Some(selection) = self.selection.clone() {
            let (start, end) = selection.ordered();
            let last = self.blocks.len() - 1;
            let s = start.block.min(last);
            let e = end.block.min(last);
            let before = self.begin_doc_edit(Some(&selection), cx);
            if !selection.whole_document && self.blocks[s].input.is_code() {
                self.delete_selection_recorded(false, window, cx);
                let input = self.active_block().clone();
                let existing = input.value(cx).to_string();
                let range = input.selected_range(cx);
                let s_off = clamp_char_boundary(&existing, range.start);
                let e_off = clamp_char_boundary(&existing, range.end).max(s_off);
                let joined = format!("{}{normalized}{}", &existing[..s_off], &existing[e_off..]);
                let caret = s_off + normalized.len();
                input.set_text(&joined, Vec::new(), caret, window, cx);
                self.record_doc_undo(before, cx);
                self.changed(window, cx);
                return true;
            }
            if !self.blocks[s].kind.has_text() && !self.blocks[e].kind.has_text() {
                self.selection = None;
                let parsed = parse_pasted_markdown(&normalized);
                if parsed.is_empty() {
                    return false;
                }
                let last_kind = parsed.last().map(|b| b.kind.clone());
                let last_len = parsed.last().map(|b| b.text.len()).unwrap_or(0);
                let count = parsed.len();
                let new_blocks: Vec<Block> = parsed
                    .into_iter()
                    .map(|item| {
                        let block = self.new_block(item.kind, window, cx);
                        if !item.text.is_empty() {
                            let len = item.text.len();
                            block
                                .input
                                .set_text(&item.text, Vec::new(), len, window, cx);
                        }
                        block
                    })
                    .collect();
                self.blocks.splice(s..=e, new_blocks);
                let last_index = s + count - 1;
                if last_kind == Some(BlockKind::Rule) {
                    if last_index + 1 >= self.blocks.len()
                        || !self.blocks[last_index + 1].kind.has_text()
                    {
                        let next = self.new_block(BlockKind::Paragraph, window, cx);
                        self.blocks.insert(last_index + 1, next);
                    }
                    self.focus_block(last_index + 1, Caret::Start, window, cx);
                } else {
                    self.focus_block(last_index, Caret::At(last_len), window, cx);
                }
                self.record_doc_undo(before, cx);
                self.changed(window, cx);
                return true;
            }
            self.delete_selection_recorded(false, window, cx);
            self.paste_markdown_recorded(&normalized, Some(before), window, cx);
            return true;
        }
        if self.active_block().is_code() {
            return false;
        }
        self.paste_markdown_recorded(&normalized, None, window, cx);
        true
    }

    fn paste_markdown_recorded(
        &mut self,
        markdown: &str,
        before: Option<DocUndoBefore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut parsed = parse_pasted_markdown(markdown);
        if parsed.is_empty() {
            return;
        }
        let before = before.unwrap_or_else(|| self.begin_doc_edit(None, cx));
        let index = self.active.min(self.blocks.len() - 1);
        let input = self.blocks[index].input.clone();
        let text = input.value(cx).to_string();
        let range = input.selected_range(cx);
        let s_off = clamp_char_boundary(&text, range.start);
        let e_off = clamp_char_boundary(&text, range.end).max(s_off);
        let head = text[..s_off].to_owned();
        let tail = text[e_off..].to_owned();
        let head_tokens = Self::tokens_in(&input, 0..s_off, 0, cx);
        let tail_tokens = Self::tokens_in(&input, e_off..text.len(), -(e_off as isize), cx);

        if parsed.len() == 1 {
            let only = parsed.remove(0);
            if head.is_empty() && tail.is_empty() {
                let len = only.text.len();
                let is_rule = only.kind == BlockKind::Rule;
                let block = self.new_block(only.kind, window, cx);
                if !only.text.is_empty() {
                    block
                        .input
                        .set_text(&only.text, Vec::new(), len, window, cx);
                }
                self.blocks[index] = block;
                if is_rule {
                    if index + 1 >= self.blocks.len() || !self.blocks[index + 1].kind.has_text() {
                        let next = self.new_block(BlockKind::Paragraph, window, cx);
                        self.blocks.insert(index + 1, next);
                    }
                    self.focus_block(index + 1, Caret::Start, window, cx);
                } else {
                    self.focus_block(index, Caret::At(len), window, cx);
                }
            } else if only.kind == BlockKind::Paragraph {
                let mut tokens = head_tokens;
                let caret = head.len() + only.text.len();
                tokens.extend(
                    tail_tokens
                        .into_iter()
                        .map(|(r, token)| ((r.start + caret)..(r.end + caret), token)),
                );
                let joined = format!("{head}{}{tail}", only.text);
                input.set_text(&joined, tokens, caret, window, cx);
                self.focus_block(index, Caret::At(caret), window, cx);
            } else {
                let len = only.text.len();
                let is_rule = only.kind == BlockKind::Rule;
                let only_block = self.new_block(only.kind, window, cx);
                if !only.text.is_empty() {
                    only_block
                        .input
                        .set_text(&only.text, Vec::new(), len, window, cx);
                }
                let block_at = if head.is_empty() {
                    self.blocks[index] = only_block;
                    index
                } else {
                    input.set_text(&head, head_tokens, head.len(), window, cx);
                    self.blocks.insert(index + 1, only_block);
                    index + 1
                };
                if !tail.is_empty() {
                    let after = self.new_block(BlockKind::Paragraph, window, cx);
                    after.input.set_text(&tail, tail_tokens, 0, window, cx);
                    self.blocks.insert(block_at + 1, after);
                    self.focus_block(block_at + 1, Caret::Start, window, cx);
                } else if is_rule {
                    if block_at + 1 >= self.blocks.len()
                        || !self.blocks[block_at + 1].kind.has_text()
                    {
                        let next = self.new_block(BlockKind::Paragraph, window, cx);
                        self.blocks.insert(block_at + 1, next);
                    }
                    self.focus_block(block_at + 1, Caret::Start, window, cx);
                } else {
                    self.focus_block(block_at, Caret::At(len), window, cx);
                }
            }
            self.record_doc_undo(before, cx);
            self.changed(window, cx);
            return;
        }

        let first = parsed.remove(0);
        let last = parsed.pop().expect("parsed has at least two blocks");
        let mut insert_at = index + 1;

        if head.is_empty() {
            if first.kind == self.blocks[index].kind {
                input.set_text(&first.text, Vec::new(), first.text.len(), window, cx);
            } else {
                let block = self.new_block(first.kind, window, cx);
                if !first.text.is_empty() {
                    block
                        .input
                        .set_text(&first.text, Vec::new(), first.text.len(), window, cx);
                }
                self.blocks[index] = block;
            }
        } else if first.kind == BlockKind::Paragraph {
            let joined = format!("{head}{}", first.text);
            let caret = joined.len();
            input.set_text(&joined, head_tokens, caret, window, cx);
        } else {
            input.set_text(&head, head_tokens, head.len(), window, cx);
            let block = self.new_block(first.kind, window, cx);
            if !first.text.is_empty() {
                block
                    .input
                    .set_text(&first.text, Vec::new(), first.text.len(), window, cx);
            }
            self.blocks.insert(insert_at, block);
            insert_at += 1;
        }

        for item in parsed {
            let block = self.new_block(item.kind, window, cx);
            if !item.text.is_empty() {
                block.input.set_text(&item.text, Vec::new(), 0, window, cx);
            }
            self.blocks.insert(insert_at, block);
            insert_at += 1;
        }

        let last_len = last.text.len();
        if tail.is_empty() {
            let is_rule = last.kind == BlockKind::Rule;
            let block = self.new_block(last.kind, window, cx);
            if !last.text.is_empty() {
                block
                    .input
                    .set_text(&last.text, Vec::new(), last_len, window, cx);
            }
            self.blocks.insert(insert_at, block);
            if is_rule {
                if insert_at + 1 >= self.blocks.len() || !self.blocks[insert_at + 1].kind.has_text()
                {
                    let next = self.new_block(BlockKind::Paragraph, window, cx);
                    self.blocks.insert(insert_at + 1, next);
                }
                self.focus_block(insert_at + 1, Caret::Start, window, cx);
            } else {
                self.focus_block(insert_at, Caret::At(last_len), window, cx);
            }
        } else if !matches!(last.kind, BlockKind::Code(_) | BlockKind::Rule) {
            let shifted: Vec<_> = tail_tokens
                .into_iter()
                .map(|(r, token)| ((r.start + last_len)..(r.end + last_len), token))
                .collect();
            let block = self.new_block(last.kind, window, cx);
            let joined = format!("{}{tail}", last.text);
            block.input.set_text(&joined, shifted, last_len, window, cx);
            self.blocks.insert(insert_at, block);
            self.focus_block(insert_at, Caret::At(last_len), window, cx);
        } else {
            let block = self.new_block(last.kind, window, cx);
            if !last.text.is_empty() {
                block
                    .input
                    .set_text(&last.text, Vec::new(), last_len, window, cx);
            }
            self.blocks.insert(insert_at, block);
            let after = self.new_block(BlockKind::Paragraph, window, cx);
            after.input.set_text(&tail, tail_tokens, 0, window, cx);
            self.blocks.insert(insert_at + 1, after);
            self.focus_block(insert_at + 1, Caret::Start, window, cx);
        }

        self.record_doc_undo(before, cx);
        self.changed(window, cx);
    }

    fn render_text(
        &self,
        state: &Entity<TextareaState>,
        kind: &BlockKind,
        own_font: Option<&(SharedString, Pixels)>,
        cx: &Context<Self>,
    ) -> Textarea {
        let mut textarea = text_area(state)
            .appearance(false)
            .xsmall()
            .ml(px(-4.))
            .mr(px(-4.))
            .map(|this| block_text_size(this, kind, own_font));
        let render = self.token_renderer.clone();
        textarea = textarea.token(move |context, window, cx| {
            if let Some(mark) = mark_of(context.token()) {
                return render_mark(mark, context.token().label().clone(), cx);
            }
            match &render {
                Some(render) => render(context, window, cx),
                None => div()
                    .child(context.token().label().clone())
                    .into_any_element(),
            }
        });
        let paste = self.paste_handler.clone();
        let this = cx.weak_entity();
        textarea = textarea.on_paste(move |item, window, cx| {
            if paste
                .as_ref()
                .is_some_and(|handler| handler(item, window, cx))
            {
                return true;
            }
            this.update(cx, |editor, cx| editor.paste_clipboard(item, window, cx))
                .unwrap_or(false)
        });
        if let Some(click) = self.token_click.clone() {
            textarea = textarea.on_token_click(move |event, window, cx| {
                if !is_mark_token(event.token()) {
                    click(event.token(), window, cx)
                }
            });
        }
        textarea
    }
}

#[derive(Clone, Copy)]
enum Caret {
    Start,
    End,
    At(usize),
}

/// The text size of a block of `kind`: the prompt's own size scaled to it, or the interface's.
fn block_text_size<E: Styled>(
    element: E,
    kind: &BlockKind,
    own_font: Option<&(SharedString, Pixels)>,
) -> E {
    match (own_font, kind) {
        (Some((_, size)), kind) => element.text_size(*size * prompt_scale(kind)),
        (None, BlockKind::Heading(1)) => element.text_xl(),
        (None, BlockKind::Heading(2)) => element.text_lg(),
        (None, BlockKind::Heading(_)) => element.text_base(),
        (None, BlockKind::Code(_)) => element.text_xs(),
        (None, _) => element.text_sm(),
    }
}

/// Height of a code block rounded up to a whole physical pixel, so fractional display
/// scaling never leaves the laid-out frame shorter than its lines.
fn code_block_height(rows: usize, line_height: Pixels, scale: f32) -> Pixels {
    let content = line_height * rows as f32;
    if scale > 0. {
        ((content * scale).ceil() / scale).max(content)
    } else {
        content
    }
}

/// A block's text size against the prompt's own size, as the interface's sizes stand against
/// `text-sm`.
fn prompt_scale(kind: &BlockKind) -> f32 {
    match kind {
        BlockKind::Heading(1) => 1.25 / 0.875,
        BlockKind::Heading(2) => 1.125 / 0.875,
        BlockKind::Heading(_) => 1. / 0.875,
        BlockKind::Code(_) => 0.75 / 0.875,
        _ => 1.,
    }
}

const MARK_TOKEN: &str = "mark:";

pub(super) fn is_mark_token(token: &InlineToken) -> bool {
    token.id().starts_with(MARK_TOKEN)
}

fn mark_of(token: &InlineToken) -> Option<Mark> {
    match token.id().strip_prefix(MARK_TOKEN)?.split(':').next()? {
        "bold" => Some(Mark::Bold),
        "italic" => Some(Mark::Italic),
        "code" => Some(Mark::Code),
        "strike" => Some(Mark::Strike),
        _ => None,
    }
}

fn mark_name(mark: Mark) -> &'static str {
    match mark {
        Mark::Bold => "bold",
        Mark::Italic => "italic",
        Mark::Code => "code",
        Mark::Strike => "strike",
    }
}

/// A mark folded away from the caret: its text styled, without its markers.
fn render_mark(mark: Mark, text: SharedString, cx: &App) -> AnyElement {
    let colors = cx.hoshi();
    div()
        .flex_none()
        .whitespace_nowrap()
        .map(|this| match mark {
            Mark::Bold => this.font_weight(FontWeight::BOLD),
            Mark::Italic => this.italic(),
            Mark::Code => this.px_0p5().rounded_sm().bg(colors.muted),
            Mark::Strike => this.line_through(),
        })
        .child(text)
        .into_any_element()
}

/// Splits a block's marks: those the caret is away from fold into tokens that show their text
/// styled, those it touches stay text with their markers faint, as the web composer does. Chips
/// keep their places; a mark that would cut through one stays text.
fn fold_marks(
    state: &TextareaState,
    focused: bool,
    colors: &crate::theme::Colors,
) -> (Vec<TextDecoration>, InputContent) {
    let text = state.value();
    let selection = state.selected_range();
    let chips: Vec<InlineTokenSpan> = state
        .tokens()
        .iter()
        .filter(|span| !is_mark_token(span.token()))
        .cloned()
        .collect();
    let mut decorations = Vec::new();
    let mut folded: Vec<(Range<usize>, InlineToken)> = Vec::new();
    for span in marks::spans(&text) {
        let whole = span.open.start..span.close.end;
        let near = focused && selection.start <= whole.end && whole.start <= selection.end;
        let crosses_chip = chips
            .iter()
            .any(|chip| chip.range().start < whole.end && whole.start < chip.range().end);
        if !near && !crosses_chip {
            let (words, gaps) = marks::fold_pieces(&text, &span);
            for word in words {
                let label = word.start.max(span.content.start)..word.end.min(span.content.end);
                let token = InlineToken::new(
                    format!("{MARK_TOKEN}{}:{}", mark_name(span.mark), word.start),
                    text[word.clone()].to_owned(),
                )
                .with_label(text[label].to_owned());
                folded.push((word, token));
            }
            let style = mark_style(span.mark, colors);
            decorations.extend(gaps.into_iter().map(|gap| TextDecoration::new(gap, style)));
            continue;
        }
        decorations.extend(mark_decorations(&span, colors));
    }
    let mut tokens: Vec<(Range<usize>, InlineToken)> = chips
        .into_iter()
        .map(|span| (span.range(), span.token().clone()))
        .chain(folded)
        .collect();
    tokens.sort_by_key(|(range, _)| range.start);
    let mut content = InputContent::new(text.clone());
    for (range, token) in tokens {
        let next = if is_mark_token(&token) {
            content.clone().with_token(range, token)
        } else {
            content.clone().with_atomic_token(range, token)
        };
        if let Ok(next) = next {
            content = next;
        }
    }
    (decorations, content)
}

/// How a mark the caret touches shows: its text styled, its markers faint.
fn mark_decorations(span: &marks::MarkSpan, colors: &crate::theme::Colors) -> Vec<TextDecoration> {
    let faint = HighlightStyle {
        color: Some(colors.muted_foreground.opacity(0.6)),
        ..HighlightStyle::default()
    };
    let style = mark_style(span.mark, colors);
    vec![
        TextDecoration::new(span.open.clone(), faint),
        TextDecoration::new(span.content.clone(), style),
        TextDecoration::new(span.close.clone(), faint),
    ]
}

fn mark_style(mark: Mark, colors: &crate::theme::Colors) -> HighlightStyle {
    match mark {
        Mark::Bold => HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..HighlightStyle::default()
        },
        Mark::Italic => HighlightStyle {
            font_style: Some(FontStyle::Italic),
            ..HighlightStyle::default()
        },
        Mark::Code => HighlightStyle {
            background_color: Some(colors.muted),
            ..HighlightStyle::default()
        },
        Mark::Strike => HighlightStyle {
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.),
                color: None,
            }),
            ..HighlightStyle::default()
        },
    }
}

impl Render for RichEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.flush_pending_relabels(cx);
        let colors = cx.hoshi().clone();
        let mono = cx.theme().mono_font_family.clone();
        let own_font = crate::theme::fonts(cx).composer;
        let layouts = Rc::new(RefCell::new(vec![None; self.blocks.len()]));
        self.block_layouts = layouts.clone();
        let selection_span = self.selection.as_ref().map(DocSelection::ordered);
        let mut number = 0;
        let mut children: Vec<AnyElement> = Vec::with_capacity(self.blocks.len());
        for index in 0..self.blocks.len() {
            let block = &self.blocks[index];
            let block_id = block.id;
            let previous = index.checked_sub(1).map(|at| &self.blocks[at].kind);
            if previous != Some(&BlockKind::Ordered) {
                number = 0;
            }
            let textarea = match &block.input {
                BlockInput::Text(state) => {
                    let focused = state.read(cx).focus_handle(cx).is_focused(window);
                    let partial_selection = self.selection.is_some() && {
                        let input = state.read(cx);
                        let range = input.selected_range();
                        !range.is_empty() && range != (0..input.text().len())
                    };
                    let (decorations, content) =
                        fold_marks(state.read(cx), focused || partial_selection, &colors);
                    state.update(cx, |state, cx| {
                        state.set_decorations(decorations, cx);
                        state.set_tokens(content, cx).ok();
                    });
                    self.render_text(state, &block.kind, own_font.as_ref(), cx)
                        .into_any_element()
                }
                BlockInput::Code(state) => {
                    let size = match &own_font {
                        Some((_, size)) => *size * prompt_scale(&block.kind),
                        None => window.rem_size() * 0.75,
                    };
                    let line_height = (size * (1.25 / 0.75)).ceil();
                    let height =
                        code_block_height(block.input.rows(cx), line_height, window.scale_factor());
                    let mut editor = code_editor(state)
                        .appearance(false)
                        .xsmall()
                        .py_0()
                        .ml(px(-4.))
                        .mr(px(-4.))
                        .text_size(size)
                        .line_height(line_height)
                        .h(height);
                    let paste = self.paste_handler.clone();
                    let this = cx.weak_entity();
                    editor = editor.on_paste(move |item, window, cx| {
                        if paste
                            .as_ref()
                            .is_some_and(|handler| handler(item, window, cx))
                        {
                            return true;
                        }
                        this.update(cx, |editor, cx| editor.paste_clipboard(item, window, cx))
                            .unwrap_or(false)
                    });
                    div()
                        .h(height)
                        .overflow_hidden()
                        .child(editor)
                        .into_any_element()
                }
            };
            let first_of_run = previous != Some(&block.kind);
            let last_of_run =
                self.blocks.get(index + 1).map(|next| &next.kind) != Some(&block.kind);
            let element = match &block.kind {
                BlockKind::Paragraph => div().child(textarea).into_any_element(),
                BlockKind::Heading(_) => div()
                    .my_0p5()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(textarea)
                    .into_any_element(),
                BlockKind::Quote => div()
                    .when(first_of_run, |this| this.mt_1())
                    .when(last_of_run, |this| this.mb_1())
                    .border_l_2()
                    .border_color(colors.foreground.opacity(0.25))
                    .pl_3()
                    .text_color(colors.muted_foreground)
                    .child(textarea)
                    .into_any_element(),
                BlockKind::Bullet | BlockKind::Ordered => {
                    let marker = if block.kind == BlockKind::Bullet {
                        "•".to_owned()
                    } else {
                        number += 1;
                        format!("{number}.")
                    };
                    div()
                        .when(first_of_run, |this| this.mt_1())
                        .when(last_of_run, |this| this.mb_1())
                        .flex()
                        .items_start()
                        .child(
                            div()
                                .flex_none()
                                .w_6()
                                .pl_1()
                                .map(|this| block_text_size(this, &block.kind, own_font.as_ref()))
                                .text_color(colors.muted_foreground)
                                .child(marker),
                        )
                        .child(div().flex_1().min_w_0().child(textarea))
                        .into_any_element()
                }
                BlockKind::Code(language) => div()
                    .my_1()
                    .overflow_hidden()
                    .rounded_lg()
                    .border_1()
                    .border_color(colors.border.opacity(0.7))
                    .bg(colors.secondary.opacity(0.6))
                    .child(
                        div()
                            .h_7()
                            .flex()
                            .items_center()
                            .px_1()
                            .child(self.render_language_picker(block.id, language, cx)),
                    )
                    .child(
                        div()
                            .px_3()
                            .pb_2()
                            .font_family(mono.clone())
                            .text_xs()
                            .child(textarea),
                    )
                    .into_any_element(),
                BlockKind::Rule => div().my_2().h_px().bg(colors.border).into_any_element(),
            };
            let highlight_empty = selection_span.is_some_and(|(start, end)| {
                index >= start.block
                    && index <= end.block
                    && (!block.kind.has_text() || (block.input.is_empty(cx) && index < end.block))
            });
            let element = if highlight_empty {
                div()
                    .rounded_sm()
                    .bg(cx.theme().selection)
                    .child(element)
                    .into_any_element()
            } else {
                element
            };
            let recorded = layouts.clone();
            let measured = div()
                .relative()
                .child(element)
                .child(
                    canvas(
                        move |bounds, _, _| {
                            if let Some(slot) = recorded.borrow_mut().get_mut(index) {
                                *slot = Some(BlockLayout {
                                    id: block_id,
                                    bounds,
                                });
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
                .into_any_element();
            children.push(measured);
        }
        let drag_entity = cx.weak_entity();
        let drag_area = canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                let pressed = drag_entity.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase.capture()
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered_at(event.position, window)
                    {
                        pressed
                            .update(cx, |this, cx| {
                                this.on_capture_mouse_down(event, window, cx);
                            })
                            .ok();
                    }
                });
                let moved = drag_entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if !phase.bubble() {
                        return;
                    }
                    if event.pressed_button == Some(MouseButton::Left) {
                        moved
                            .update(cx, |this, cx| {
                                if this.drag.is_some() {
                                    this.on_drag_move(event.position, false, window, cx);
                                }
                            })
                            .ok();
                    } else {
                        moved.update(cx, |this, _| this.on_mouse_up()).ok();
                    }
                });
                let released = drag_entity.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase.bubble() && event.button == MouseButton::Left {
                        released.update(cx, |this, _| this.on_mouse_up()).ok();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .relative()
            .w_full()
            .min_h(self.min_height)
            .flex()
            .flex_col()
            .px(self.inset.0)
            .py(self.inset.1)
            .track_focus(&self.focus_handle)
            .when_some(own_font, |this, (family, _)| this.font_family(family))
            .child(drag_area)
            .children(children)
    }
}

#[cfg(test)]
mod tests;
