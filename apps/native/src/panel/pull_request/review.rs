use super::super::changes::{ChangedFiles, Found, Remark};
use super::actions::can_comment;
use super::{Editing, LineDraft, PullRequestSurface, card, is_viewer, people};
use crate::m;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;
use hoshi_core::{
    DiffPlace, DiffSide, MessageAuthor, PendingComment, PullRequest, PullRequestAction,
    PullRequestDetail, ReviewVerdict,
};
use hoshi_ui::prelude::*;

/// What shows under the diff's lines: open threads, then pending comments that answer none
/// of them, then the boxes being written.
fn placed<'a>(
    detail: &PullRequestDetail,
    writing: impl Iterator<Item = &'a DiffPlace>,
) -> Vec<(DiffPlace, Remark)> {
    let at = |path: &Option<String>, line: Option<u32>, side| {
        Some(DiffPlace {
            path: path.clone()?,
            line: line.unwrap_or_default(),
            side,
        })
    };
    let threads = detail
        .review_threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| !thread.resolved)
        .filter_map(|(index, thread)| {
            let place = at(&thread.path, thread.line, thread.side)?;
            Some((place, Remark::Thread(index)))
        });
    let pending = detail
        .pending_comments
        .iter()
        .enumerate()
        .filter(|(_, comment)| !answers_open_thread(comment, detail))
        .filter_map(|(index, comment)| {
            let place = at(&comment.path, comment.line, comment.side)?;
            Some((place, Remark::Pending(index)))
        });
    let mut writing: Vec<&DiffPlace> = writing.collect();
    writing.sort_by_key(|place| (&place.path, place.line, place.side == DiffSide::New));
    threads
        .chain(pending)
        .chain(
            writing
                .into_iter()
                .map(|place| (place.clone(), Remark::Editor)),
        )
        .collect()
}

fn answers_open_thread(comment: &PendingComment, detail: &PullRequestDetail) -> bool {
    detail
        .review_threads
        .iter()
        .any(|thread| !thread.resolved && comment.thread_id.as_ref() == Some(&thread.id))
}

/// Whether the account can approve or ask for changes with its review: GitHub refuses it to
/// the author, Bitbucket doesn't.
fn can_vote(pull_request: &PullRequest, detail: &PullRequestDetail, viewer: Option<&str>) -> bool {
    detail.supports.votes || !is_viewer(pull_request.author.as_deref(), viewer)
}

