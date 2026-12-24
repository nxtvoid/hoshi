//! A markdown file shown in the side panel as the document it is, with its source a click
//! away.

use super::file_surface::path_bar;
use super::{panel_message, separators};
use crate::m;
use crate::markdown::{Document, document_markdown};
use gpui_kit::component::input::EditorState;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextViewState;
use gpui_kit::*;
use hoshi_engine::markdown_file::{self, MAX_BYTES};
use hoshi_ui::prelude::*;
use std::path::Path;
use std::time::SystemTime;

/// The largest text drawn as a document; a larger one shows as source alone. Parsing takes over
/// a minute at 1 MB, as its cost grows faster than the text.
const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Document,
    Source,
}

/// When a file was last changed and its size then, which tells two changes in one tick apart.
type Stamp = Option<(SystemTime, u64)>;

enum Body {
    Loading,
    Failed,
    Ready {
        text: SharedString,
        /// `None` when there is nothing to draw, or too much: past [`MAX_DOCUMENT_BYTES`] or cut
        /// short.
        document: Option<Document>,
        truncated: bool,
    },
}

pub struct MarkdownSurface {
    path: String,
    body: Body,
    view: View,
    scroll: ScrollHandle,
    /// The document's parsed text, kept while the source or another tab shows.
    drawn: Option<Entity<TextViewState>>,
    /// Made the first time the source shows.
    source: Option<Entity<EditorState>>,
    /// The source editor holds an older text than `body`.
    source_stale: bool,
    stamp: Stamp,
    reading: Option<Task<()>>,
}

fn stamp(path: &str) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn load(path: &str) -> Result<Body, String> {
    let file = markdown_file::read(Path::new(path))?;
    let folder = path
        .rfind(separators(path))
        .map_or("", |slash| &path[..=slash]);
    let drawn =
        !file.truncated && file.text.len() <= MAX_DOCUMENT_BYTES && !file.text.trim().is_empty();
    Ok(Body::Ready {
        document: drawn.then(|| Document::new(&file.text, folder)),
        text: file.text.into(),
        truncated: file.truncated,
    })
}

