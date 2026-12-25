//! The card of an agent that needs to see images of a pull request's comments: a slot for
//! each, filled by pasting or dropping it, in order or in the slot picked.

use super::Composer;
use super::attachments::{Source, is_image, name_of_image, prepare_image};
use super::request_panel::{actions, muted_note, panel_title};
use crate::edit_menu::{EditAction, edit_shortcut};
use crate::m;
use crate::sections::relative_time;
use gpui_kit::component::Icon;
use gpui_kit::*;
use hoshi_core::{ImageComment, ItemContent, ThreadItem};
use hoshi_engine::PastedImage;
use hoshi_ui::prelude::*;
use std::collections::HashMap;

/// The images pasted so far for a request.
#[derive(Default)]
pub(super) struct ImageSlots {
    pasted: HashMap<String, Source>,
    /// The slot the user picked; the first empty one without it.
    picked: Option<String>,
}

impl ImageSlots {
    /// The slot the next image goes to.
    fn next<'a>(&'a self, ids: &[&'a str]) -> Option<&'a str> {
        let empty = |id: &&str| !self.pasted.contains_key(*id);
        self.picked
            .as_deref()
            .filter(empty)
            .or_else(|| ids.iter().copied().find(empty))
    }

    /// Puts `sources` in the slots of `ids` still empty, in order, and returns those left
    /// without one.
    fn fill(&mut self, ids: &[&str], sources: Vec<Source>) -> Vec<Source> {
        let mut left = Vec::new();
        for source in sources {
            let Some(id) = self.next(ids).map(str::to_owned) else {
                left.push(source);
                continue;
            };
            self.pasted.insert(id, source);
            self.picked = None;
        }
        left
    }
}

fn slot_ids(comments: &[ImageComment]) -> Vec<&str> {
    comments
        .iter()
        .flat_map(|comment| &comment.images)
        .map(|image| image.id.as_str())
        .collect()
}

impl Composer {
    /// The image request on screen, of this thread or of a task it delegated.
    pub(super) fn image_request(&self, cx: &App) -> Option<ThreadItem> {
        self.pending_request(cx)
            .or_else(|| self.delegated_request(cx).map(|(request, _)| request))
            .filter(|request| matches!(request.content, ItemContent::ImageRequest { .. }))
    }

    /// Takes the images among `sources` to the slots of the request on screen, if any, and
    /// returns what is for the message: nothing while this thread's own request holds it.
    pub(super) fn fill_image_slots(
        &mut self,
        sources: Vec<Source>,
        cx: &mut Context<Self>,
    ) -> Vec<Source> {
        let Some(request) = self.image_request(cx) else {
            return sources;
        };
        let ItemContent::ImageRequest { comments, .. } = &request.content else {
            return sources;
        };
        let (images, mut rest): (Vec<_>, Vec<_>) = sources
            .into_iter()
            .partition(|source| is_image(&source.name()));
        if images.is_empty() && rest.is_empty() {
            return rest;
        }
        let left = if self.sending.contains(&request.id) {
            images
        } else {
            self.error = None;
            let slots = self.image_slots.entry(request.id.clone()).or_default();
            slots.fill(&slot_ids(comments), images)
        };
        if self.pending_request(cx).is_some() {
            if let Some(other) = rest.first() {
                self.error = Some(m::image_request_not_an_image(other.name()).into());
            }
            rest.clear();
        } else {
            rest.extend(left);
        }
        cx.notify();
        rest
    }

    /// Forgets the images pasted for requests nobody waits for any more.
    pub(super) fn drop_answered_slots(&mut self, cx: &App) {
        if !self.image_slots.is_empty() {
            let model = &self.workspace.read(cx).model;
            self.image_slots
                .retain(|id, _| model.pending_request(id).is_some());
        }
    }

