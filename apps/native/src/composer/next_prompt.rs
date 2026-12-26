//! What the user may well write next, offered in the empty composer: Tab, → or a click on the
//! key writes it, Escape drops it.

use super::Composer;
use gpui_kit::*;
use hoshi_ui::prelude::*;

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
        let mut words = text.split_whitespace().peekable();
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
        while let Some(word) = words.next() {
            let word = match words.peek() {
                Some(_) => format!("{word} "),
                None => word.to_owned(),
            };
            line = line.child(div().max_w_full().child(word));
        }
        line.child(
            div()
                .id("offered-prompt-accept")
                .debug_selector(|| "offered-prompt-accept".into())
                .ml_1p5()
                .occlude()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.accept_offered_prompt(window, cx);
                    cx.stop_propagation();
                }))
                .child(Kbd::new("Tab")),
        )
        .into_any_element()
    }
}
