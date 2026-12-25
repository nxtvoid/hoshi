//! A thread's issue whole: its fields, description, files and comments, with what the account
//! can change of it.

use super::conversation::{
    Chosen, Message, comment_menu, confirm_delete, conversation, reply_prompt,
};
use super::panel_message;
use super::pull_request::{chip, section_title, skeleton};
use crate::issues::{
    Draft, Issues, Shown, Taken, Writing, error_message, external_button, key_and_kind, moves_menu,
    written_in,
};
use crate::m;
use crate::state::Workspace;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;
use hoshi_core::{IssueAction, IssueAttachment, IssueComment, IssueDetail, IssuePerson};
use hoshi_ui::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

const SEARCH_DELAY: Duration = Duration::from_millis(250);

struct PeoplePicker {
    open: bool,
    query: Entity<InputState>,
    /// Or why they couldn't be asked for.
    found: Option<Result<Vec<IssuePerson>, String>>,
    search: Option<Task<()>>,
}

fn box_key(writing: &Writing) -> String {
    match writing {
        Writing::Description => "description".into(),
        Writing::Reply(id) => format!("reply-{id}"),
        Writing::Edit(id) => format!("edit-{id}"),
    }
}

pub struct IssueSurface {
    workspace: Entity<Workspace>,
    issues: Entity<Issues>,
    thread_id: String,
    /// The issue what is written here is for.
    key: Option<String>,
    /// The account it is written with; see [`Issues::generation`].
    generation: usize,
    comment: Entity<TextareaState>,
    to_customer: bool,
    newest_first: bool,
    title: Option<(Entity<InputState>, Subscription)>,
    /// The title the tracker didn't take, which only goes again when asked to.
    refused_title: Option<String>,
    writings: HashMap<Writing, (Entity<TextareaState>, Subscription)>,
    scroll: ScrollHandle,
    /// The box just opened or refused, until it is scrolled into view.
    opened: Rc<RefCell<Option<Writing>>>,
    people: PeoplePicker,
    _subscriptions: Vec<Subscription>,
}

pub enum IssueSurfaceEvent {
    Sorted { newest_first: bool },
}

impl EventEmitter<IssueSurfaceEvent> for IssueSurface {}

impl IssueSurface {
    pub fn new(
        workspace: Entity<Workspace>,
        thread_id: String,
        newest_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let issues = workspace.read(cx).issues.clone();
        let comment =
            cx.new(|cx| crate::locale::textarea(m::write_comment, window, cx).auto_grow(3, 10));
        let query = cx.new(|cx| crate::locale::input(m::search_people, window, cx));
        let this = cx.weak_entity();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let handled = this
                .update(cx, |this, cx| {
                    this.key_pressed(&event.keystroke, window, cx)
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
        let subscriptions = vec![
            keys,
            cx.on_release(|this, cx| {
                this.keep_draft(cx);
                this.let_go_of_pictures(cx)
            }),
            cx.subscribe_in(&issues, window, |this, _, taken: &Taken, window, cx| {
                if this.key.as_ref() == Some(&taken.key) {
                    this.sent(&taken.action, window, cx);
                }
            }),
            cx.observe_in(&issues, window, |this, _, window, cx| {
                this.keep_up(window, cx)
            }),
            cx.subscribe(&comment, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&query, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.search_people(cx);
                }
            }),
        ];
        let key = issues.read(cx).key_of(&thread_id).map(str::to_owned);
        if let Some(key) = &key {
            issues.update(cx, |issues, cx| issues.read(key, false, cx));
        }
        let generation = issues.read(cx).generation();
        let mut this = Self {
            workspace,
            issues,
            thread_id,
            key,
            generation,
            comment,
            to_customer: false,
            newest_first,
            title: None,
            refused_title: None,
            writings: HashMap::new(),
            scroll: ScrollHandle::new(),
            opened: Rc::default(),
            people: PeoplePicker {
                open: false,
                query,
                found: None,
                search: None,
            },
            _subscriptions: subscriptions,
        };
        this.restore_draft(window, cx);
        this
    }

    /// Leaves what is being written with the issues, for when this issue shows again.
    fn keep_draft(&self, cx: &mut App) {
        let Some(key) = &self.key else {
            return;
        };
        let text = |state: &Entity<TextareaState>| state.read(cx).value().to_string();
        let draft = Draft {
            comment: text(&self.comment),
            to_customer: self.to_customer,
            title: self
                .title
                .as_ref()
                .map(|(title, _)| title.read(cx).value().to_string()),
            writings: self
                .writings
                .iter()
                .map(|(writing, (state, _))| (writing.clone(), text(state)))
                .collect(),
        };
        self.issues.update(cx, |issues, _| {
            issues.keep_draft(key, self.generation, draft)
        });
    }

