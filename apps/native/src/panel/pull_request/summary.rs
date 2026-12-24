use super::actions::{can_comment, editable};
use super::{
    Editing, PullRequestSurface, address_prompt, card, chip, is_viewer, label_color, markdown,
    people, review_look, section_title, thread_place,
};
use crate::m;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Icon;
use gpui_kit::*;
use hoshi_core::{
    PendingComment, PullRequest, PullRequestAction, PullRequestDetail, PullRequestTask,
    ReviewState, ReviewThread, ThreadStatus,
};
use hoshi_ui::prelude::*;

impl PullRequestSurface {
    /// The small × on a chip that takes it off the pull request.
    fn remove_button(
        &self,
        id: SharedString,
        label: String,
        action: PullRequestAction,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let pending = self.pending;
        let selector = id.to_string();
        div()
            .id(id)
            .debug_selector(move || selector)
            .flex_none()
            .p_0p5()
            .mr(px(-4.))
            .rounded_full()
            .text_color(colors.muted_foreground)
            .when(pending, |button| button.opacity(0.5))
            .when(!pending, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| button.text_color(colors.foreground))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run(action.clone(), window, cx, |_, _, _| {})
                    }))
            })
            .child(Icon::new(IconName::X).size_2p5())
            .with_tooltip(label)
    }

    pub(super) fn summary(
        &self,
        pull_request: &PullRequest,
        detail: &PullRequestDetail,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let working = self
            .workspace
            .read(cx)
            .model
            .thread(&self.thread_id)
            .is_some_and(|thread| thread.status == ThreadStatus::Working);
        let editable = editable(pull_request, detail);
        let unresolved: Vec<&ReviewThread> = detail
            .review_threads
            .iter()
            .filter(|thread| !thread.resolved)
            .collect();
        let field = |icon: IconName, label: String| {
            div()
                .w(px(96.))
                .flex_none()
                .h_6()
                .flex()
                .items_center()
                .gap_1p5()
                .text_color(colors.muted_foreground)
                .child(Icon::new(icon).size_3p5())
                .child(label)
        };
        let values = || div().flex().flex_1().flex_wrap().items_center().gap_1();
        let none = || div().text_color(colors.muted_foreground).child(m::none());
        let reviewers: Vec<AnyElement> = detail
            .reviewers
            .iter()
            .enumerate()
            .map(|(index, reviewer)| {
                let (icon, color, label) = review_look(reviewer.state, colors);
                let removable = editable && reviewer.state == ReviewState::Requested;
                chip(colors)
                    .id(("reviewer-chip", index))
                    .child(Icon::new(icon).size_3().text_color(color))
                    .child(reviewer.name.clone())
                    .when(removable, |chip| {
                        chip.child(self.remove_button(
                            format!("remove-reviewer-{}", reviewer.name).into(),
                            m::remove_reviewer(&reviewer.name),
                            PullRequestAction::RemoveReviewers {
                                names: vec![reviewer.name.clone()],
                            },
                            colors,
                            cx,
                        ))
                    })
                    .with_tooltip(label)
                    .into_any_element()
            })
            .collect();
        let labels: Vec<AnyElement> = detail
            .labels
            .iter()
            .map(|label| {
                chip(colors)
                    .when_some(label_color(&label.color), |chip, color| {
                        chip.child(div().size_2().rounded_full().bg(color))
                    })
                    .child(label.name.clone())
                    .when(editable, |chip| {
                        chip.child(self.remove_button(
                            format!("remove-label-{}", label.name).into(),
                            m::remove_label(&label.name),
                            PullRequestAction::RemoveLabel {
                                name: label.name.clone(),
                            },
                            colors,
                            cx,
                        ))
                    })
                    .into_any_element()
            })
            .collect();
        let prompt = address_prompt(pull_request, &self.workspace.read(cx).logins, detail);
        let viewer = self.viewer(cx);
        let commenting = can_comment(pull_request);
        let people = people(pull_request, detail, viewer.clone());
        let threads: Vec<AnyElement> = unresolved
            .iter()
            .map(|thread| {
                self.review_thread(
                    thread,
                    &self.pending_replies(&thread.id, detail),
                    detail.supports.edit_comments && commenting,
                    viewer.as_deref(),
                    &people,
                    colors,
                    cx,
                )
            })
            .collect();
        let loose = self.loose_pending(detail, colors, cx);
        let tasks_only = prompt.as_ref().is_some_and(|prompt| prompt.tasks_only);
        let generation = self.editor_generation;
        let address_button = prompt.map(|prompt| {
            let (id, label) = if tasks_only {
                ("address-tasks", m::address_tasks())
            } else {
                ("address-comments", m::address_comments())
            };
            Button::new(id)
                .label(label)
                .size(ButtonSize::Xs)
                .disabled(working || self.sending)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.same_target(generation, cx) {
                        this.address_comments(prompt.text.clone(), cx)
                    }
                }))
        });
        let (thread_button, task_button) = if tasks_only {
            (None, address_button)
        } else {
            (address_button, None)
        };
        let tasks =
            (detail.supports.tasks && (commenting || !detail.tasks.is_empty())).then(|| {
                self.tasks(
                    &detail.tasks,
                    &detail.review_threads,
                    viewer.as_deref(),
                    commenting,
                    task_button,
                    colors,
                    cx,
                )
            });
        div()
            .flex()
            .flex_col()
            .gap_4()
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap_3()
                            .child(field(IconName::Users, m::pr_reviewers()))
                            .child(
                                values()
                                    .when(detail.reviewers.is_empty(), |values| {
                                        values.child(none())
                                    })
                                    .children(reviewers)
                                    .when(editable, |values| {
                                        values.child(self.reviewer_picker(
                                            pull_request,
                                            detail,
                                            colors,
                                            cx,
                                        ))
                                    }),
                            ),
                    )
                    .when(detail.supports.labels, |fields| {
                        fields.child(
                            div()
                                .flex()
                                .items_start()
                                .gap_3()
                                .child(field(IconName::Tag, m::pr_labels()))
                                .child(
                                    values()
                                        .when(detail.labels.is_empty(), |values| {
                                            values.child(none())
                                        })
                                        .children(labels)
                                        .when(editable, |values| {
                                            values.child(self.label_picker(detail, colors, cx))
                                        }),
                                ),
                        )
                    }),
            )
            .when(!unresolved.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(section_title(
                                    m::unresolved_comments(unresolved.len()),
                                    colors,
                                ))
                                .child(div().flex_1())
                                .children(thread_button),
                        )
                        .children(threads),
                )
            })
            .when(!loose.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section_title(
                            m::pending_comments_count(loose.len()),
                            colors,
                        ))
                        .children(loose),
                )
            })
            .children(tasks)
            .child(self.description(detail, editable, colors, cx))
            .into_any_element()
    }

    fn description(
        &self,
        detail: &PullRequestDetail,
        editable: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let editing = self.body.is_some();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(section_title(m::pr_description(), colors))
                    .when(editable && !editing, |row| {
                        row.child(div().flex_1()).child(
                            Button::new("edit-description")
                                .label(m::edit())
                                .size(ButtonSize::Xs)
                                .variant(ButtonVariant::Ghost)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.start_body(window, cx)),
                                ),
                        )
                    }),
            )
            .child(if editing {
                self.editor(Editing::Body, m::save(), true, colors, cx)
            } else if detail.body.trim().is_empty() {
                div()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(m::pr_no_description())
                    .into_any_element()
            } else {
                div()
                    .text_sm()
                    .child(markdown(
                        &format!("pr-body-{}", self.thread_id),
                        &detail.body,
                        colors,
                    ))
                    .into_any_element()
            })
    }

    /// The pull request's tasks, open and done, with a box to add one.
    #[allow(clippy::too_many_arguments)]
    fn tasks(
        &self,
        tasks: &[PullRequestTask],
        threads: &[ReviewThread],
        viewer: Option<&str>,
        commenting: bool,
        address: Option<Button>,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let done = tasks.iter().filter(|task| task.resolved).count();
        let mono = cx.theme().mono_font_family.clone();
        let pending = self.pending;
        let changeable = commenting && !pending;
        let place = |comment_id: &str| {
            threads
                .iter()
                .find(|thread| {
                    thread
                        .comments
                        .iter()
                        .any(|comment| comment.id == comment_id)
                })
                .map(|thread| (thread_place(thread), thread.path.is_some()))
        };
        let mut ordered: Vec<&PullRequestTask> = tasks.iter().collect();
        ordered.sort_by_key(|task| task.resolved);
        let rows: Vec<AnyElement> = ordered
            .into_iter()
            .enumerate()
            .map(|(index, task)| {
                let id = task.id.clone();
                let resolved = task.resolved;
                let changeable = changeable && !id.is_empty();
                let key = if id.is_empty() {
                    format!("new-{index}")
                } else {
                    id.clone()
                };
                let group = SharedString::from(format!("task-row-{key}"));
                let toggle = id.clone();
                let check = div()
                    .id(SharedString::from(format!("task-toggle-{key}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("task-toggle-{id}")
                    })
                    .flex_none()
                    .mt(px(1.))
                    .size(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .map(|check| {
                        if resolved {
                            check
                                .bg(colors.status_done)
                                .border_color(colors.status_done)
                                .text_color(colors.background)
                                .child(Icon::new(IconName::Check).size_2p5())
                        } else {
                            check.border_color(colors.muted_foreground)
                        }
                    })
                    .when(changeable, |check| {
                        check
                            .cursor_pointer()
                            .hover(|check| check.border_color(colors.foreground))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let action = PullRequestAction::SetTaskResolved {
                                    task_id: toggle.clone(),
                                    resolved: !resolved,
                                };
                                this.run(action, window, cx, |_, _, _| {})
                            }))
                    });
                let check = if changeable {
                    check
                        .with_tooltip(if resolved {
                            m::reopen_task()
                        } else {
                            m::resolve_task()
                        })
                        .into_any_element()
                } else {
                    check.into_any_element()
                };
                let place = task.comment_id.as_deref().and_then(place);
                let meta = (task.author.is_some() || place.is_some()).then(|| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .mt_0p5()
                        .text_color(colors.muted_foreground)
                        .children(task.author.clone())
                        .when_some(place, |meta, (place, on_code)| {
                            meta.when(task.author.is_some(), |meta| meta.child("·"))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .when(on_code, |place| place.font_family(mono.clone()))
                                        .child(place),
                                )
                        })
                });
                let own = is_viewer(task.author.as_deref(), viewer);
                let delete = (commenting && own && !id.is_empty()).then(|| {
                    let action = PullRequestAction::DeleteTask {
                        task_id: id.clone(),
                    };
                    let selector = format!("delete-task-{id}");
                    div()
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector)
                        .flex_none()
                        .p_0p5()
                        .rounded(px(4.))
                        .opacity(0.)
                        .group_hover(group.clone(), |button| button.opacity(1.))
                        .text_color(colors.muted_foreground)
                        .when(!pending, |button| {
                            button
                                .cursor_pointer()
                                .hover(|button| button.text_color(colors.foreground))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.run(action.clone(), window, cx, |_, _, _| {})
                                }))
                        })
                        .child(Icon::new(IconName::Trash).size_3())
                        .with_tooltip(m::delete_task())
                });
                div()
                    .group(group.clone())
                    .flex()
                    .items_start()
                    .gap_2p5()
                    .px_2p5()
                    .py_2()
                    .when(index > 0, |row| {
                        row.border_t_1().border_color(colors.border.opacity(0.6))
                    })
                    .hover(|row| row.bg(colors.muted.opacity(0.4)))
                    .child(check)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .when(resolved, |body| {
                                        body.text_color(colors.muted_foreground).line_through()
                                    })
                                    .child(task.body.clone()),
                            )
                            .children(meta),
                    )
                    .children(delete)
                    .into_any_element()
            })
            .collect();
        let adding = self.task.is_some();
        let empty = tasks.is_empty() && !adding;
        let bottom = if adding {
            Some(
                div()
                    .px_2p5()
                    .py_2()
                    .when(!tasks.is_empty(), |row| {
                        row.border_t_1().border_color(colors.border.opacity(0.6))
                    })
                    .child(self.editor(Editing::Task, m::add_task(), true, colors, cx))
                    .into_any_element(),
            )
        } else if commenting {
            Some(
                div()
                    .id("add-task")
                    .debug_selector(|| "add-task".into())
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1p5()
                    .border_t_1()
                    .border_color(colors.border.opacity(0.6))
                    .text_color(colors.muted_foreground)
                    .cursor_pointer()
                    .hover(|row| {
                        row.text_color(colors.foreground)
                            .bg(colors.muted.opacity(0.4))
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.start_task(window, cx)))
                    .child(Icon::new(IconName::Plus).size_3())
                    .child(m::add_task())
                    .into_any_element(),
            )
        } else {
            None
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(section_title(m::pr_tasks(), colors))
                    .when(!tasks.is_empty(), |row| {
                        row.child(
                            div()
                                .text_color(colors.muted_foreground)
                                .child(m::done_of_total(done, tasks.len())),
                        )
                    })
                    .child(div().flex_1())
                    .children(address),
            )
            .map(|section| {
                if empty {
                    section.child(self.no_tasks(colors, cx))
                } else {
                    section.child(
                        card(colors)
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .children(rows)
                            .children(bottom),
                    )
                }
            })
            .into_any_element()
    }

    /// A pull request without tasks: a dashed box that starts the first one.
    fn no_tasks(&self, colors: &Colors, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("no-tasks")
            .debug_selector(|| "no-tasks".into())
            .flex()
            .items_center()
            .gap_2()
            .px_2p5()
            .py_2()
            .rounded(px(6.))
            .border_1()
            .border_dashed()
            .border_color(colors.border)
            .text_color(colors.muted_foreground)
            .cursor_pointer()
            .hover(|row| row.bg(colors.muted))
            .on_click(cx.listener(|this, _, window, cx| this.start_task(window, cx)))
            .child(
                div()
                    .flex_none()
                    .size(px(13.))
                    .rounded(px(3.))
                    .border_1()
                    .border_color(colors.muted_foreground),
            )
            .child(div().flex_1().child(m::no_tasks()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(colors.foreground)
                    .child(Icon::new(IconName::Plus).size_3())
                    .child(m::add_task()),
            )
            .into_any_element()
    }

    /// The ⋯ on the signed-in account's own comment: edit or delete it.
    pub(super) fn comment_menu(&self, id: &str, body: &str, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.weak_entity();
        let generation = self.editor_generation;
        let (id, body) = (id.to_owned(), body.to_owned());
        let pending = self.pending;
        Popover::new(SharedString::from(format!("comment-menu-{id}")))
            .align(Align::End)
            .w(px(144.))
            .trigger({
                let id = id.clone();
                move |open| {
                    use gpui_kit::component::Selectable as _;
                    Button::new(SharedString::from(format!("comment-actions-{id}")))
                        .icon(IconName::Ellipsis)
                        .size(ButtonSize::IconXs)
                        .variant(ButtonVariant::Ghost)
                        .selected(open)
                        .tooltip(Tooltip::new(m::comment_actions()))
                }
            })
            .menu(move |menu, _, _| {
                let (edit, delete) = (this.clone(), this.clone());
                let (edit_id, delete_id, body) = (id.clone(), id.clone(), body.clone());
                menu.item(
                    MenuOption::new("comment-edit", m::edit())
                        .disabled(pending)
                        .on_select(move |window, cx| {
                            let (id, body) = (edit_id.clone(), body.clone());
                            edit.update(cx, |this, cx| {
                                if this.same_target(generation, cx) {
                                    this.start_edit_comment(id, &body, window, cx)
                                }
                            })
                            .ok();
                        }),
                )
                .item(
                    MenuOption::new("comment-delete", m::delete())
                        .disabled(pending)
                        .destructive()
                        .on_select(move |window, cx| {
                            let id = delete_id.clone();
                            delete
                                .update(cx, |this, cx| {
                                    if this.same_target(generation, cx) {
                                        this.delete_comment(id, window, cx)
                                    }
                                })
                                .ok();
                        }),
                )
            })
            .into_any_element()
    }

    /// A review thread as a conversation: who said what and when, one under the other, and
    /// a box to answer under it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn review_thread(
        &self,
        thread: &ReviewThread,
        pending_replies: &[(usize, PendingComment)],
        edits: bool,
        viewer: Option<&str>,
        people: &[String],
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let on_code = thread.path.is_some();
        let place = thread_place(thread);
        let id = thread.id.clone();
        let now = chrono::Utc::now();
        let last = thread.comments.len().saturating_sub(1);
        let messages = thread.comments.iter().enumerate().map(|(index, comment)| {
            let editing = self.edits.contains_key(&comment.id);
            let group = SharedString::from(format!("pr-comment-{}-{index}", thread.id));
            let own =
                edits && !comment.id.is_empty() && is_viewer(comment.author.as_deref(), viewer);
            let source = if comment.source.is_empty() {
                &comment.body
            } else {
                &comment.source
            };
            let menu = (own && !editing).then(|| {
                let selector = format!("comment-actions-{}", comment.id);
                div()
                    .debug_selector(move || selector)
                    .opacity(0.)
                    .group_hover(group.clone(), |menu| menu.opacity(1.))
                    .child(self.comment_menu(&comment.id, source, cx))
            });
            let author = comment.author.clone().unwrap_or_default();
            let mine = is_viewer(comment.author.as_deref(), viewer);
            let body = if editing {
                self.editor(
                    Editing::EditComment(comment.id.clone()),
                    m::save(),
                    true,
                    colors,
                    cx,
                )
            } else {
                crate::markdown::comment_markdown(
                    SharedString::from(format!("pr-comment-{}-{index}", thread.id)),
                    &comment.body,
                    people.iter().cloned(),
                    colors,
                )
                .into_any_element()
            };
            div()
                .group(group.clone())
                .relative()
                .flex()
                .gap_2p5()
                .when(index < last, |message| message.pb_3())
                .when(index < last, |message| {
                    message.child(
                        div()
                            .absolute()
                            .left(px(10.5))
                            .top(px(26.))
                            .bottom(px(2.))
                            .w(px(1.))
                            .bg(colors.border),
                    )
                })
                .child(avatar(&author, mine, colors))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .h_5()
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(author))
                                .when(!comment.created_at.is_empty(), |header| {
                                    header.child(div().text_color(colors.muted_foreground).child(
                                        crate::sections::relative_time(&comment.created_at, now),
                                    ))
                                })
                                .child(div().flex_1())
                                .children(menu),
                        )
                        .child(body),
                )
                .into_any_element()
        });
        let messages: Vec<AnyElement> = messages.collect();
        let pending_replies: Vec<AnyElement> = pending_replies
            .iter()
            .map(|(index, comment)| {
                div()
                    .px_2p5()
                    .pb_2()
                    .child(self.pending_comment(*index, comment, colors, cx))
                    .into_any_element()
            })
            .collect();
        let footer = if self.replies.contains_key(&id) {
            self.editor(Editing::Reply(id), m::reply(), true, colors, cx)
        } else {
            let (reply, resolve) = (id.clone(), id.clone());
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id(SharedString::from(format!("reply-{id}")))
                        .debug_selector({
                            let id = id.clone();
                            move || format!("reply-{id}")
                        })
                        .flex_1()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.background.opacity(0.6))
                        .text_color(colors.muted_foreground)
                        .cursor_text()
                        .hover(|input| input.border_color(colors.ring.opacity(0.6)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_reply(reply.clone(), window, cx)
                        }))
                        .child(m::reply_to_thread()),
                )
                .child(
                    Button::new(SharedString::from(format!("resolve-{id}")))
                        .label(m::resolve())
                        .size(ButtonSize::Xs)
                        .variant(ButtonVariant::Outline)
                        .disabled(self.pending)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let action = PullRequestAction::SetThreadResolved {
                                thread_id: resolve.clone(),
                                resolved: true,
                            };
                            this.run(action, window, cx, |_, _, _| {})
                        })),
                )
                .into_any_element()
        };
        card(colors)
            .child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .border_b_1()
                    .border_color(colors.border.opacity(0.6))
                    .when(on_code, |header| header.font_family(mono))
                    .text_color(colors.muted_foreground)
                    .child(place),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .px_2p5()
                    .pt_2p5()
                    .pb_2()
                    .children(messages),
            )
            .children(pending_replies)
            .child(
                div()
                    .px_2p5()
                    .py_2()
                    .border_t_1()
                    .border_color(colors.border.opacity(0.6))
                    .child(footer),
            )
            .into_any_element()
    }
}

/// A person's initials in a circle; the signed-in account's in its own color.
fn avatar(name: &str, mine: bool, colors: &Colors) -> AnyElement {
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    let (background, foreground) = if mine {
        (colors.primary, colors.primary_foreground)
    } else {
        (colors.secondary, colors.secondary_foreground)
    };
    div()
        .flex_none()
        .size(px(22.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(background)
        .text_color(foreground)
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .child(initials)
        .into_any_element()
}