    #[cfg(test)]
    pub(super) fn pasted_image_ids(&self, request_id: &str) -> Vec<String> {
        self.image_slots
            .get(request_id)
            .map(|slots| slots.pasted.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Enter in the composer sends the images pasted, once there is one.
    pub(super) fn send_pasted_images(&mut self, request: &ThreadItem, cx: &mut Context<Self>) {
        let any = self
            .image_slots
            .get(&request.id)
            .is_some_and(|slots| !slots.pasted.is_empty());
        if any {
            self.answer_images(request, true, cx);
        }
    }

    fn answer_images(&mut self, request: &ThreadItem, with: bool, cx: &mut Context<Self>) {
        if !self.sending.insert(request.id.clone()) {
            return;
        }
        self.error = None;
        let pasted: Vec<(String, Source)> = self
            .image_slots
            .get(&request.id)
            .filter(|_| with)
            .into_iter()
            .flat_map(|slots| &slots.pasted)
            .map(|(id, source)| (id.clone(), source.clone()))
            .collect();
        let engine = self.workspace.read(cx).engine.clone();
        let (thread_id, request_id) = (request.thread_id.clone(), request.id.clone());
        let answered = request.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let images = pasted
                        .into_iter()
                        .map(|(id, source)| {
                            let name = source.name();
                            let (_, mime_type, bytes) = source
                                .read()
                                .ok()
                                .and_then(|bytes| prepare_image(&name_of_image(&bytes)?, bytes))
                                .ok_or_else(|| m::composer_attachment_empty(&name))?;
                            Ok(PastedImage {
                                id,
                                mime_type: mime_type.to_owned(),
                                bytes,
                            })
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    engine
                        .answer_image_request(&thread_id, &request_id, &images)
                        .map_err(|error| super::command_error_message(&error))
                })
                .await;
            this.update(cx, |this, cx| {
                this.sending.remove(&answered);
                if let Err(error) = result
                    && this
                        .image_request(cx)
                        .is_some_and(|request| request.id == answered)
                {
                    this.error = Some(error.into());
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn images_panel(
        &mut self,
        request: &ThreadItem,
        number: u32,
        comments: &[ImageComment],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let total = slot_ids(comments).len();
        let given = self
            .image_slots
            .get(&request.id)
            .map_or(0, |slots| slots.pasted.len());
        let sending = self.sending.contains(&request.id);
        let text_waits = !self.text(cx).trim().is_empty()
            && self
                .pending_request(cx)
                .is_some_and(|own| own.id == request.id);
        let rows: Vec<AnyElement> = comments
            .iter()
            .enumerate()
            .map(|(index, comment)| self.image_comment(request, comments, index, comment, cx))
            .collect();
        let (skipped, sent) = (request.clone(), request.clone());
        Panel::new()
            .child(panel_title(
                IconName::Image,
                m::image_request_title(total),
                Some(format!("#{number}")),
                &colors,
            ))
            .child(muted_note(m::image_request_note(total), &colors))
            .child(
                div()
                    .id(SharedString::from(format!("images-{}", request.id)))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(if text_waits {
                        div()
                            .debug_selector(|| "image-request-text-waits".into())
                            .child(muted_note(m::image_request_text_waits(), &colors))
                            .into_any_element()
                    } else {
                        muted_note(m::image_request_progress(given, total), &colors)
                            .into_any_element()
                    })
                    .child(
                        actions()
                            .when(given == 0, |row| {
                                row.child(
                                    Button::new("images-skip")
                                        .label(m::image_request_skip(total))
                                        .size(ButtonSize::Sm)
                                        .variant(ButtonVariant::Ghost)
                                        .disabled(sending)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.answer_images(&skipped, false, cx)
                                        })),
                                )
                            })
                            .child(
                                Button::new("images-send")
                                    .label(if given > 0 && given < total {
                                        m::image_request_send_some(given)
                                    } else {
                                        m::image_request_send()
                                    })
                                    .size(ButtonSize::Sm)
                                    .disabled(sending || given == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.answer_images(&sent, true, cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// A comment with its slots beside it.
    fn image_comment(
        &self,
        request: &ThreadItem,
        comments: &[ImageComment],
        index: usize,
        comment: &ImageComment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let place = match (&comment.at, &comment.path) {
            (None, _) => m::image_request_description(),
            (Some(at), path) => {
                let at = relative_time(at, chrono::Utc::now());
                match (path, comment.line) {
                    (Some(path), Some(line)) => format!("{at} · {path}:{line}"),
                    (Some(path), None) => format!("{at} · {path}"),
                    (None, _) => at,
                }
            }
        };
        let url = comment.url.clone();
        let slots: Vec<AnyElement> = comment
            .images
            .iter()
            .map(|image| self.image_slot(request, comments, &image.id, cx))
            .collect();
        div()
            .when(index > 0, |row| {
                row.mt_2p5()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(colors.border)
            })
            .flex()
            .flex_wrap()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .children(comment.author.clone().map(|author| {
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(author)
                            }))
                            .child(div().min_w_0().truncate().child(place)),
                    )
                    .when(!comment.text.is_empty(), |column| {
                        column.child(
                            div()
                                .text_sm()
                                .text_color(colors.foreground.opacity(0.85))
                                .line_clamp(3)
                                .child(comment.text.clone()),
                        )
                    })
                    .when(url.starts_with("https://"), |column| {
                        column.child(
                            div()
                                .id(("image-comment-open", index))
                                .debug_selector(move || format!("image-comment-open-{index}"))
                                .self_start()
                                .flex()
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .hover(|link| link.text_color(colors.foreground))
                                .child(m::image_request_open())
                                .child(Icon::new(IconName::ExternalLink).size_3())
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .max_w(px(264.))
                    .children(slots),
            )
            .into_any_element()
    }

    fn pick_slot(&mut self, request_id: &str, id: &str) {
        let slots = self.image_slots.entry(request_id.to_owned()).or_default();
        slots.picked = Some(id.to_owned());
    }

    fn image_slot(
        &self,
        request: &ThreadItem,
        comments: &[ImageComment],
        id: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let sending = self.sending.contains(&request.id);
        let nothing = ImageSlots::default();
        let slots = self.image_slots.get(&request.id).unwrap_or(&nothing);
        let next = slots.next(&slot_ids(comments)) == Some(id);
        let group = SharedString::from(format!("image-slot-{id}"));
        let selector = group.to_string();
        let slot = div()
            .id(group.clone())
            .debug_selector(move || selector)
            .group(group.clone())
            .relative()
            .w(px(128.))
            .h(px(76.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_lg()
            .border_1()
            .text_xs()
            .text_color(colors.muted_foreground)
            .when(!sending, |slot| slot.cursor_pointer());
        let (request_id, id) = (request.id.clone(), id.to_owned());
        let Some(source) = slots.pasted.get(&id) else {
            return slot
                .when(!next, |slot| {
                    slot.border_dashed()
                        .border_color(colors.input)
                        .child(m::image_request_slot())
                })
                .when(next, |slot| {
                    slot.border_color(colors.ring).child(Kbd::new(edit_shortcut(
                        EditAction::Paste,
                        cfg!(target_os = "macos"),
                    )))
                })
                .on_drop({
                    let (request_id, id) = (request_id.clone(), id.clone());
                    cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                        cx.stop_propagation();
                        this.pick_slot(&request_id, &id);
                        this.attach_paths(paths.paths().to_vec(), window, cx);
                    })
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pick_slot(&request_id, &id);
                    this.focus(window, cx);
                    cx.notify();
                }))
                .into_any_element();
        };
        let (preview, name) = (source.preview(), source.name());
        slot.border_color(colors.border)
            .bg(colors.muted)
            .child(
                img(source.preview())
                    .size_full()
                    .rounded_lg()
                    .object_fit(ObjectFit::Cover)
                    .when(sending, |image| image.opacity(0.5)),
            )
            .on_click(move |_, window, cx| {
                crate::markdown::show_image_source(preview.clone(), name.clone(), window, cx)
            })
            .when(!sending, |slot| {
                slot.child(
                    div()
                        .id(SharedString::from(format!("image-remove-{id}")))
                        .absolute()
                        .top_1()
                        .right_1()
                        .size_5()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(colors.foreground)
                        .text_color(colors.background)
                        .opacity(0.)
                        .group_hover(group, |style| style.opacity(1.))
                        .child(Icon::new(IconName::X).size_3())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            if let Some(slots) = this.image_slots.get_mut(&request_id) {
                                slots.pasted.remove(&id);
                                slots.picked = Some(id.clone());
                            }
                            this.focus(window, cx);
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }
}