    fn restore_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let issues = self.issues.read(cx);
        self.generation = issues.generation();
        let draft = self
            .key
            .as_ref()
            .map(|key| issues.draft(key))
            .unwrap_or_default();
        self.to_customer = draft.to_customer;
        self.comment.update(cx, |comment, cx| {
            comment.set_value(draft.comment, window, cx)
        });
        self.title = draft.title.map(|title| Self::title_box(title, window, cx));
        self.writings = draft
            .writings
            .into_iter()
            .map(|(writing, text)| {
                let text_box = Self::text_box(&writing, &text, window, cx);
                (writing, text_box)
            })
            .collect();
    }

    /// Closes or empties the box whose text the tracker took.
    fn sent(&mut self, action: &IssueAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            IssueAction::Comment { reply_to: None, .. } => {
                self.to_customer = false;
                self.comment
                    .update(cx, |comment, cx| comment.set_value("", window, cx));
            }
            IssueAction::Edit { title: Some(_), .. } => self.title = None,
            action => {
                if let Some(writing) = written_in(action) {
                    self.writings.remove(&writing);
                }
            }
        }
        cx.notify();
    }

    /// Looks for what changed in the tracker, while the user has hoshi in front.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = &self.key
            && cx.active_window().is_some()
        {
            self.issues.update(cx, |issues, cx| issues.refresh(key, cx));
        }
    }

    /// GPUI keeps each picture it drew, as large as it is unpacked, until told otherwise.
    fn let_go_of_pictures(&self, cx: &mut App) {
        let Some(detail) = self.shown(cx).detail else {
            return;
        };
        let engine = self.workspace.read(cx).engine.clone();
        for attachment in &detail.attachments {
            if !attachment.mime_type.starts_with("image/") {
                continue;
            }
            let source = ImageSource::from(engine.issue_file(&detail.issue, attachment));
            if let ImageSource::Resource(resource) = &source
                && let Some(Ok(image)) = cx.fetch_asset::<ImgResourceLoader>(resource)
            {
                cx.drop_image(image, None);
            }
            source.remove_asset(cx);
        }
    }

    fn sort(&mut self, newest_first: bool, cx: &mut Context<Self>) {
        self.newest_first = newest_first;
        cx.emit(IssueSurfaceEvent::Sorted { newest_first });
        cx.notify();
    }

    /// Puts what was written away with its issue when another one shows.
    fn keep_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self
            .issues
            .read(cx)
            .key_of(&self.thread_id)
            .map(str::to_owned);
        if self.key != key {
            self.keep_draft(cx);
            self.let_go_of_pictures(cx);
            self.key = key;
            self.restore_draft(window, cx);
            self.people.open = false;
            self.people.found = None;
            self.people.search = None;
        }
        cx.notify();
    }

    fn send_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else {
            return;
        };
        let body = self.comment.read(cx).value().trim().to_owned();
        if body.is_empty() {
            return;
        }
        let action = IssueAction::Comment {
            body,
            to_customer: self.to_customer,
            reply_to: None,
        };
        self.act(key, action, window, cx, |_| {});
    }

    /// Changes the issue; `refused` runs if the tracker doesn't take it, unless another one
    /// shows by then.
    fn act(
        &self,
        key: String,
        action: IssueAction,
        window: &mut Window,
        cx: &mut Context<Self>,
        refused: impl FnOnce(&mut Self) + 'static,
    ) {
        let sent = self
            .issues
            .update(cx, |issues, cx| issues.act(&key, action, cx));
        cx.spawn_in(window, async move |this, cx| {
            if sent.await {
                return;
            }
            this.update(cx, |this, cx| {
                if this.key.as_ref() == Some(&key) {
                    refused(this);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn shown(&self, cx: &App) -> Shown {
        let issues = self.issues.read(cx);
        self.key
            .as_ref()
            .map(|key| issues.shown(key))
            .unwrap_or_default()
    }

    /// Ctrl+Enter sends the box being written in and Escape leaves it; whether it was one of
    /// those.
    fn key_pressed(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = keystroke.modifiers;
        let submit = keystroke.key == "enter"
            && !modifiers.shift
            && !modifiers.alt
            && if cfg!(target_os = "macos") {
                modifiers.platform
            } else {
                modifiers.control
            };
        let escape = keystroke.key == "escape" && !modifiers.modified();
        if !submit && !escape {
            return false;
        }
        if submit && self.comment.focus_handle(cx).is_focused(window) {
            self.send_comment(window, cx);
            return true;
        }
        let writing = self
            .writings
            .iter()
            .find(|(_, (state, _))| state.focus_handle(cx).is_focused(window))
            .map(|(writing, _)| writing.clone());
        let titled = self
            .title
            .as_ref()
            .is_some_and(|(title, _)| title.focus_handle(cx).is_focused(window));
        match writing {
            Some(writing) if submit => self.save(writing, window, cx),
            Some(writing) => self.cancel(&writing, cx),
            None if titled && escape => {
                if !self.shown(cx).changing {
                    self.title = None;
                    cx.notify();
                }
            }
            None => return false,
        }
        true
    }

    fn write(
        &mut self,
        writing: Writing,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text_box = Self::text_box(&writing, initial, window, cx);
        text_box.0.update(cx, |state, cx| state.focus(window, cx));
        *self.opened.borrow_mut() = Some(writing.clone());
        self.writings.insert(writing, text_box);
        cx.notify();
    }

    fn text_box(
        writing: &Writing,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<TextareaState>, Subscription) {
        let state = cx.new(|cx| {
            let state = match writing {
                Writing::Reply(_) => crate::locale::textarea(m::write_reply, window, cx),
                _ => TextareaState::new(window, cx),
            };
            let (least, most) = match writing {
                Writing::Description => (6, 14),
                _ => (3, 10),
            };
            state
                .auto_grow(least, most)
                .default_value(initial.to_owned())
        });
        let changes = cx.subscribe(&state, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        (state, changes)
    }

    /// What was written stays while it is on its way, as it may be refused.
    fn cancel(&mut self, writing: &Writing, cx: &mut Context<Self>) {
        if !self.shown(cx).changing {
            self.writings.remove(writing);
            cx.notify();
        }
    }

    fn save(&mut self, writing: Writing, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.shown(cx);
        let (Some(key), Some(detail), Some((state, _))) =
            (self.key.clone(), shown.detail, self.writings.get(&writing))
        else {
            return;
        };
        let text = state.read(cx).value().trim().to_owned();
        if shown.changing || text.is_empty() && writing != Writing::Description {
            return;
        }
        let before = match &writing {
            Writing::Description => Some(&detail.description),
            Writing::Reply(_) => None,
            Writing::Edit(id) => detail
                .comments
                .iter()
                .find(|comment| comment.id == *id)
                .map(|comment| &comment.body),
        };
        if before.is_some_and(|before| before.trim() == text) {
            self.cancel(&writing, cx);
            return;
        }
        let action = match writing.clone() {
            Writing::Description => IssueAction::Edit {
                title: None,
                description: Some(text),
            },
            Writing::Reply(id) => IssueAction::Comment {
                body: text,
                to_customer: false,
                reply_to: Some(id),
            },
            Writing::Edit(id) => IssueAction::EditComment { id, body: text },
        };
        self.act(key, action, window, cx, move |this| {
            *this.opened.borrow_mut() = Some(writing);
        });
    }

    fn write_title(&mut self, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let title = Self::title_box(title, window, cx);
        title.0.update(cx, |state, cx| state.focus(window, cx));
        self.title = Some(title);
        cx.notify();
    }

    fn title_box(
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Subscription) {
        let state = cx.new(|cx| InputState::new(window, cx).default_value(title));
        let events = cx.subscribe_in(&state, window, |this, _, event, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => this.refused_title = None,
                InputEvent::Blur => {}
                _ => return,
            }
            this.save_title(window, cx);
        });
        (state, events)
    }

    fn save_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.shown(cx);
        let (Some(key), Some(detail), Some((state, _))) =
            (self.key.clone(), shown.detail, &self.title)
        else {
            return;
        };
        if shown.changing {
            return;
        }
        let title = state.read(cx).value().trim().to_owned();
        if title.is_empty() || title == detail.issue.title {
            self.title = None;
            cx.notify();
            return;
        }
        if self.refused_title.as_ref() == Some(&title) {
            return;
        }
        let action = IssueAction::Edit {
            title: Some(title.clone()),
            description: None,
        };
        self.act(key, action, window, cx, |this| {
            this.refused_title = Some(title);
        });
    }

    fn delete_comment(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone() else {
            return;
        };
        let this = cx.weak_entity();
        // The menu that asked for it closes first.
        window.defer(cx, move |window, cx| {
            let confirmed = DialogLayer::confirm(confirm_delete(), window, cx);
            window
                .spawn(cx, async move |cx| {
                    if !confirmed.await {
                        return;
                    }
                    this.update_in(cx, |this, window, cx| {
                        if this.key.as_ref() == Some(&key) {
                            let action = IssueAction::DeleteComment { id };
                            this.act(key, action, window, cx, |_| {});
                        }
                    })
                    .ok();
                })
                .detach();
        });
    }

    /// The box of `writing` with its buttons.
    fn editor(
        &self,
        writing: Writing,
        save: String,
        changing: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((state, _)) = self.writings.get(&writing) else {
            return div().into_any_element();
        };
        let blank = writing != Writing::Description && state.read(cx).value().trim().is_empty();
        let key = box_key(&writing);
        let (boxed, saves) = (format!("issue-{key}"), format!("issue-{key}-save"));
        let cancelled = writing.clone();
        let reveal = {
            let (opened, scroll) = (self.opened.clone(), self.scroll.clone());
            let (writing, this) = (writing.clone(), cx.entity_id());
            move |children: Vec<Bounds<Pixels>>, _: &mut Window, cx: &mut App| {
                if opened.borrow().as_ref() != Some(&writing) {
                    return;
                }
                opened.take();
                let below = children.last().map_or(px(0.), |buttons| {
                    buttons.bottom() + px(12.) - scroll.bounds().bottom()
                });
                if below > px(0.) {
                    let offset = scroll.offset();
                    scroll.set_offset(point(offset.x, offset.y - below));
                    cx.defer(move |cx| cx.notify(this));
                }
            }
        };
        div()
            .on_children_prepainted(reveal)
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .debug_selector(move || boxed)
                    .rounded_lg()
                    .border_1()
                    .border_color(colors.input)
                    .px_2p5()
                    .py_1p5()
                    .text_xs()
                    .child(
                        text_area(state)
                            .appearance(false)
                            .xsmall()
                            .disabled(changing),
                    ),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new(SharedString::from(format!("issue-{key}-cancel")))
                            .label(m::cancel())
                            .size(ButtonSize::Xs)
                            .variant(ButtonVariant::Ghost)
                            .disabled(changing)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.cancel(&cancelled, cx)),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector({
                                let saves = saves.clone();
                                move || saves
                            })
                            .child(
                                Button::new(SharedString::from(saves))
                                    .label(save)
                                    .size(ButtonSize::Xs)
                                    .disabled(changing || blank)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.save(writing.clone(), window, cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn title(
        &self,
        detail: &IssueDetail,
        changing: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let frame = div()
            .debug_selector(|| "issue-title".into())
            .flex_1()
            .min_w_0()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD);
        if let Some((title, _)) = &self.title {
            return frame
                .child(text_input(title).small().disabled(changing))
                .into_any_element();
        }
        let title = detail.issue.title.clone();
        let written = title.clone();
        frame
            .group("issue-title")
            .flex()
            .items_start()
            .gap_1()
            .child(div().min_w_0().line_height(px(24.)).child(title))
            .when(detail.allowed.edit && !changing, |row| {
                row.child(
                    div()
                        .id("issue-edit-title")
                        .debug_selector(|| "issue-edit-title".into())
                        .flex_none()
                        .mt(px(3.))
                        .p_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_color(colors.muted_foreground)
                        .opacity(0.)
                        .group_hover("issue-title", |button| button.opacity(1.))
                        .hover(|button| button.text_color(colors.foreground))
                        .child(Icon::new(IconName::Pencil).size_3p5())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.write_title(written.clone(), window, cx)
                        }))
                        .with_tooltip(m::edit_title()),
                )
            })
            .into_any_element()
    }

    /// A thread of comments, with a box to answer in it unless its first one is gone or a
    /// customer could read the answer.
    fn thread(
        &self,
        comments: &[&IssueComment],
        detail: &IssueDetail,
        changing: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let messages = comments
            .iter()
            .map(|comment| self.message(comment, detail, changing, colors, cx))
            .collect();
        let first = comments[0].thread().to_owned();
        let there = comments[0].reply_to.is_none() || detail.older_comments > 0;
        let foot = (detail.allowed.comment && !detail.has_customer && there).then(|| {
            let reply = Writing::Reply(first.clone());
            if self.writings.contains_key(&reply) {
                return self.editor(reply, m::reply(), changing, colors, cx);
            }
            let open =
                cx.listener(move |this, _, window, cx| this.write(reply.clone(), "", window, cx));
            div()
                .flex()
                .child(reply_prompt(&first, colors, open))
                .into_any_element()
        });
        conversation(None, messages, Vec::new(), foot, colors)
    }

    fn message(
        &self,
        comment: &IssueComment,
        detail: &IssueDetail,
        changing: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> Message {
        let id = SharedString::from(format!("issue-comment-{}", comment.id));
        let writing = Writing::Edit(comment.id.clone());
        let editing = self.writings.contains_key(&writing);
        let edit = detail.allowed.edit_comments.then(|| {
            if comment.locked {
                let url = format!("{}?focusedCommentId={}", detail.issue.url, comment.id);
                let open: Chosen = Rc::new(move |_, cx| cx.open_url(&url));
                return (m::edit_in_jira(), open);
            }
            let (this, body, writing) = (cx.weak_entity(), comment.body.clone(), writing.clone());
            let open: Chosen = Rc::new(move |window, cx| {
                this.update(cx, |this, cx| {
                    this.write(writing.clone(), &body, window, cx)
                })
                .ok();
            });
            (m::edit(), open)
        });
        let delete = detail.allowed.delete_comments.then(|| {
            let (this, id) = (cx.weak_entity(), comment.id.clone());
            let delete: Chosen = Rc::new(move |window, cx| {
                this.update(cx, |this, cx| this.delete_comment(id.clone(), window, cx))
                    .ok();
            });
            delete
        });
        let changeable = comment.mine && !editing && (edit.is_some() || delete.is_some());
        Message {
            author: comment.author.clone().unwrap_or_default(),
            mine: comment.mine,
            created_at: comment.created_at.clone(),
            mark: comment.internal.then(|| {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(colors.muted_foreground)
                    .child(
                        Icon::new(IconName::Lock)
                            .size_3()
                            .text_color(colors.warning),
                    )
                    .child(m::issue_internal())
                    .into_any_element()
            }),
            menu: changeable.then(|| comment_menu(&comment.id, changing, edit, delete)),
            body: if editing {
                self.editor(writing, m::save(), changing, colors, cx)
            } else {
                crate::markdown::markdown(id.clone(), comment.body.clone(), colors)
                    .into_any_element()
            },
            id,
        }
    }

    fn set_people_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.people.open = open;
        if open {
            self.search_people(cx);
        } else {
            self.people.search = None;
        }
        cx.notify();
    }

    fn search_people(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.key.clone().filter(|_| self.people.open) else {
            return;
        };
        let query = self.people.query.read(cx).value().to_string();
        let engine = self.workspace.read(cx).engine.clone();
        self.people.found = None;
        self.people.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = cx
                .background_spawn(async move { engine.issue_people(&key, &query) })
                .await;
            this.update(cx, |this, cx| {
                this.people.found = Some(found.map_err(|error| error_message(&error)));
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn assign(&mut self, person: Option<String>, cx: &mut Context<Self>) {
        self.set_people_open(false, cx);
        if let Some(key) = &self.key {
            self.issues.update(cx, |issues, cx| {
                issues.act(key, IssueAction::Assign { person }, cx).detach()
            });
        }
    }

    fn assignee(
        &self,
        detail: &IssueDetail,
        changing: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = detail
            .issue
            .assignee
            .clone()
            .unwrap_or_else(m::issue_unassigned);
        if !detail.allowed.assign || changing {
            return div().child(name).into_any_element();
        }
        let assigned = detail.issue.assignee.is_some();
        let found = self.people.found.clone();
        let query = self.people.query.clone();
        let focus = query.focus_handle(cx);
        let this = cx.weak_entity();
        let (accent, muted) = (colors.accent, colors.muted_foreground);
        Popover::new("issue-people")
            .align(Align::Start)
            .w(px(256.))
            .modal(true)
            .open(self.people.open)
            .initial_focus(PopoverFocus::Handle(focus))
            .on_open_change(cx.listener(|this, change: &PopoverChange, _, cx| {
                this.set_people_open(change.open, cx)
            }))
            .trigger(move |open| {
                div()
                    .id("issue-assignee")
                    .debug_selector(|| "issue-assignee".into())
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1p5()
                    .py_0p5()
                    .ml(px(-6.))
                    .rounded_md()
                    .cursor_pointer()
                    .when(open, |this| this.bg(accent))
                    .hover(move |this| this.bg(accent))
                    .child(name)
                    .child(Icon::new(IconName::ChevronDown).size_3().text_color(muted))
            })
            .content(move |_, _, cx| {
                let colors = cx.hoshi().clone();
                let note = |text: String| {
                    div()
                        .px_2()
                        .py_1p5()
                        .text_color(colors.muted_foreground)
                        .child(text)
                        .into_any_element()
                };
                let row = |id: usize, label: String, person: Option<String>| {
                    let this = this.clone();
                    div()
                        .id(("issue-person", id))
                        .debug_selector(move || format!("issue-person-{id}"))
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .truncate()
                        .hover(|row| row.bg(colors.accent))
                        .on_click(move |_, _, cx| {
                            let person = person.clone();
                            this.update(cx, |this, cx| this.assign(person, cx)).ok();
                        })
                        .child(label)
                        .into_any_element()
                };
                let mut list = Vec::new();
                if assigned {
                    list.push(row(0, m::issue_unassigned(), None));
                }
                match found {
                    None => list.push(note(m::searching_people())),
                    Some(Err(error)) => list.push(
                        div()
                            .debug_selector(|| "issue-people-error".into())
                            .child(note(error))
                            .into_any_element(),
                    ),
                    Some(Ok(found)) if found.is_empty() => list.push(note(m::no_matches())),
                    Some(Ok(found)) => list.extend(
                        found
                            .into_iter()
                            .enumerate()
                            .map(|(index, person)| row(index + 1, person.name, Some(person.id))),
                    ),
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1p5()
                    .text_xs()
                    .child(
                        div()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.input)
                            .px_2()
                            .child(text_input(&query).appearance(false).small()),
                    )
                    .child(
                        div()
                            .id("issue-people-list")
                            .flex()
                            .flex_col()
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .children(list),
                    )
            })
            .into_any_element()
    }

    fn header(
        &self,
        detail: &IssueDetail,
        shown: &Shown,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1p5()
            .px_3()
            .py_2p5()
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(key_and_kind(&detail.issue))
                    .child(external_button(
                        "issue-external",
                        detail.issue.url.clone(),
                        colors,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_3()
                    .child(self.title(detail, shown.changing, colors, cx))
                    .child(div().flex_none().child(moves_menu(
                        "issue-status",
                        Align::End,
                        detail,
                        shown.changing,
                        &self.issues,
                        colors,
                    ))),
            )
    }

    fn error_banner(&self, error: String, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.hoshi().clone();
        div()
            .debug_selector(|| "issue-error".into())
            .flex_none()
            .flex()
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .bg(colors.destructive.opacity(0.1))
            .text_xs()
            .text_color(colors.destructive)
            .child(div().flex_1().min_w_0().child(error))
            .child(
                div()
                    .id("issue-error-dismiss")
                    .flex_none()
                    .cursor_pointer()
                    .hover(|dismiss| dismiss.text_color(colors.foreground))
                    .child(Icon::new(IconName::X).size_3p5())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(key) = &this.key {
                            this.issues
                                .update(cx, |issues, cx| issues.dismiss_error(key, cx));
                        }
                    }))
                    .with_tooltip(m::dismiss()),
            )
    }

    fn fields(
        &self,
        detail: &IssueDetail,
        shown: &Shown,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let field = |label: String, value: AnyElement| {
            div()
                .flex()
                .items_center()
                .min_h_6()
                .child(
                    div()
                        .w(px(96.))
                        .flex_none()
                        .text_color(colors.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(value),
                )
        };
        let text = |label: String, value: Option<&String>| {
            value.map(|value| field(label, div().child(value.clone()).into_any_element()))
        };
        let assignee = self.assignee(detail, shown.changing, colors, cx);
        let parent = detail
            .parent
            .as_ref()
            .map(|parent| format!("{} {}", parent.key, parent.title));
        let labels = (!detail.labels.is_empty()).then(|| {
            let labels = detail
                .labels
                .iter()
                .map(|label| chip(colors).child(label.clone()));
            field(
                m::pr_labels(),
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(labels)
                    .into_any_element(),
            )
        });
        div()
            .flex()
            .flex_col()
            .text_xs()
            .child(field(m::issue_assignee(), assignee))
            .children(text(m::issue_priority(), detail.issue.priority.as_ref()))
            .children(text(m::issue_sprint(), detail.sprint.as_ref()))
            .children(text(m::issue_parent(), parent.as_ref()))
            .children(text(m::issue_reporter(), detail.reporter.as_ref()))
            .children(labels)
    }

    fn comment_box(
        &self,
        detail: &IssueDetail,
        shown: &Shown,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let changing = shown.changing;
        let empty = self.comment.read(cx).value().trim().is_empty();
        let to_customer = self.to_customer;
        let this = cx.weak_entity();
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .debug_selector(|| "issue-comment-box".into())
                    .rounded_lg()
                    .border_1()
                    .border_color(colors.input)
                    .px_2p5()
                    .py_1p5()
                    .text_xs()
                    .child(
                        text_area(&self.comment)
                            .appearance(false)
                            .xsmall()
                            .disabled(changing),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .when(detail.has_customer, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_1()
                                .items_center()
                                .gap_2()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(
                                    Switch::new("issue-to-customer")
                                        .checked(to_customer)
                                        .disabled(changing)
                                        .on_change(move |on, _, cx| {
                                            this.update(cx, |this, cx| {
                                                this.to_customer = on;
                                                cx.notify();
                                            })
                                            .ok();
                                        }),
                                )
                                .child(m::issue_answer_customer()),
                        )
                    })
                    .child(
                        div().debug_selector(|| "issue-comment-send".into()).child(
                            Button::new("issue-comment-send")
                                .label(if detail.has_customer && !to_customer {
                                    m::issue_internal_note()
                                } else {
                                    m::comment()
                                })
                                .size(ButtonSize::Xs)
                                .disabled(changing || empty)
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.send_comment(window, cx)
                                    }),
                                ),
                        ),
                    ),
            )
    }

    fn body(
        &self,
        detail: &IssueDetail,
        shown: &Shown,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = colors.muted_foreground;
        let section = |title: Div| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_3()
                .border_t_1()
                .border_color(colors.border)
                .child(title)
        };
        let describing = self.writings.contains_key(&Writing::Description);
        let describe = (detail.allowed.edit && !describing).then(|| {
            let (locked, url) = (detail.description_locked, detail.issue.url.clone());
            let written = detail.description.clone();
            div()
                .debug_selector(|| "issue-edit-description".into())
                .child(
                    Button::new("issue-edit-description")
                        .icon(if locked {
                            IconName::ExternalLink
                        } else {
                            IconName::Pencil
                        })
                        .label(if locked { m::edit_in_jira() } else { m::edit() })
                        .size(ButtonSize::Xs)
                        .variant(ButtonVariant::Ghost)
                        .disabled(shown.changing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if locked {
                                cx.open_url(&url);
                            } else {
                                this.write(Writing::Description, &written, window, cx);
                            }
                        })),
                )
        });
        let description = if describing {
            let changing = shown.changing;
            self.editor(Writing::Description, m::save(), changing, colors, cx)
        } else if detail.description.trim().is_empty() {
            div()
                .text_xs()
                .text_color(muted)
                .child(m::pr_no_description())
                .into_any_element()
        } else {
            div()
                .text_xs()
                .child(crate::markdown::markdown(
                    SharedString::from(format!("issue-{}", detail.issue.key)),
                    detail.description.clone(),
                    colors,
                ))
                .into_any_element()
        };
        let newest_first = self.newest_first;
        let threads = threads(&detail.comments, newest_first);
        let sort = (threads.len() > 1).then(|| {
            div().debug_selector(|| "issue-sort".into()).child(
                Button::new("issue-sort")
                    .icon(if newest_first {
                        IconName::ArrowDownWideNarrow
                    } else {
                        IconName::ArrowUpNarrowWide
                    })
                    .label(if newest_first {
                        m::newest_first()
                    } else {
                        m::oldest_first()
                    })
                    .size(ButtonSize::Xs)
                    .variant(ButtonVariant::Ghost)
                    .on_click(cx.listener(move |this, _, _, cx| this.sort(!newest_first, cx))),
            )
        });
        let older = (detail.older_comments > 0).then(|| {
            let url = detail.issue.url.clone();
            div()
                .id("issue-older-comments")
                .text_xs()
                .text_color(muted)
                .cursor_pointer()
                .hover(|this| this.text_color(colors.foreground))
                .child(m::issue_older_comments(detail.older_comments as usize))
                .on_click(move |_, _, cx| cx.open_url(&url))
                .into_any_element()
        });
        let new = detail.allowed.comment.then(|| {
            div()
                .pb_4()
                .child(self.comment_box(detail, shown, colors, cx))
        });
        let (above, below) = if newest_first {
            (None, older)
        } else {
            (older, None)
        };
        let threads: Vec<AnyElement> = threads
            .iter()
            .map(|thread| self.thread(thread, detail, shown.changing, colors, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(self.fields(detail, shown, colors, cx))
            .child(
                section(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .min_h_6()
                        .child(section_title(m::pr_description(), colors))
                        .children(describe),
                )
                .child(description),
            )
            .when(!detail.attachments.is_empty(), |this| {
                let site = site_of(&detail.issue.url).to_owned();
                this.child(
                    section(section_title(m::issue_attachments(), colors)).child(
                        div().flex().flex_wrap().gap_1().text_xs().children(
                            detail
                                .attachments
                                .iter()
                                .map(|each| attachment(each, &site, colors)),
                        ),
                    ),
                )
            })
            .child(
                section(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .min_h_6()
                        .child(section_title(m::issue_comments(), colors))
                        .children(sort),
                )
                .children(new)
                .children(above)
                .children(threads)
                .children(below),
            )
            .into_any_element()
    }
}

