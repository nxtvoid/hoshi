use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use super::diff_syntax::{CodePart, highlight_code};
use crate::theme::ActiveTheme;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Text in the mono font that wraps and scrolls past `max_height`, with an optional muted
/// line under it, such as how much was left out.
#[derive(IntoElement)]
pub struct CodeBlock {
    id: ElementId,
    text: SharedString,
    footer: Option<SharedString>,
    max_height: Pixels,
    muted: bool,
    divided: bool,
    syntax: Vec<CodePart>,
}

impl CodeBlock {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            footer: None,
            max_height: px(320.),
            muted: false,
            divided: false,
            syntax: Vec::new(),
        }
    }

    /// Colors the text by the language of each part, as [`highlight_code`] reads them: plain
    /// at first, then colored once read in the background.
    pub fn syntax(mut self, parts: Vec<CodePart>) -> Self {
        self.syntax = parts;
        self
    }

    pub fn footer(mut self, footer: Option<SharedString>) -> Self {
        self.footer = footer;
        self
    }

    pub fn max_height(mut self, max_height: Pixels) -> Self {
        self.max_height = max_height;
        self
    }

    pub fn muted(mut self, muted: bool) -> Self {
        self.muted = muted;
        self
    }

    /// A rule above it, for a block that follows another.
    pub fn divided(mut self, divided: bool) -> Self {
        self.divided = divided;
        self
    }
}

type Names = Rc<Vec<(Range<usize>, &'static str)>>;
type Styles = Rc<Vec<(Range<usize>, HighlightStyle)>>;

/// A block's highlights: none at first, then what [`highlight_code`] read, with their styles in
/// the theme they were last drawn in.
struct HighlightedCode {
    text: SharedString,
    parts: Vec<CodePart>,
    names: Option<Names>,
    styles: Option<(Arc<HighlightTheme>, Styles)>,
}

impl HighlightedCode {
    fn new(text: SharedString, parts: Vec<CodePart>, cx: &mut Context<Self>) -> Self {
        let names = ReadCode::names(&text, &parts, cx.weak_entity(), cx);
        Self {
            text,
            parts,
            names,
            styles: None,
        }
    }

    fn styles(&mut self, theme: &Arc<HighlightTheme>) -> Option<Styles> {
        let names = self.names.as_ref()?;
        if let Some((drawn, styles)) = &self.styles
            && Arc::ptr_eq(drawn, theme)
        {
            return Some(styles.clone());
        }
        let mut styles: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
        for (range, name) in names.iter() {
            let Some(style) = theme.style(name) else {
                continue;
            };
            let blank = |gap: Range<usize>| {
                gap.is_empty()
                    || style.underline.is_none()
                        && style.strikethrough.is_none()
                        && style.background_color.is_none()
                        && self
                            .text
                            .get(gap)
                            .is_some_and(|gap| gap.chars().all(char::is_whitespace))
            };
            match styles.last_mut() {
                Some((last, last_style))
                    if *last_style == style && blank(last.end..range.start) =>
                {
                    last.end = range.end;
                }
                _ => styles.push((range.clone(), style)),
            }
        }
        let styles = Rc::new(styles);
        self.styles = Some((theme.clone(), styles.clone()));
        Some(styles)
    }
}

/// How many texts [`ReadCode`] keeps.
const READ_KEPT: usize = 32;

/// The texts read last, so a block scrolled back into view is colored at once, and those being
/// read, with the blocks that wait for them.
#[derive(Default)]
struct ReadCode {
    read: VecDeque<(u64, SharedString, Vec<CodePart>, Names)>,
    reading: HashMap<u64, Vec<WeakEntity<HighlightedCode>>>,
}

impl Global for ReadCode {}

impl ReadCode {
    /// The names of `text` if it was read lately; else `None`, and `waiter` gets them once read.
    fn names(
        text: &SharedString,
        parts: &[CodePart],
        waiter: WeakEntity<HighlightedCode>,
        cx: &mut App,
    ) -> Option<Names> {
        let mut hasher = DefaultHasher::new();
        (text.as_ref(), parts).hash(&mut hasher);
        let key = hasher.finish();
        let read = cx.default_global::<ReadCode>();
        if let Some(at) = read
            .read
            .iter()
            .position(|(read, read_text, read_parts, _)| {
                *read == key && read_text == text && read_parts == parts
            })
        {
            let entry = read.read.remove(at)?;
            let names = entry.3.clone();
            read.read.push_back(entry);
            return Some(names);
        }
        if let Some(waiters) = read.reading.get_mut(&key) {
            waiters.push(waiter);
            return None;
        }
        read.reading.insert(key, vec![waiter]);
        let (text, parts) = (text.clone(), parts.to_vec());
        cx.spawn(async move |cx| {
            let (read_text, read_parts) = (text.clone(), parts.clone());
            let names = cx
                .background_spawn(async move { highlight_code(&read_text, &read_parts) })
                .await;
            cx.update(|cx| {
                let names = Rc::new(names);
                let read = cx.default_global::<ReadCode>();
                let waiters = read.reading.remove(&key).unwrap_or_default();
                if read.read.len() >= READ_KEPT {
                    read.read.pop_front();
                }
                read.read
                    .push_back((key, text.clone(), parts.clone(), names.clone()));
                for waiter in waiters {
                    waiter
                        .update(cx, |code, cx| {
                            if code.names.is_none() && code.text == text && code.parts == parts {
                                code.names = Some(names.clone());
                                cx.notify();
                            }
                        })
                        .ok();
                }
            });
        })
        .detach();
        None
    }
}

fn highlights(
    id: &ElementId,
    text: &SharedString,
    parts: Vec<CodePart>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Styles> {
    let key = ElementId::from((id.clone(), "syntax"));
    let state = window.use_keyed_state(key, cx, |_, cx| {
        HighlightedCode::new(text.clone(), parts.clone(), cx)
    });
    let theme = cx.theme().highlight_theme.clone();
    let text = text.clone();
    state.update(cx, |state, cx| {
        if state.text != text || state.parts != parts {
            *state = HighlightedCode::new(text, parts, cx);
        }
        state.styles(&theme)
    })
}

impl RenderOnce for CodeBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let styles = if self.syntax.is_empty() {
            None
        } else {
            highlights(&self.id, &self.text, self.syntax, window, cx)
        };
        let text = match styles {
            Some(styles) => StyledText::new(self.text)
                .with_highlights(styles.iter().cloned())
                .into_any_element(),
            None => self.text.into_any_element(),
        };
        let mono = cx.theme().mono_font_family.clone();
        let colors = cx.hoshi();
        let selector = format!("code-block-{}", self.id);
        let color = if self.muted {
            colors.muted_foreground
        } else {
            colors.foreground.opacity(0.85)
        };
        let size = cx.theme().mono_font_size;
        let wrap = crate::theme::fonts(cx).word_wrap;
        div()
            .id(self.id)
            .debug_selector(|| selector)
            .max_h(self.max_height)
            .overflow_y_scroll()
            .when(!wrap, |block| block.overflow_x_scroll().whitespace_nowrap())
            .px_3()
            .py_2()
            .font_family(mono)
            .text_size(size)
            .text_color(color)
            .when(self.divided, |block| {
                block.border_t_1().border_color(colors.border.opacity(0.6))
            })
            .child(text)
            .when_some(self.footer, |block, footer| {
                block.child(
                    div()
                        .pt_1()
                        .text_color(colors.muted_foreground)
                        .italic()
                        .child(footer),
                )
            })
    }
}