impl MarkdownSurface {
    pub fn new(path: String, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            path,
            body: Body::Loading,
            view: View::Document,
            scroll: ScrollHandle::new(),
            drawn: None,
            source: None,
            source_stale: true,
            stamp: None,
            reading: None,
        };
        this.read(false, cx);
        this
    }

    /// Reads the file again when it changed since it was read, or couldn't be.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read(false, cx);
    }

    /// Reads the file again when it changed. One that is gone or locked keeps what it showed: an
    /// editor may be about to put the new version in its place.
    pub fn follow(&mut self, cx: &mut Context<Self>) {
        self.read(true, cx);
    }

    fn read(&mut self, following: bool, cx: &mut Context<Self>) {
        if self.reading.is_some() {
            return;
        }
        let path = self.path.clone();
        let before = self.stamp;
        let again = !following && !matches!(self.body, Body::Ready { .. });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    let now = stamp(&path);
                    let changed = now != before && !(following && now.is_none());
                    (changed || again).then(|| (load(&path), now))
                })
                .await;
            this.update(cx, |this, cx| {
                this.reading = None;
                match read {
                    Some((Ok(body), stamp)) => {
                        this.stamp = stamp;
                        this.show(body, cx);
                    }
                    Some((Err(reason), _)) => this.failed(&reason, following, cx),
                    None => {}
                }
            })
            .ok();
        }));
    }

    fn show(&mut self, body: Body, cx: &mut Context<Self>) {
        self.body = body;
        self.source_stale = true;
        self.drawn = match (&self.body, self.drawn.take()) {
            (
                Body::Ready {
                    document: Some(document),
                    ..
                },
                drawn,
            ) => Some(match drawn {
                Some(drawn) => {
                    drawn.update(cx, |drawn, cx| drawn.set_text(document.text(), cx));
                    drawn
                }
                None => cx.new(|cx| TextViewState::markdown(document.text(), cx)),
            }),
            _ => None,
        };
        cx.notify();
    }

    /// The stamp stays behind the file's, so the next look at it tries again.
    fn failed(&mut self, reason: &str, following: bool, cx: &mut Context<Self>) {
        let shown = matches!(self.body, Body::Ready { .. });
        if matches!(self.body, Body::Failed) || (following && shown) {
            return;
        }
        eprintln!("hoshi: could not read {}: {reason}", self.path);
        self.body = Body::Failed;
        self.stamp = None;
        self.drawn = None;
        cx.notify();
    }

    fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }

    /// The editor holding the source, with the text last read and scrolled where it was.
    fn source(
        &mut self,
        text: &SharedString,
        highlighted: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        let language = if highlighted { "markdown" } else { "text" };
        let source = self
            .source
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    EditorState::new(window, cx)
                        .language(language)
                        .indent_guides(false)
                        .folding(false)
                        .soft_wrap(true)
                })
            })
            .clone();
        if std::mem::take(&mut self.source_stale) {
            source.update(cx, |source, cx| {
                if source.language_name() != language {
                    source.set_highlighter(language, cx);
                }
                let scrolled = source.scroll_offset();
                source.set_value(text.clone(), window, cx);
                source.set_scroll_offset(scrolled, cx);
            });
        }
        source
    }

    fn toolbar(&self, colors: &Colors, cx: &mut Context<Self>) -> Div {
        let drawn = matches!(
            &self.body,
            Body::Ready {
                document: Some(_),
                ..
            }
        );
        let button = |view: View, label: String, cx: &mut Context<Self>| {
            let id = match view {
                View::Document => "markdown-view-document",
                View::Source => "markdown-view-source",
            };
            div()
                .debug_selector(move || id.into())
                .child(
                    Button::new(id)
                        .label(label)
                        .size(ButtonSize::Xs)
                        .variant(if self.view == view {
                            ButtonVariant::Outline
                        } else {
                            ButtonVariant::Ghost
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.set_view(view, cx))),
                )
                .into_any_element()
        };
        let views = if drawn {
            vec![
                button(View::Document, m::file_view_document(), cx),
                button(View::Source, m::file_view_source(), cx),
            ]
        } else {
            Vec::new()
        };
        path_bar(&self.path, colors, views)
    }

    fn document(
        &self,
        document: &Document,
        drawn: &Entity<TextViewState>,
        colors: &Colors,
    ) -> AnyElement {
        div()
            .debug_selector(|| "markdown-document".into())
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("markdown-document")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .px_5()
                            .py_4()
                            .text_sm()
                            .text_color(colors.foreground)
                            .child(document_markdown(drawn, document, colors)),
                    ),
            )
            .vertical_scrollbar(&self.scroll)
            .into_any_element()
    }

    #[cfg(test)]
    pub fn text(&self) -> Option<SharedString> {
        match &self.body {
            Body::Ready { text, .. } => Some(text.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn scroll(&self) -> &ScrollHandle {
        &self.scroll
    }

    #[cfg(test)]
    pub fn source_language(&self, cx: &App) -> Option<SharedString> {
        Some(self.source.as_ref()?.read(cx).language_name())
    }

    #[cfg(test)]
    pub fn source_text(&self, cx: &App) -> Option<SharedString> {
        Some(self.source.as_ref()?.read(cx).value())
    }
}

fn footer(text: String, colors: &Colors) -> Div {
    div()
        .flex_none()
        .px_2p5()
        .py_1p5()
        .border_t_1()
        .border_color(colors.border)
        .text_xs()
        .text_color(colors.muted_foreground)
        .child(text)
}

impl Render for MarkdownSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let mut note = None;
        let body = match &self.body {
            Body::Loading => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(spinner(px(14.), colors.muted_foreground))
                .into_any_element(),
            Body::Failed => panel_message(m::file_read_failed(), &colors).into_any_element(),
            Body::Ready {
                text, truncated, ..
            } if text.trim().is_empty() => {
                let message = if *truncated {
                    m::file_too_large()
                } else {
                    m::file_empty()
                };
                panel_message(message, &colors).into_any_element()
            }
            Body::Ready {
                document: Some(document),
                ..
            } if self.view == View::Document
                && let Some(drawn) = &self.drawn =>
            {
                self.document(document, drawn, &colors)
            }
            Body::Ready {
                text,
                document,
                truncated,
            } => {
                if *truncated {
                    note = Some(m::file_truncated(MAX_BYTES / (1024 * 1024)));
                } else if document.is_none() {
                    note = Some(m::file_source_only());
                }
                let (text, highlighted) = (text.clone(), document.is_some());
                let source = self.source(&text, highlighted, window, cx);
                div()
                    .debug_selector(|| "markdown-source".into())
                    .flex_1()
                    .min_h_0()
                    .child(
                        code_editor(&source)
                            .readonly(true)
                            .appearance(false)
                            .bordered(false)
                            .h(relative(1.)),
                    )
                    .into_any_element()
            }
        };
        div()
            .debug_selector(|| "markdown-surface".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.toolbar(&colors, cx))
            .child(body)
            .children(note.map(|note| footer(note, &colors)))
    }
}