/// The page's site, without its path.
fn site_of(url: &str) -> &str {
    url.split_once("/browse/").map_or(url, |(site, _)| site)
}

fn attachment(attachment: &IssueAttachment, site: &str, colors: &Colors) -> impl IntoElement {
    let url = format!("{site}/rest/api/3/attachment/content/{}", attachment.id);
    let accent = colors.accent;
    chip(colors)
        .id(SharedString::from(format!("attachment-{}", attachment.id)))
        .max_w_full()
        .cursor_pointer()
        .hover(move |chip| chip.bg(accent))
        .child(
            Icon::new(IconName::Paperclip)
                .size_3()
                .flex_none()
                .text_color(colors.muted_foreground),
        )
        .child(div().min_w_0().truncate().child(attachment.name.clone()))
        .on_click(move |_, _, cx| cx.open_url(&url))
}

/// The comments by thread, each from the one that starts it: in the order they started, or
/// the one last written in first.
fn threads(comments: &[IssueComment], newest_first: bool) -> Vec<Vec<&IssueComment>> {
    let mut threads: Vec<Vec<&IssueComment>> = Vec::new();
    for comment in comments {
        let same = |thread: &Vec<&IssueComment>| thread[0].thread() == comment.thread();
        let at = threads.iter().position(same).unwrap_or_else(|| {
            threads.push(Vec::new());
            threads.len() - 1
        });
        threads[at].push(comment);
        if newest_first {
            threads[..=at].rotate_right(1);
        }
    }
    threads
}