impl PullRequestSurface {
    fn shown_detail<'a>(&self, cx: &'a App) -> Option<&'a PullRequestDetail> {
        self.workspace
            .read(cx)
            .pull_request_details
            .get(&self.thread_id)?
            .as_ref()
    }

    pub(super) fn can_comment(&self, cx: &App) -> bool {
        self.workspace
            .read(cx)
            .pull_requests
            .get(&self.thread_id)
            .is_some_and(can_comment)
    }

    /// Whether the forge takes a comment outside the review now.
    pub(super) fn comments_at_once(&self, cx: &App) -> bool {
        self.shown_detail(cx).is_none_or(|detail| {
            detail.supports.comments_beside_review || detail.pending_comments.is_empty()
        })
    }

    pub(super) fn place_remarks(&self, cx: &mut Context<Self>) {
        let Some(code) = self.code.clone() else {
            return;
        };
        let placed = self
            .shown_detail(cx)
            .map(|detail| placed(detail, self.lines.keys()));
        let commenting = placed.is_some() && self.can_comment(cx);
        code.update(cx, |code, cx| {
            code.place(placed.unwrap_or_default(), commenting, cx)
        });
    }

    pub(in crate::panel) fn start_line(
        &mut self,
        place: DiffPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.lines.contains_key(&place) {
            let adrift = self
                .lines
                .iter()
                .find(|(_, draft)| draft.adrift)
                .map(|(place, _)| place.clone());
            let text = match adrift.and_then(|place| self.lines.remove(&place)) {
                Some(draft) => draft.text,
                None => self.new_text_box("", Some(m::write_comment), (3, 8), window, cx),
            };
            let code = self.code.as_ref();
            let draft = LineDraft {
                text,
                code: code.and_then(|code| code.read(cx).quote(&place)),
                adrift: false,
                held: code.is_some_and(|code| !code.read(cx).is_current(&place.path)),
            };
            self.lines.insert(place.clone(), draft);
            self.place_remarks(cx);
        }
        if let Some(draft) = self.lines.get(&place) {
            draft
                .text
                .state
                .update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    /// Keeps the comments being written on lines from going out until the diff is read again.
    pub(super) fn hold_lines(&mut self, cx: &mut Context<Self>) {
        for draft in self.lines.values_mut() {
            draft.held = true;
        }
        cx.notify();
    }

    /// Leaves the comments being written on files that are no longer in the diff to be moved
    /// to another line.
    pub(super) fn let_go_of_lines(&mut self, code: &Entity<ChangedFiles>, cx: &mut Context<Self>) {
        for (place, draft) in &mut self.lines {
            if !code.read(cx).has(&place.path) {
                draft.adrift = true;
                draft.held = false;
            }
        }
        cx.notify();
    }

    /// Keeps the comments being written on `path` with their code, now that its diff was read
    /// again. A diff that is already outdated says nothing of where that code is.
    pub(super) fn follow_lines(
        &mut self,
        code: &Entity<ChangedFiles>,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        if !code.read(cx).is_current(path) {
            for (place, draft) in &mut self.lines {
                draft.held |= place.path == path;
            }
            cx.notify();
            return;
        }
        let mut written: Vec<(DiffPlace, LineDraft, Found)> = self
            .lines
            .extract_if(|place, _| place.path == path)
            .map(|(place, draft)| {
                let found = match &draft.code {
                    Some(quoted) => code.read(cx).find(&place, quoted),
                    None => Found::Unread,
                };
                (place, draft, found)
            })
            .collect();
        // Those with a line of their own take it before the rest is put about where it was.
        written.sort_by_key(|(place, _, found)| (!matches!(found, Found::At(_)), place.line));
        let mut moved = false;
        for (place, mut draft, found) in written {
            let (mut to, adrift) = match found {
                Found::At(to) if !self.lines.contains_key(&to) => (to, false),
                Found::Unread => (place.clone(), draft.adrift),
                Found::At(_) | Found::Gone => (place.clone(), true),
            };
            moved |= to != place || adrift != draft.adrift || draft.held;
            draft.adrift = adrift;
            draft.held = false;
            if !adrift && let Some(code) = code.read(cx).quote(&to) {
                draft.code = Some(code);
            }
            // One adrift only shows about where it was, never over another.
            while self.lines.contains_key(&to) {
                to.line += 1;
            }
            self.lines.insert(to, draft);
        }
        if moved {
            self.place_remarks(cx);
            cx.notify();
        }
    }

    /// What shows under a line of the diff.
    pub(super) fn remark(
        &mut self,
        place: &DiffPlace,
        remark: &Remark,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.hoshi().clone();
        let nothing = || div().into_any_element();
        let Some(pull_request) = self.pull_request(cx) else {
            return nothing();
        };
        let Some(detail) = self.shown_detail(cx) else {
            return nothing();
        };
        match remark {
            Remark::Editor => self.line_editor(place.clone(), &colors, cx),
            Remark::Pending(index) => match detail.pending_comments.get(*index).cloned() {
                Some(comment) => card(&colors)
                    .p_2p5()
                    .child(self.pending_comment(*index, &comment, &colors, cx))
                    .into_any_element(),
                None => nothing(),
            },
            Remark::Thread(index) => {
                let Some(thread) = detail.review_threads.get(*index).cloned() else {
                    return nothing();
                };
                let viewer = self.viewer(cx);
                let people = people(&pull_request, detail, viewer.clone());
                let edits = detail.supports.edit_comments && can_comment(&pull_request);
                let pending = self.pending_replies(&thread.id, detail);
                self.review_thread(
                    &thread,
                    &pending,
                    edits,
                    viewer.as_deref(),
                    &people,
                    &colors,
                    cx,
                )
            }
        }
    }

    /// The pending replies to a thread, with their places in the detail's list.
    pub(super) fn pending_replies(
        &self,
        thread_id: &str,
        detail: &PullRequestDetail,
    ) -> Vec<(usize, PendingComment)> {
        detail
            .pending_comments
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, comment)| comment.thread_id.as_deref() == Some(thread_id))
            .collect()
    }

    /// A comment only the viewer sees until the review is sent.
    pub(super) fn pending_comment(
        &self,
        index: usize,
        comment: &PendingComment,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let editing = self.edits.contains_key(&comment.id);
        let known = !comment.id.is_empty();
        let menu = (known && !editing).then(|| self.comment_menu(&comment.id, &comment.body, cx));
        let body = if editing {
            let editing = Editing::EditComment(comment.id.clone());
            self.editor(editing, m::save(), true, colors, cx)
        } else {
            crate::markdown::comment_markdown(
                SharedString::from(format!("pr-pending-{index}")),
                &comment.body,
                std::iter::empty(),
                colors,
            )
            .into_any_element()
        };
        div()
            .debug_selector(move || format!("pending-comment-{index}"))
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .h_5()
                    .child(
                        div()
                            .px_1p5()
                            .rounded_full()
                            .bg(colors.status_waiting.opacity(0.15))
                            .text_color(colors.status_waiting)
                            .child(m::pending_comment()),
                    )
                    .child(div().flex_1())
                    .children(menu),
            )
            .child(body)
            .into_any_element()
    }

    pub(super) fn draft_button(
        &self,
        editing: Editing,
        secondary: bool,
        empty: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(SharedString::from(format!("{}-draft", editing.key())))
            .label(m::add_to_review())
            .size(ButtonSize::Xs)
            .when(secondary, |button| button.variant(ButtonVariant::Outline))
            .disabled(self.pending || empty)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.send_text(editing.clone(), true, window, cx)
            }))
    }

    /// The box under a line: to the agent, to the review, or on the pull request at once.
    fn line_editor(&self, place: DiffPlace, colors: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let editing = Editing::Line(place.clone());
        let key = editing.key();
        let adrift = self.is_adrift(&editing);
        let empty = self.is_blank(&editing, cx) || !self.is_in_place(&editing);
        let at_once = self.comments_at_once(cx);
        let boxed = self.boxed(&editing, colors);
        let (cancel, comment) = (editing.clone(), editing.clone());
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(boxed)
            .when(adrift, |editor| {
                editor.child(
                    div()
                        .debug_selector(|| "line-adrift".into())
                        .text_xs()
                        .text_color(colors.warning)
                        .child(m::line_changed()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new(SharedString::from(format!("{key}-agent")))
                            .label(m::send_to_agent())
                            .size(ButtonSize::Xs)
                            .variant(ButtonVariant::Ghost)
                            .disabled(self.sending || self.pending || empty)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ask_agent_about(place.clone(), cx)
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("{key}-cancel")))
                            .label(m::cancel())
                            .size(ButtonSize::Xs)
                            .variant(ButtonVariant::Ghost)
                            .disabled(self.pending)
                            .on_click(cx.listener(move |this, _, _, cx| this.cancel(&cancel, cx))),
                    )
                    .child(self.draft_button(editing, at_once, empty, cx))
                    .when(at_once, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("{key}-save")))
                                .label(m::comment())
                                .size(ButtonSize::Xs)
                                .disabled(self.pending || empty)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.send_text(comment.clone(), false, window, cx)
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Sends what is written about a line to the thread's agent instead of the forge.
    pub(in crate::panel) fn ask_agent_about(&mut self, place: DiffPlace, cx: &mut Context<Self>) {
        let editing = Editing::Line(place.clone());
        let Some(state) = self.text_box(&editing).cloned() else {
            return;
        };
        let text = state.read(cx).value().trim().to_owned();
        if text.is_empty() || !self.is_in_place(&editing) {
            return;
        }
        let at = format!("{}:{}", place.path, place.line);
        let prompt = match place.side {
            DiffSide::New => m::line_to_agent(at, text),
            DiffSide::Old => m::removed_line_to_agent(at, text),
        };
        self.tell_agent(prompt, MessageAuthor::User, cx, move |this, cx| {
            if let Some(editing) = this.now_at(editing, &state) {
                this.cancel(&editing, cx);
            }
        });
    }

    pub(in crate::panel) fn submit_review(
        &mut self,
        verdict: ReviewVerdict,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = self
            .text_box(&Editing::Review)
            .map(|state| state.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        let action = PullRequestAction::SubmitReview { verdict, body };
        self.run(action, window, cx, |this, _, cx| {
            this.cancel(&Editing::Review, cx)
        });
    }

    pub(in crate::panel) fn discard_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.shown_detail(cx) else {
            return;
        };
        let comments: Vec<String> = detail
            .pending_comments
            .iter()
            .map(|comment| comment.id.clone())
            .collect();
        let count = comments.len();
        let request = ConfirmRequest::new(m::discard_review(), m::discard())
            .description(m::discard_review_confirm(count))
            .cancel_label(m::cancel())
            .destructive()
            .icon(IconName::Trash);
        let action = PullRequestAction::DiscardReview { comments };
        self.confirm_then(request, action, window, cx);
    }

    /// Ends the review: under every tab while comments wait in it.
    pub(super) fn review_bar(
        &self,
        pull_request: &PullRequest,
        detail: &PullRequestDetail,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = detail.pending_comments.len();
        let votes = can_vote(pull_request, detail, self.viewer(cx).as_deref());
        let button = |id: &'static str, label: String, variant: ButtonVariant| {
            Button::new(id)
                .label(label)
                .size(ButtonSize::Xs)
                .variant(variant)
                .disabled(self.pending)
        };
        let submit = |verdict| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| {
                this.submit_review(verdict, window, cx)
            })
        };
        let verdicts = [
            ("review-request-changes", ReviewVerdict::RequestChanges),
            ("review-approve", ReviewVerdict::Approve),
        ];
        let voting: Vec<Button> = verdicts
            .into_iter()
            .filter(|_| votes)
            .map(|(id, verdict)| {
                let label = match verdict {
                    ReviewVerdict::RequestChanges => m::request_changes(),
                    _ => m::approve(),
                };
                button(id, label, ButtonVariant::Outline).on_click(submit(verdict))
            })
            .collect();
        let send = button("review-submit", m::send_review(), ButtonVariant::default())
            .on_click(submit(ReviewVerdict::Comment));
        // One just written has no id until the forge is read again.
        let unknown = detail
            .pending_comments
            .iter()
            .any(|comment| comment.id.is_empty());
        let discard = button("review-discard", m::discard(), ButtonVariant::Ghost)
            .disabled(self.pending || unknown)
            .on_click(cx.listener(|this, _, window, cx| this.discard_review(window, cx)));
        div()
            .debug_selector(|| "review-bar".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap_1p5()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(colors.border)
            .text_xs()
            .child(
                div()
                    .font_family(cx.theme().font_family.clone())
                    .text_color(colors.muted_foreground)
                    .child(m::pending_comments_count(count)),
            )
            .child(self.boxed(&Editing::Review, colors))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(discard)
                    .child(div().flex_1())
                    .children(voting)
                    .child(send),
            )
            .into_any_element()
    }

    /// Pending comments with no line and no open thread to show them under, for the summary.
    pub(super) fn loose_pending(
        &self,
        detail: &PullRequestDetail,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        detail
            .pending_comments
            .iter()
            .enumerate()
            .filter(|(_, comment)| !answers_open_thread(comment, detail))
            .map(|(index, comment)| {
                let place = comment.path.as_ref().map(|path| match comment.line {
                    Some(line) => format!("{path}:{line}"),
                    None => path.clone(),
                });
                card(colors)
                    .p_2p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when_some(place, |card, place| {
                        card.child(
                            div()
                                .truncate()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(colors.muted_foreground)
                                .child(place),
                        )
                    })
                    .child(self.pending_comment(index, comment, colors, cx))
                    .into_any_element()
            })
            .collect()
    }
}
