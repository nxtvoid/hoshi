//! A thread's issue whole: its fields, description, files and comments, with what the account
//! can change of it.

use super::panel_message;
use super::pull_request::{card, chip, section_title, skeleton};
use crate::issues::{Issues, Shown, error_message, external_button, key_and_kind, moves_menu};
use crate::m;
use crate::sections::relative_time;
use crate::state::Workspace;
use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;
use hoshi_core::{IssueAction, IssueAttachment, IssueComment, IssueDetail, IssuePerson};
use hoshi_ui::prelude::*;
use std::time::Duration;

const SEARCH_DELAY: Duration = Duration::from_millis(250);

struct PeoplePicker {
    open: bool,
    query: Entity<InputState>,
    /// Or why they couldn't be asked for.
    found: Option<Result<Vec<IssuePerson>, String>>,
    search: Option<Task<()>>,
}

pub struct IssueSurface {
    workspace: Entity<Workspace>,
    issues: Entity<Issues>,
    thread_id: String,
    /// The issue what is written here is for.
    key: Option<String>,
    comment: Entity<TextareaState>,
    to_customer: bool,
    people: PeoplePicker,
    _subscriptions: Vec<Subscription>,
}

impl IssueSurface {
    pub fn new(
        workspace: Entity<Workspace>,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let issues = workspace.read(cx).issues.clone();
        let comment =
            cx.new(|cx| crate::locale::textarea(m::write_comment, window, cx).auto_grow(3, 10));
        let query = cx.new(|cx| crate::locale::input(m::search_people, window, cx));
        let subscriptions = vec![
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
        Self {
            workspace,
            issues,
            thread_id,
            key,
            comment,
            to_customer: false,
            people: PeoplePicker {
                open: false,
                query,
                found: None,
                search: None,
            },
            _subscriptions: subscriptions,
        }
    }

    /// Lets go of what was written for another issue.
    fn keep_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self
            .issues
            .read(cx)
            .key_of(&self.thread_id)
            .map(str::to_owned);
        if self.key != key {
            self.key = key;
            self.to_customer = false;
            self.people.open = false;
            self.people.found = None;
            self.people.search = None;
            self.comment
                .update(cx, |comment, cx| comment.set_value("", window, cx));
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
        };
        let sent = self
            .issues
            .update(cx, |issues, cx| issues.act(&key, action, cx));
        cx.spawn_in(window, async move |this, cx| {
            if !sent.await {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if this.key.as_ref() == Some(&key) {
                    this.to_customer = false;
                    this.comment
                        .update(cx, |comment, cx| comment.set_value("", window, cx));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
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

    fn header(&self, detail: &IssueDetail, shown: &Shown, colors: &Colors) -> impl IntoElement {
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
                    .child(
                        div()
                            .debug_selector(|| "issue-title".into())
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .line_height(px(24.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(detail.issue.title.clone()),
                    )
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
        self.comment
            .update(cx, |comment, cx| comment.set_disabled(changing, cx));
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
                    .child(text_area(&self.comment).appearance(false).xsmall()),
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
        let section = |title: String| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_3()
                .border_t_1()
                .border_color(colors.border)
                .child(section_title(title, colors))
        };
        let description = if detail.description.trim().is_empty() {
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
        let now = Utc::now();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(self.fields(detail, shown, colors, cx))
            .child(section(m::pr_description()).child(description))
            .when(!detail.attachments.is_empty(), |this| {
                let site = site_of(&detail.issue.url).to_owned();
                this.child(
                    section(m::issue_attachments()).child(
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
                section(m::issue_comments())
                    .when(detail.older_comments > 0, |this| {
                        let url = detail.issue.url.clone();
                        this.child(
                            div()
                                .id("issue-older-comments")
                                .text_xs()
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(|this| this.text_color(colors.foreground))
                                .child(m::issue_older_comments(detail.older_comments as usize))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    })
                    .children(
                        detail.comments.iter().map(|each| {
                            comment(each, relative_time(&each.created_at, now), colors)
                        }),
                    )
                    .when(detail.allowed.comment, |this| {
                        this.child(self.comment_box(detail, shown, colors, cx))
                    }),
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

fn comment(comment: &IssueComment, time: String, colors: &Colors) -> impl IntoElement {
    let muted = colors.muted_foreground;
    card(colors)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .px_2p5()
                .py_1p5()
                .border_b_1()
                .border_color(colors.border.opacity(0.6))
                .text_color(muted)
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.foreground)
                        .child(comment.author.clone().unwrap_or_default()),
                )
                .when(comment.internal, |this| {
                    this.child(
                        Icon::new(IconName::Lock)
                            .size_3()
                            .text_color(colors.warning),
                    )
                    .child(m::issue_internal())
                })
                .child(div().flex_1())
                .child(time),
        )
        .child(div().px_2p5().py_2().child(crate::markdown::markdown(
            SharedString::from(format!("issue-comment-{}", comment.id)),
            comment.body.clone(),
            colors,
        )))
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
            .child(self.header(detail, &shown, &colors))
            .children(banner)
            .child(
                div()
                    .id("issue-body")
                    .debug_selector(|| "issue-body".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.body(detail, &shown, &colors, cx)),
            )
    }
}