impl Render for IssueSurface {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let frame = div().flex().flex_col().flex_1().min_h_0();
        let Some(key) = &self.key else {
            return frame.child(panel_message(m::issue_none(), &colors));
        };
        let shown = self.issues.read(cx).shown(key);
        let banner = shown
            .error
            .clone()
            .map(|error| self.error_banner(error, cx).into_any_element());
        let Some(detail) = &shown.detail else {
            return frame
                .when(banner.is_none(), |this| this.child(skeleton(&colors)))
                .children(banner);
        };
        frame
            .child(self.header(detail, &shown, &colors, cx))
            .children(banner)
            .child(
                div()
                    .id("issue-body")
                    .debug_selector(|| "issue-body".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(self.body(detail, &shown, &colors, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::threads;
    use hoshi_core::IssueComment;

    #[test]
    fn answers_go_under_the_comment_that_starts_their_thread_even_once_it_is_gone() {
        let comment = |id: &str, reply_to: Option<&str>| IssueComment {
            id: id.into(),
            author: None,
            body: String::new(),
            created_at: String::new(),
            internal: false,
            reply_to: reply_to.map(str::to_owned),
            mine: false,
            locked: false,
        };
        let comments = [
            comment("2", Some("1")),
            comment("3", None),
            comment("4", None),
            comment("5", Some("1")),
            comment("6", Some("3")),
        ];
        let shown = |newest_first: bool| -> Vec<Vec<&str>> {
            threads(&comments, newest_first)
                .iter()
                .map(|thread| thread.iter().map(|each| each.id.as_str()).collect())
                .collect()
        };
        assert_eq!(shown(false), [vec!["2", "5"], vec!["3", "6"], vec!["4"]]);
        assert_eq!(shown(true), [vec!["3", "6"], vec!["2", "5"], vec!["4"]]);
    }
}