/// The first `max_lines` lines of `text`, at most `max_chars` of it, and how many lines were
/// left out.
pub fn head_lines(text: &str, max_lines: usize, max_chars: usize) -> (&str, usize) {
    let mut end = text.len();
    if let Some((index, _)) = text.match_indices('\n').nth(max_lines.saturating_sub(1)) {
        end = index;
    }
    if let Some((index, _)) = text.char_indices().nth(max_chars) {
        end = end.min(index);
    }
    let shown = &text[..end];
    let total = text.trim_end_matches('\n').lines().count();
    let kept = shown.lines().count();
    (shown, total.saturating_sub(kept))
}

#[cfg(test)]
mod tests {
    use super::{HighlightedCode, ReadCode, head_lines};
    use gpui_kit::{AppContext as _, SharedString, TestAppContext};

    #[test]
    fn neighbouring_names_in_one_style_draw_as_one_run() {
        let theme = gpui_kit::component::highlighter::HighlightTheme::default_light();
        let mut code = HighlightedCode {
            text: "pub fn  main".into(),
            parts: Vec::new(),
            names: Some(std::rc::Rc::new(vec![
                (0..3, "keyword"),
                (4..6, "keyword"),
                (8..12, "function"),
            ])),
            styles: None,
        };
        let styles = code.styles(&theme).unwrap();
        let ranges: Vec<_> = styles.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, [0..6, 8..12]);
    }

    #[gpui_kit::test]
    fn a_text_is_read_once_and_colored_at_once_after(cx: &mut TestAppContext) {
        let text = SharedString::from("let a = 1;");
        let parts = vec![(0..1, "rs".to_owned())];
        let block = || {
            let (text, parts) = (text.clone(), parts.clone());
            move |cx: &mut gpui_kit::Context<HighlightedCode>| HighlightedCode::new(text, parts, cx)
        };
        let first = cx.new(block());
        let second = cx.new(block());
        cx.read(|cx| {
            assert!(first.read(cx).names.is_none());
            assert_eq!(cx.global::<ReadCode>().reading.len(), 1);
        });

        cx.run_until_parked();
        cx.read(|cx| {
            for block in [&first, &second] {
                assert!(block.read(cx).names.as_ref().is_some_and(|n| !n.is_empty()));
            }
        });
        let third = cx.new(block());
        cx.read(|cx| {
            assert!(third.read(cx).names.is_some());
            assert!(cx.global::<ReadCode>().reading.is_empty());
        });
    }

    #[test]
    fn keeps_short_text_whole() {
        assert_eq!(head_lines("a\nb\n", 5, 100), ("a\nb\n", 0));
    }

    #[test]
    fn cuts_at_the_line_cap_and_counts_the_rest() {
        assert_eq!(head_lines("1\n2\n3\n4\n5", 2, 100), ("1\n2", 3));
    }

    #[test]
    fn cuts_a_long_line_at_the_char_cap() {
        let (shown, hidden) = head_lines("ééééé\nnext", 10, 3);
        assert_eq!(shown, "ééé");
        assert_eq!(hidden, 1);
    }
}
