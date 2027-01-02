//! What the user may well write next, offered in the empty composer: Tab, → or a click on the
//! key writes it, Escape drops it.

use super::Composer;
use super::chips::offered_model_chip;
use super::model_mentions::{WrittenModel, model_label, written_models};
use gpui_kit::*;
use hoshi_core::ProviderModels;
use hoshi_ui::prelude::*;
use std::ops::Range;

/// The editor's line, as its text area draws it whatever the composer's own font.
const LINE: Rems = Rems(1.25);

impl Composer {
    /// The message offered now: only where the usual placeholder would show.
    pub(super) fn offered_prompt(&self, cx: &App) -> Option<SharedString> {
        let workspace = self.workspace.read(cx);
        let thread_id = workspace.open_thread_id(cx)?;
        let offered = workspace.prompt_suggestions.get(&thread_id)?.clone();
        let free = workspace.settings.general.suggest_next_prompt
            && self.trigger.is_none()
            && self.editor.read(cx).is_empty(cx)
            && self.attached(cx).is_empty()
            && !self.working(cx)
            && self.pending_request(cx).is_none()
            && self.delegated_request(cx).is_none();
        free.then_some(offered)
    }

    pub(super) fn offered_prompt_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let accepts = match keystroke.key.as_str() {
            "tab" | "right" => true,
            "escape" => false,
            _ => return false,
        };
        if keystroke.modifiers.shift || self.offered_prompt(cx).is_none() {
            return false;
        }
        if accepts {
            self.accept_offered_prompt(window, cx);
        } else {
            self.workspace
                .update(cx, |workspace, cx| workspace.dismiss_prompt_suggestion(cx));
        }
        true
    }

    fn accept_offered_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.offered_prompt(cx) {
            self.set_text(&text, window, cx);
            self.focus(window, cx);
        }
    }

    /// The offered message drawn over the empty editor, whose own placeholder doesn't wrap.
    pub(super) fn render_offered_prompt(
        &self,
        text: &str,
        inset_y: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi();
        let (family, size) = hoshi_ui::theme::fonts(cx).composer.unzip();
        let models = &self.workspace.read(cx).models;
        let written = written_models(text);
        let mut words = word_ranges(text).into_iter().peekable();
        let mut line = div()
            .debug_selector(|| "offered-prompt".into())
            .flex()
            .flex_wrap()
            .items_center()
            .px(px(10.))
            .py(inset_y)
            .text_sm()
            .line_height(LINE)
            .text_color(colors.muted_foreground)
            .when_some(family, |this, family| this.font_family(family))
            .when_some(size, |this, size| this.text_size(size));
        let accept = div()
            .id("offered-prompt-accept")
            .debug_selector(|| "offered-prompt-accept".into())
            .flex_none()
            .ml_1p5()
            .occlude()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                this.accept_offered_prompt(window, cx);
                cx.stop_propagation();
            }))
            .child(Kbd::new("Tab"));
        while let Some(word) = words.next() {
            if words.peek().is_some() {
                line = line.child(
                    offered_word(text, word, &written, models, colors)
                        .max_w_full()
                        .child(" "),
                );
            } else {
                // The key wraps along with the last word, never alone.
                return line
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .max_w_full()
                            .child(offered_word(text, word, &written, models, colors))
                            .child(accept),
                    )
                    .into_any_element();
            }
        }
        line.child(accept).into_any_element()
    }
}

fn word_ranges(text: &str) -> Vec<Range<usize>> {
    let mut at = 0;
    text.split_whitespace()
        .map(|word| {
            let rest = &text[at..];
            let start = at + rest.len() - rest.trim_start().len();
            at = start + word.len();
            start..at
        })
        .collect()
}

/// A word of the offered message, the models it names drawn as their chips.
fn offered_word(
    text: &str,
    word: Range<usize>,
    written: &[WrittenModel],
    models: &[ProviderModels],
    colors: &Colors,
) -> Div {
    let plain = |range: Range<usize>| {
        (!range.is_empty()).then(|| div().min_w_0().child(text[range].to_owned()))
    };
    let mut drawn = div().flex().items_center().min_w_0();
    let mut from = word.start;
    for model in written
        .iter()
        .filter(|model| word.contains(&model.range.start))
    {
        let selector = format!("offered-{}", &text[model.range.clone()]);
        let label = model_label(models, &model.provider, &model.model);
        drawn = drawn.children(plain(from..model.range.start)).child(
            offered_model_chip(&model.provider, label, colors).debug_selector(move || selector),
        );
        from = model.range.end;
    }
    drawn.children(plain(from..word.end))
}
