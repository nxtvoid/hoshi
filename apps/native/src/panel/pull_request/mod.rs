mod actions;
mod header;
mod pickers;
mod review;
mod summary;
mod timeline;

use super::changes::{ChangedFiles, DiffEvent, Files, Quoted, Remarks, Source, totals};
use super::panel_message;
use crate::composer::command_error_message;
use crate::m;
use crate::state::Workspace;
pub use actions::PullRequestForge;
use actions::forge_error_message;
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;
use hoshi_core::{
    ChecksState, DiffPlace, PullRequest, PullRequestAction, PullRequestCheck, PullRequestDetail,
    PullRequestState, PullRequestTask, ReviewState, ReviewThread, TimelineItem,
};
use hoshi_ui::prelude::*;
use pickers::{LabelPicker, ReviewerPicker};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Summary,
    Timeline,
    Code,
}

const TABS: [Tab; 3] = [Tab::Summary, Tab::Timeline, Tab::Code];

impl Tab {
    fn label(self) -> String {
        match self {
            Self::Summary => m::pr_tab_summary(),
            Self::Timeline => m::pr_tab_timeline(),
            Self::Code => m::pr_tab_code(),
        }
    }
}

/// A text box being written in the surface.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Editing {
    Title,
    Body,
    /// A reply to the review thread of that id.
    Reply(String),
    Comment,
    /// A new task.
    Task,
    /// The signed-in account's comment of that id, rewritten.
    EditComment(String),
    /// A new comment on a line of the diff.
    Line(DiffPlace),
    /// What a review says as a whole.
    Review,
}

impl Editing {
    fn key(&self) -> String {
        match self {
            Self::Title => "title".into(),
            Self::Body => "body".into(),
            Self::Reply(id) => format!("reply-{id}"),
            Self::Comment => "comment".into(),
            Self::Task => "task".into(),
            Self::EditComment(id) => format!("edit-comment-{id}"),
            Self::Line(place) => format!("line-{}:{:?}:{}", place.path, place.side, place.line),
            Self::Review => "review".into(),
        }
    }
}

/// A multi-line box whose buttons follow what it holds.
struct TextBox {
    state: Entity<TextareaState>,
    _changes: Subscription,
}

/// A comment being written on a line of the diff.
struct LineDraft {
    text: TextBox,
    /// The code it is about, to find it again once the diff changes.
    code: Option<Quoted>,
    /// That code is gone, so it can't be sent until it is moved to another line.
    adrift: bool,
    /// The diff is being read again, so the line may be another one by now.
    held: bool,
}

/// What changes when the forge's pull request changes, so the detail is read again.
pub fn version(pull_request: &PullRequest) -> String {
    format!(
        "{}|{}|{:?}|{:?}|{}|{}",
        pull_request.number,
        pull_request.updated_at,
        pull_request.state,
        pull_request.checks,
        pull_request.unresolved_comments,
        pull_request.open_tasks
    )
}

pub fn state_look(state: PullRequestState, colors: &Colors) -> (IconName, Hsla, String) {
    match state {
        PullRequestState::Open => (IconName::GitPullRequest, colors.pr_open, m::pr_state_open()),
        PullRequestState::Draft => (
            IconName::GitPullRequestDraft,
            colors.muted_foreground,
            m::pr_state_draft(),
        ),
        PullRequestState::Merged => (IconName::GitMerge, colors.pr_merged, m::pr_state_merged()),
        PullRequestState::Closed => (
            IconName::GitPullRequestClosed,
            colors.status_error,
            m::pr_state_closed(),
        ),
    }
}

pub fn check_look(state: ChecksState, colors: &Colors) -> (IconName, Hsla) {
    match state {
        ChecksState::Passing => (IconName::CircleCheck, colors.pr_open),
        ChecksState::Failing => (IconName::CircleX, colors.status_error),
        ChecksState::Pending => (IconName::Clock, colors.status_waiting),
    }
}

fn review_look(state: ReviewState, colors: &Colors) -> (IconName, Hsla, String) {
    match state {
        ReviewState::Requested => (
            IconName::Clock,
            colors.muted_foreground,
            m::review_requested(),
        ),
        ReviewState::Approved => (IconName::CircleCheck, colors.pr_open, m::review_approved()),
        ReviewState::ChangesRequested => (
            IconName::CircleX,
            colors.warning,
            m::review_changes_requested(),
        ),
        ReviewState::Commented => (
            IconName::MessageSquare,
            colors.muted_foreground,
            m::review_commented(),
        ),
        ReviewState::Dismissed => (
            IconName::MessageSquare,
            colors.muted_foreground,
            m::review_dismissed(),
        ),
    }
}

/// The overall state of the checks and how it reads: the failing ones first, then the
/// running ones.
pub fn checks_summary(checks: &[PullRequestCheck]) -> Option<(ChecksState, String)> {
    if checks.is_empty() {
        return None;
    }
    let count = |state| checks.iter().filter(|check| check.state == state).count();
    let (failing, pending) = (count(ChecksState::Failing), count(ChecksState::Pending));
    Some(if failing > 0 {
        (ChecksState::Failing, m::checks_failing_count(failing))
    } else if pending > 0 {
        (ChecksState::Pending, m::checks_pending_count(pending))
    } else if checks.iter().all(|check| check.skipped) {
        (ChecksState::Passing, m::checks_all_skipped())
    } else {
        (ChecksState::Passing, m::checks_all_passed())
    })
}

/// Where a review thread is: its file and line, or the whole pull request.
pub fn thread_place(thread: &ReviewThread) -> String {
    match (&thread.path, thread.line) {
        (Some(path), Some(line)) => format!("{path}:{line}"),
        (Some(path), None) => path.clone(),
        (None, _) => m::pr_general_comment(),
    }
}

fn format_review_threads(threads: &[ReviewThread], author: Option<&str>) -> String {
    threads
        .iter()
        .filter(|thread| {
            !thread.resolved
                && thread
                    .comments
                    .last()
                    .is_some_and(|last| !is_viewer(last.author.as_deref(), author))
        })
        .map(|thread| {
            let mut lines = vec![format!("- {}", thread_place(thread))];
            lines.extend(thread.comments.iter().map(|comment| {
                let body = comment.body.trim().replace('\n', "\n    ");
                format!("  - {}: {body}", comment.author.as_deref().unwrap_or("?"))
            }));
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The open tasks as plain text for the agent.
pub fn format_tasks(tasks: &[PullRequestTask]) -> String {
    tasks
        .iter()
        .filter(|task| !task.resolved && !task.body.trim().is_empty())
        .map(|task| format!("- {}", task.body.trim().replace('\n', "\n  ")))
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct AddressPrompt {
    pub text: String,
    pub tasks_only: bool,
}

pub fn address_prompt(
    pull_request: &PullRequest,
    logins: &crate::sections::Logins,
    detail: &PullRequestDetail,
) -> Option<AddressPrompt> {
    if crate::sections::is_others(pull_request, logins) {
        return None;
    }
    let threads = format_review_threads(&detail.review_threads, pull_request.author.as_deref());
    let tasks_only = threads.is_empty();
    let text = format_address_prompt(pull_request.number, threads, &detail.tasks)?;
    Some(AddressPrompt { text, tasks_only })
}

fn format_address_prompt(
    number: u32,
    threads: String,
    tasks: &[PullRequestTask],
) -> Option<String> {
    let tasks = format_tasks(tasks);
    match (threads.is_empty(), tasks.is_empty()) {
        (true, true) => None,
        (false, true) => Some(m::address_comments_prompt(threads, number)),
        (true, false) => Some(m::address_tasks_prompt(number, tasks)),
        (false, false) => Some(format!(
            "{}\n\n{}",
            m::address_comments_prompt(threads, number),
            m::open_tasks_prompt(tasks)
        )),
    }
}

/// Whether `author` is the account hoshi reads the forge with.
pub fn is_viewer(author: Option<&str>, viewer: Option<&str>) -> bool {
    matches!((author, viewer), (Some(author), Some(viewer)) if author.eq_ignore_ascii_case(viewer))
}

/// A label's color as the forge stores it: hex without `#`.
fn label_color(hex: &str) -> Option<Hsla> {
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()?;
    (hex.trim_start_matches('#').len() == 6).then(|| rgb(value).into())
}

/// Who a comment on the pull request can mention by name: whoever wrote, voted or was
/// named on it, its author and the viewer.
fn people(
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
    viewer: Option<String>,
) -> Vec<String> {
    let said = detail.timeline.iter().flat_map(|item| match item {
        TimelineItem::Comment {
            author, mentions, ..
        } => author.iter().chain(mentions).cloned().collect(),
        TimelineItem::Review { author, .. } => author.iter().cloned().collect(),
        TimelineItem::Commit { .. } => Vec::new(),
    });
    detail
        .review_threads
        .iter()
        .flat_map(|thread| &thread.comments)
        .flat_map(|comment| comment.author.iter().chain(&comment.mentions).cloned())
        .chain(said)
        .chain(detail.votes().map(|vote| vote.name.clone()))
        .chain(pull_request.author.clone())
        .chain(viewer)
        .collect()
}

/// Markdown as typed, without the blank lines around it; a first line's indent is kept.
fn markdown_sent(text: &str) -> String {
    let start = text
        .find(|c: char| !c.is_whitespace())
        .map_or(0, |at| text[..at].rfind('\n').map_or(0, |line| line + 1));
    text[start..].trim_end().to_owned()
}

/// What a change that shows at once switches; asking for it again while the same ask is
/// on its way is the same click twice.
fn subject(action: &PullRequestAction) -> Option<String> {
    Some(match action {
        PullRequestAction::SetThreadResolved { thread_id, .. } => format!("thread {thread_id}"),
        PullRequestAction::DeleteComment { comment_id } => format!("comment {comment_id}"),
        PullRequestAction::SetTaskResolved { task_id, .. }
        | PullRequestAction::DeleteTask { task_id } => format!("task {task_id}"),
        PullRequestAction::SetApproved { .. } | PullRequestAction::SetChangesRequested { .. } => {
            "vote".to_owned()
        }
        PullRequestAction::RemoveReviewers { names } => format!("reviewers {}", names.join(",")),
        PullRequestAction::RemoveLabel { name } => format!("label {name}"),
        _ => return None,
    })
}

/// Changes that show at once still on their way to the forge, oldest first.
#[derive(Default)]
struct InFlight {
    asks: Vec<(u64, PullRequestAction)>,
    last: u64,
}

impl InFlight {
    /// Keeps `action` until [`done`](Self::done) with the returned ask; `None` when the
    /// latest ask on its subject is this same one.
    fn ask(&mut self, action: &PullRequestAction) -> Option<u64> {
        let latest = self
            .asks
            .iter()
            .rev()
            .map(|(_, asked)| asked)
            .find(|asked| subject(asked) == subject(action));
        if latest == Some(action) {
            return None;
        }
        self.last += 1;
        self.asks.push((self.last, action.clone()));
        Some(self.last)
    }

    fn done(&mut self, ask: u64) {
        self.asks.retain(|(id, _)| *id != ask);
    }
}

/// How long the checkout command shows as copied.
const COPIED_FOR: Duration = Duration::from_millis(1500);

/// A thread's pull request, laid out like the forge's own page, with its actions.
pub struct PullRequestSurface {
    workspace: Entity<Workspace>,
    thread_id: String,
    tab: Tab,
    version: Option<String>,
    editor_url: Option<String>,
    editor_generation: u64,
    detail_revision: u64,
    code: Option<Entity<ChangedFiles>>,
    sending: bool,
    forge: Arc<dyn PullRequestForge>,
    /// A change is on its way to the forge.
    pending: bool,
    in_flight: InFlight,
    /// Why the last change failed, until dismissed or the next one.
    error: Option<String>,
    title: Option<(Entity<gpui_kit::component::input::InputState>, Subscription)>,
    body: Option<TextBox>,
    replies: HashMap<String, TextBox>,
    comment: Option<TextBox>,
    task: Option<TextBox>,
    edits: HashMap<String, TextBox>,
    lines: HashMap<DiffPlace, LineDraft>,
    review: Option<TextBox>,
    reviewers: ReviewerPicker,
    labels: LabelPicker,
    copied: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl PullRequestSurface {
    pub fn new(
        workspace: Entity<Workspace>,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe_in(&workspace, window, |this, _, window, cx| {
            this.refresh(window, cx)
        });
        let this = cx.weak_entity();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let keystroke = &event.keystroke;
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
                return;
            }
            let handled = this
                .update(cx, |this, cx| {
                    let Some(editing) = this.focused_editor(window, cx) else {
                        return false;
                    };
                    match (submit, &editing) {
                        (true, Editing::Title) => false,
                        (true, _) => {
                            this.save(editing, window, cx);
                            true
                        }
                        (false, Editing::Comment | Editing::Review) => false,
                        (false, _) if this.pending => true,
                        (false, _) => {
                            this.cancel(&editing, cx);
                            true
                        }
                    }
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
        let reviewers = ReviewerPicker::new(window, cx);
        let labels = LabelPicker::new(window, cx);
        let forge: Arc<dyn PullRequestForge> = workspace.read(cx).engine.clone();
        let mut this = Self {
            tab: Tab::Summary,
            version: None,
            editor_url: workspace
                .read(cx)
                .pull_requests
                .get(&thread_id)
                .map(|pr| pr.url.clone()),
            editor_generation: 0,
            detail_revision: 0,
            workspace,
            thread_id,
            code: None,
            sending: false,
            forge,
            pending: false,
            in_flight: InFlight::default(),
            error: None,
            title: None,
            body: None,
            replies: HashMap::new(),
            comment: None,
            task: None,
            edits: HashMap::new(),
            lines: HashMap::new(),
            review: None,
            reviewers,
            labels,
            copied: None,
            _subscriptions: vec![observe, keys],
        };
        this.refresh(window, cx);
        this
    }

    #[cfg(test)]
    pub fn tab(&self) -> Tab {
        self.tab
    }

    #[cfg(test)]
    pub fn set_forge(&mut self, forge: Arc<dyn PullRequestForge>) {
        self.forge = forge;
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// Asks for a change as a click would.
    #[cfg(test)]
    pub fn ask(&mut self, action: PullRequestAction, window: &mut Window, cx: &mut Context<Self>) {
        self.run(action, window, cx, |_, _, _| {});
    }

    #[cfg(test)]
    pub fn changed_files(&self) -> Option<Entity<ChangedFiles>> {
        self.code.clone()
    }

    #[cfg(test)]
    pub fn code_id(&self) -> Option<EntityId> {
        self.code.as_ref().map(|code| code.entity_id())
    }

    #[cfg(test)]
    pub fn is_editing(&self, editing: &Editing) -> bool {
        match editing {
            Editing::Title => self.title.is_some(),
            Editing::Body => self.body.is_some(),
            Editing::Reply(id) => self.replies.contains_key(id),
            Editing::Comment => self.comment.is_some(),
            Editing::Task => self.task.is_some(),
            Editing::EditComment(id) => self.edits.contains_key(id),
            Editing::Line(place) => self.lines.contains_key(place),
            Editing::Review => self.review.is_some(),
        }
    }

    /// Writes into an open text box, as typing would.
    #[cfg(test)]
    pub fn type_into(
        &mut self,
        editing: &Editing,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let (Editing::Title, Some((title, _))) = (editing, &self.title) {
            title.update(cx, |title, cx| title.set_value(text.to_owned(), window, cx));
        } else if let Some(state) = self.text_box(editing) {
            state.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
        }
        cx.notify();
    }

    fn pull_request(&self, cx: &App) -> Option<PullRequest> {
        self.workspace
            .read(cx)
            .pull_requests
            .get(&self.thread_id)
            .cloned()
    }

    /// The account hoshi reads this pull request's forge with.
    fn viewer(&self, cx: &App) -> Option<String> {
        let forge = self.pull_request(cx)?.forge;
        self.workspace.read(cx).logins.get(&forge).cloned()
    }

    fn same_target(&self, generation: u64, cx: &App) -> bool {
        self.editor_generation == generation
            && self
                .workspace
                .read(cx)
                .pull_requests
                .get(&self.thread_id)
                .is_some_and(|pr| self.editor_url.as_ref() == Some(&pr.url))
    }

    fn detail(&self, cx: &App) -> Option<PullRequestDetail> {
        self.workspace
            .read(cx)
            .pull_request_details
            .get(&self.thread_id)
            .cloned()
            .flatten()
    }

    /// Shows the cached detail at once; the engine reads a fresh one when it is old, and the
    /// files start loading now so the Code tab opens ready.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pr = self.pull_request(cx);
        let version = pr.as_ref().map(version);
        let url = pr.map(|pr| pr.url);
        let detail_revision = self
            .workspace
            .read(cx)
            .pull_request_detail_revisions
            .get(&self.thread_id)
            .copied()
            .unwrap_or(0);
        if self.editor_url != url {
            self.editor_url = url;
            self.detail_revision = detail_revision;
            self.editor_generation += 1;
            self.code = None;
            self.title = None;
            self.body = None;
            self.replies.clear();
            self.comment = None;
            self.task = None;
            self.edits.clear();
            self.lines.clear();
            self.review = None;
            self.reviewers = ReviewerPicker::new(window, cx);
            self.labels = LabelPicker::new(window, cx);
            self.pending = false;
            self.in_flight = InFlight::default();
            self.error = None;
            self.copied = None;
        } else if version == self.version && detail_revision == self.detail_revision {
            self.place_remarks(cx);
            cx.notify();
            return;
        } else {
            self.detail_revision = detail_revision;
        }
        self.version = version;
        self.place_remarks(cx);
        cx.notify();
        if self.version.is_none() {
            return;
        }
        if let Some(code) = &self.code {
            code.update(cx, |code, cx| code.reload(cx));
        } else if self.tab == Tab::Code {
            self.select(Tab::Code, cx);
        }
        self.read_detail(cx);
    }

    fn read_detail(&self, cx: &mut Context<Self>) {
        let engine = self.workspace.read(cx).engine.clone();
        let thread_id = self.thread_id.clone();
        let detail_revision = self.detail_revision;
        cx.spawn(async move |this, cx| {
            let read = thread_id.clone();
            let detail = cx
                .background_spawn(async move {
                    let detail = engine.pull_request_detail_with_url(&read);
                    engine.prefetch_pull_request(&read);
                    detail
                })
                .await;
            let Some((url, detail)) = detail else {
                return;
            };
            this.update(cx, |this, cx| {
                this.workspace.update(cx, |workspace, cx| {
                    workspace.apply_cached_pull_request_detail(
                        &thread_id,
                        &url,
                        detail_revision,
                        detail,
                        cx,
                    );
                });
            })
            .ok();
        })
        .detach();
    }

    pub fn select(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Code && self.code.is_none() {
            let engine = self.workspace.read(cx).engine.clone();
            let thread_id = self.thread_id.clone();
            let (drawing, starting) = (cx.weak_entity(), cx.weak_entity());
            let remarks = Remarks::new(
                move |place, remark, _, cx| {
                    drawing
                        .update(cx, |this, cx| this.remark(place, remark, cx))
                        .unwrap_or_else(|_| div().into_any_element())
                },
                move |place, window, cx| {
                    starting
                        .update(cx, |this, cx| this.start_line(place, window, cx))
                        .ok();
                },
            );
            let code = cx.new(|cx| {
                ChangedFiles::new(engine, thread_id, Source::PullRequest, None, cx)
                    .with_remarks(remarks)
            });
            cx.observe(&code, |_, _, cx| cx.notify()).detach();
            cx.subscribe(&code, |this, code, event, cx| match event {
                DiffEvent::Rereading => this.hold_lines(cx),
                DiffEvent::Listed => this.let_go_of_lines(&code, cx),
                DiffEvent::Read { path } => this.follow_lines(&code, path, cx),
            })
            .detach();
            self.code = Some(code);
            self.place_remarks(cx);
        }
        cx.notify();
    }

    /// Asks the forge for a change, which the engine shows on the detail; `done` runs once
    /// the forge made it. A change that [shows at once](PullRequestAction::shows_at_once)
    /// leaves the rest free to use meanwhile.
    fn run(
        &mut self,
        action: PullRequestAction,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let at_once = action.shows_at_once();
        if self.pending && !at_once {
            return;
        }
        let Some(pr) = self.pull_request(cx) else {
            return;
        };
        if self.editor_url.as_ref() != Some(&pr.url) {
            return;
        }
        let generation = self.editor_generation;
        let ask = if at_once {
            match self.in_flight.ask(&action) {
                Some(ask) => Some(ask),
                None => return,
            }
        } else {
            None
        };
        let forge_id = self
            .detail(cx)
            .map(|detail| detail.forge_id)
            .unwrap_or_default();
        self.pending |= !at_once;
        self.error = None;
        cx.notify();
        let forge = self.forge.clone();
        let thread_id = self.thread_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn({
                    let action = action.clone();
                    async move { forge.act(&thread_id, &pr.url, &forge_id, &action) }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if !this.same_target(generation, cx) {
                    return;
                }
                match ask {
                    Some(ask) => this.in_flight.done(ask),
                    None => this.pending = false,
                }
                match result {
                    Ok(()) => done(this, window, cx),
                    Err(error) => this.error = Some(forge_error_message(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn new_text_box(
        &self,
        initial: &str,
        placeholder: Option<fn() -> String>,
        rows: (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TextBox {
        let state = cx.new(|cx| {
            let state = match placeholder {
                Some(placeholder) => crate::locale::textarea(placeholder, window, cx),
                None => TextareaState::new(window, cx),
            };
            state
                .auto_grow(rows.0, rows.1)
                .default_value(initial.to_owned())
        });
        let changes = cx.subscribe(&state, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        TextBox {
            state,
            _changes: changes,
        }
    }

    fn text_box(&self, editing: &Editing) -> Option<&Entity<TextareaState>> {
        match editing {
            Editing::Title => None,
            Editing::Body => self.body.as_ref(),
            Editing::Reply(id) => self.replies.get(id),
            Editing::Comment => self.comment.as_ref(),
            Editing::Task => self.task.as_ref(),
            Editing::EditComment(id) => self.edits.get(id),
            Editing::Line(place) => self.lines.get(place).map(|draft| &draft.text),
            Editing::Review => self.review.as_ref(),
        }
        .map(|text_box| &text_box.state)
    }

    fn focused_editor(&self, window: &Window, cx: &App) -> Option<Editing> {
        if let Some((title, _)) = &self.title
            && title.focus_handle(cx).is_focused(window)
        {
            return Some(Editing::Title);
        }
        let mut boxes = self
            .body
            .iter()
            .map(|text_box| (Editing::Body, text_box))
            .chain(
                self.comment
                    .iter()
                    .map(|text_box| (Editing::Comment, text_box)),
            )
            .chain(self.task.iter().map(|text_box| (Editing::Task, text_box)))
            .chain(
                self.replies
                    .iter()
                    .map(|(id, text_box)| (Editing::Reply(id.clone()), text_box)),
            )
            .chain(
                self.edits
                    .iter()
                    .map(|(id, text_box)| (Editing::EditComment(id.clone()), text_box)),
            )
            .chain(
                self.lines
                    .iter()
                    .map(|(place, draft)| (Editing::Line(place.clone()), &draft.text)),
            )
            .chain(
                self.review
                    .iter()
                    .map(|text_box| (Editing::Review, text_box)),
            );
        boxes
            .find(|(_, text_box)| text_box.state.focus_handle(cx).is_focused(window))
            .map(|(editing, _)| editing)
    }

    pub(in crate::panel) fn start_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pull_request) = self.pull_request(cx) else {
            return;
        };
        let state = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx)
                .default_value(pull_request.title.clone())
        });
        let events = cx.subscribe_in(&state, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.save(Editing::Title, window, cx);
            }
        });
        state.update(cx, |state, cx| state.focus(window, cx));
        self.title = Some((state, events));
        cx.notify();
    }

    pub(in crate::panel) fn start_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self
            .detail(cx)
            .map(|detail| detail.body)
            .unwrap_or_default();
        let text_box = self.new_text_box(&body, None, (6, 14), window, cx);
        text_box
            .state
            .update(cx, |state, cx| state.focus(window, cx));
        self.body = Some(text_box);
        cx.notify();
    }

    pub(in crate::panel) fn start_reply(
        &mut self,
        thread: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text_box = self.new_text_box("", Some(m::write_reply), (3, 8), window, cx);
        text_box
            .state
            .update(cx, |state, cx| state.focus(window, cx));
        self.replies.insert(thread, text_box);
        cx.notify();
    }

    pub(in crate::panel) fn start_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text_box = self.new_text_box("", Some(m::describe_task), (2, 6), window, cx);
        text_box
            .state
            .update(cx, |state, cx| state.focus(window, cx));
        self.task = Some(text_box);
        cx.notify();
    }

    pub(in crate::panel) fn start_edit_comment(
        &mut self,
        comment_id: String,
        body: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text_box = self.new_text_box(body, None, (3, 10), window, cx);
        text_box
            .state
            .update(cx, |state, cx| state.focus(window, cx));
        self.edits.insert(comment_id, text_box);
        cx.notify();
    }

    fn cancel(&mut self, editing: &Editing, cx: &mut Context<Self>) {
        match editing {
            Editing::Title => self.title = None,
            Editing::Body => self.body = None,
            Editing::Reply(id) => {
                self.replies.remove(id);
            }
            Editing::Comment => {}
            Editing::Task => self.task = None,
            Editing::EditComment(id) => {
                self.edits.remove(id);
            }
            Editing::Line(place) => {
                self.lines.remove(place);
                self.place_remarks(cx);
            }
            Editing::Review => self.review = None,
        }
        cx.notify();
    }

    /// Sends what a text box holds; it closes, or empties for a comment, once the forge took it.
    pub(in crate::panel) fn save(
        &mut self,
        editing: Editing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if editing == Editing::Review {
            self.submit_review(hoshi_core::ReviewVerdict::Comment, window, cx);
            return;
        }
        let drafts = !self.comments_at_once(cx);
        self.send_text(editing, drafts, window, cx);
    }

    /// [`save`](Self::save), keeping a reply or a comment on a line pending when `drafts`.
    pub(in crate::panel) fn send_text(
        &mut self,
        editing: Editing,
        drafts: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending {
            return;
        }
        let (Some(pull_request), Some(_)) = (self.pull_request(cx), self.detail(cx)) else {
            return;
        };
        if self.editor_url.as_ref() != Some(&pull_request.url) {
            return;
        }
        if editing == Editing::Title {
            let Some(title) = self.title.as_ref().map(|(title, _)| title.clone()) else {
                return;
            };
            let next = title.read(cx).value().trim().to_owned();
            if next.is_empty() || next == pull_request.title {
                self.cancel(&editing, cx);
                return;
            }
            let action = PullRequestAction::Edit {
                title: next,
                body: None,
            };
            self.run(action, window, cx, move |this, _, cx| {
                if this.title.as_ref().map(|(shown, _)| shown) == Some(&title) {
                    this.cancel(&Editing::Title, cx)
                }
            });
            return;
        }
        let Some(state) = self.text_box(&editing).cloned() else {
            return;
        };
        let text = state.read(cx).value().to_string();
        if text.trim().is_empty() || !self.is_in_place(&editing) {
            return;
        }
        let action = match &editing {
            Editing::Body => PullRequestAction::Edit {
                title: pull_request.title,
                body: Some(text),
            },
            Editing::Reply(id) if drafts => PullRequestAction::DraftReply {
                thread_id: id.clone(),
                body: markdown_sent(&text),
            },
            Editing::Line(place) => PullRequestAction::CommentOnLine {
                place: place.clone(),
                body: markdown_sent(&text),
                pending: drafts,
            },
            Editing::Reply(id) => PullRequestAction::ReplyToThread {
                thread_id: id.clone(),
                body: markdown_sent(&text),
            },
            Editing::Comment => PullRequestAction::Comment {
                body: markdown_sent(&text),
            },
            Editing::Task => PullRequestAction::CreateTask {
                body: text.trim().to_owned(),
                comment_id: None,
            },
            Editing::EditComment(id) => PullRequestAction::EditComment {
                comment_id: id.clone(),
                body: markdown_sent(&text),
            },
            Editing::Title | Editing::Review => return,
        };
        self.run(action, window, cx, move |this, window, cx| {
            let Some(editing) = this.now_at(editing, &state) else {
                return;
            };
            if editing == Editing::Comment {
                state.update(cx, |state, cx| state.set_value("", window, cx));
            } else {
                this.cancel(&editing, cx);
            }
        });
    }

    pub(in crate::panel) fn address_comments(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.tell_agent(prompt, hoshi_core::MessageAuthor::Hoshi, cx, |_, _| {});
    }

    /// Sends `text` to the thread; `done` runs once it took it.
    fn tell_agent(
        &mut self,
        text: String,
        author: hoshi_core::MessageAuthor,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let Some(url) = self.editor_url.clone().filter(|_| !self.sending) else {
            return;
        };
        self.sending = true;
        self.error = None;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        let send = hoshi_core::Command::MessageSend {
            thread_id: self.thread_id.clone(),
            message_id: uuid::Uuid::new_v4().to_string(),
            text,
            attachments: Vec::new(),
            author,
        };
        cx.spawn(async move |this, cx| {
            let sent = cx
                .background_spawn(async move { engine.dispatch_about_pull_request(send, &url) })
                .await;
            this.update(cx, |this, cx| {
                this.sending = false;
                match sent {
                    Ok(_) => done(this, cx),
                    Err(error) => this.error = Some(command_error_message(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn copy_checkout(&mut self, command: String, cx: &mut Context<Self>) {
        self.copy(command, cx);
        self.copied = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// A box with Save and, unless `cancels` is false, Cancel; Ctrl+Enter saves, Escape cancels.
    fn editor(
        &self,
        editing: Editing,
        save_label: String,
        cancels: bool,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = editing.key();
        let empty = self.is_blank(&editing, cx);
        let cancel_editing = editing.clone();
        let drafts = matches!(editing, Editing::Reply(_)) && self.can_comment(cx);
        let at_once = !drafts || self.comments_at_once(cx);
        let drafted = editing.clone();
        let boxed = self.boxed(&editing, colors);
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(boxed)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_1p5()
                    .when(cancels, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("{key}-cancel")))
                                .label(m::cancel())
                                .size(ButtonSize::Xs)
                                .variant(ButtonVariant::Ghost)
                                .disabled(self.pending)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cancel(&cancel_editing, cx)
                                })),
                        )
                    })
                    .when(drafts, |row| {
                        row.child(self.draft_button(drafted, at_once, empty, cx))
                    })
                    .when(at_once, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("{key}-save")))
                                .label(save_label)
                                .size(ButtonSize::Xs)
                                .disabled(self.pending || empty)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save(editing.clone(), window, cx)
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Where the box `state` is by now, as a line's moves with its code; `None` once it closed.
    fn now_at(&self, editing: Editing, state: &Entity<TextareaState>) -> Option<Editing> {
        if self.text_box(&editing) == Some(state) {
            return Some(editing);
        }
        self.lines
            .iter()
            .find(|(_, draft)| draft.text.state == *state)
            .map(|(place, _)| Editing::Line(place.clone()))
    }

    fn is_adrift(&self, editing: &Editing) -> bool {
        matches!(editing, Editing::Line(place)
            if self.lines.get(place).is_some_and(|draft| draft.adrift))
    }

    /// Whether a comment on a line would go where its code is now: not while the diff is read
    /// again, nor once the line is gone.
    fn is_in_place(&self, editing: &Editing) -> bool {
        !matches!(editing, Editing::Line(place)
            if self.lines.get(place).is_some_and(|draft| draft.adrift || draft.held))
    }

    fn is_blank(&self, editing: &Editing, cx: &App) -> bool {
        self.text_box(editing)
            .is_none_or(|state| state.read(cx).value().trim().is_empty())
    }

    /// An open text box in its border, without buttons.
    fn boxed(&self, editing: &Editing, colors: &Colors) -> AnyElement {
        let Some(state) = self.text_box(editing).cloned() else {
            return div().into_any_element();
        };
        let to_agent = self.sending && matches!(editing, Editing::Line(_));
        let key = editing.key();
        div()
            .debug_selector(move || format!("pr-editor-{key}"))
            .rounded_lg()
            .border_1()
            .border_color(colors.input)
            .px_2p5()
            .py_1p5()
            .text_xs()
            .child(
                text_area(&state)
                    .appearance(false)
                    .xsmall()
                    .disabled(self.pending || to_agent),
            )
            .into_any_element()
    }

    fn error_banner(&self, colors: &Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let error = self.error.clone()?;
        Some(
            div()
                .debug_selector(|| "pr-error".into())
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
                        .id("pr-error-dismiss")
                        .flex_none()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|dismiss| dismiss.text_color(colors.foreground))
                        .child(Icon::new(IconName::X).size_3p5())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        }))
                        .with_tooltip(m::dismiss()),
                )
                .into_any_element(),
        )
    }

    fn tabs(
        &self,
        detail: Option<&PullRequestDetail>,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tabs = TABS
            .into_iter()
            .fold(Segmented::new("pr-tabs"), |tabs, tab| {
                tabs.segment(
                    Segment::new(
                        div()
                            .px_2p5()
                            .py_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child(tab.label()),
                    )
                    .selected(tab == self.tab)
                    .on_click(cx.listener(move |this, _, _, cx| this.select(tab, cx))),
                )
            });
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(colors.border)
            .child(tabs)
            .child(div().flex_1())
            .when_some(detail, |row, detail| {
                row.child(checks(&detail.checks, colors))
            })
    }

    fn code(&self, colors: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let Some(code) = &self.code else {
            return div().into_any_element();
        };
        let summary = match code.read(cx).files() {
            Files::Ready(files) if !files.is_empty() => Some((files.len(), totals(files))),
            _ => None,
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .when_some(summary, |this, (count, (additions, deletions))| {
                this.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(colors.border)
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(m::diff_file_count(count))
                        .child(DiffStat::new(additions, deletions)),
                )
            })
            .child(code.clone())
            .into_any_element()
    }
}

pub(super) fn chip(colors: &Colors) -> Div {
    div()
        .h_6()
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .rounded_full()
        .border_1()
        .border_color(colors.border)
}

pub(super) fn section_title(text: String, colors: &Colors) -> Div {
    div()
        .text_size(rems(0.6875))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors.muted_foreground)
        .child(text.to_uppercase())
}

fn markdown(id: &str, text: &str, colors: &Colors) -> TextView {
    crate::markdown::markdown(SharedString::from(id.to_owned()), text.to_owned(), colors)
}

pub(super) fn card(colors: &Colors) -> Div {
    div()
        .rounded_lg()
        .border_1()
        .border_color(colors.border.opacity(0.6))
        .bg(colors.card.opacity(0.4))
        .text_xs()
}

fn checks(checks: &[PullRequestCheck], colors: &Colors) -> AnyElement {
    let Some((overall, label)) = checks_summary(checks) else {
        return div()
            .text_xs()
            .text_color(colors.muted_foreground)
            .child(m::pr_no_checks())
            .into_any_element();
    };
    let (icon, color) = check_look(overall, colors);
    let (accent, muted) = (colors.accent, colors.foreground);
    let checks = checks.to_vec();
    Popover::new("pr-checks")
        .align(Align::End)
        .w(px(288.))
        .trigger(move |open| {
            div()
                .id("pr-checks-trigger")
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .when(open, |trigger| trigger.bg(accent))
                .hover(|trigger| trigger.bg(accent))
                .child(Icon::new(icon).size_3p5().text_color(color))
                .child(
                    div()
                        .text_color(if overall == ChecksState::Passing {
                            muted
                        } else {
                            color
                        })
                        .child(label),
                )
        })
        .content(move |_, _, cx| {
            let colors = cx.hoshi().clone();
            div()
                .id("pr-checks-list")
                .flex()
                .flex_col()
                .max_h(px(320.))
                .overflow_y_scroll()
                .p_1()
                .children(checks.into_iter().enumerate().map(|(index, check)| {
                    let (icon, color) = check_look(check.state, &colors);
                    let url = check.url.clone();
                    div()
                        .id(("pr-check", index))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .text_xs()
                        .when(url.is_some(), |row| {
                            row.cursor_pointer().hover(|row| row.bg(colors.accent))
                        })
                        .child(Icon::new(icon).size_3p5().flex_none().text_color(color))
                        .child(div().truncate().child(check.name))
                        .when_some(url, |row, url| {
                            row.on_click(move |_, _, cx| cx.open_url(&url))
                        })
                }))
        })
        .into_any_element()
}

/// Stands in for the detail on the first open, before anything is cached.
pub(super) fn skeleton(colors: &Colors) -> Div {
    let bar = |width: DefiniteLength| div().h_3().w(width).rounded_sm().bg(colors.muted);
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .child(
            div()
                .flex()
                .gap_3()
                .child(bar(px(80.).into()))
                .child(bar(px(128.).into())),
        )
        .child(
            div()
                .flex()
                .gap_3()
                .child(bar(px(80.).into()))
                .child(bar(px(96.).into())),
        )
        .child(div().mt_2().child(bar(px(96.).into())))
        .child(bar(relative(1.)))
        .child(bar(relative(0.92)))
        .child(bar(relative(0.8)))
        .child(bar(relative(0.66)))
}

impl Render for PullRequestSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let workspace = self.workspace.read(cx);
        let Some(pull_request) = workspace.pull_requests.get(&self.thread_id).cloned() else {
            return div()
                .flex_1()
                .child(panel_message(m::no_pull_request(), &colors))
                .into_any_element();
        };
        let read = workspace.pull_request_details.get(&self.thread_id).cloned();
        let detail = read.clone().flatten();
        let commenting = detail.is_some() && actions::can_comment(&pull_request);
        if commenting && self.tab == Tab::Timeline && self.comment.is_none() {
            self.comment = Some(self.new_text_box("", Some(m::write_comment), (3, 8), window, cx));
        }
        let pending_comments = detail
            .as_ref()
            .map_or(0, |detail| detail.pending_comments.len());
        if pending_comments > 0 && self.review.is_none() {
            self.review =
                Some(self.new_text_box("", Some(m::write_review_summary), (1, 6), window, cx));
        }
        let review_bar = detail
            .as_ref()
            .filter(|_| commenting && pending_comments > 0)
            .map(|detail| self.review_bar(&pull_request, detail, &colors, cx));
        let body = match (&detail, self.tab) {
            (None, _) => div()
                .child(if matches!(read, Some(None)) {
                    panel_message(m::pr_load_failed(), &colors)
                } else {
                    skeleton(&colors)
                })
                .into_any_element(),
            (Some(_), Tab::Code) => self.code(&colors, cx),
            (Some(detail), Tab::Summary) => self.summary(&pull_request, detail, &colors, cx),
            (Some(detail), Tab::Timeline) => {
                self.timeline(&pull_request, detail, commenting, &colors, cx)
            }
        };
        let scrolls = detail.is_none() || self.tab != Tab::Code;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.header(&pull_request, detail.as_ref(), &colors, cx))
            .children(self.error_banner(&colors, cx))
            .child(self.tabs(detail.as_ref(), &colors, cx))
            .child(if scrolls {
                div()
                    .id(("pr-body", self.tab as usize))
                    .debug_selector(|| "pr-body".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body)
                    .into_any_element()
            } else {
                body
            })
            .children(review_bar)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InFlight, checks_summary, format_address_prompt, format_review_threads, label_color,
    };
    use hoshi_core::{
        ChecksState, PullRequestAction, PullRequestCheck, PullRequestTask, ReviewComment,
        ReviewThread,
    };

    #[test]
    fn a_switch_done_out_of_order_still_lets_the_next_ask_through() {
        let resolve = |resolved| PullRequestAction::SetThreadResolved {
            thread_id: "r1".into(),
            resolved,
        };
        let mut in_flight = InFlight::default();
        let first = in_flight.ask(&resolve(true)).unwrap();
        assert_eq!(in_flight.ask(&resolve(true)), None, "the same click twice");
        let undo = in_flight.ask(&resolve(false)).unwrap();
        let again = in_flight.ask(&resolve(true)).unwrap();

        in_flight.done(again);
        assert!(
            in_flight.ask(&resolve(true)).is_some(),
            "the latest ask still on its way is the undo"
        );
        in_flight.done(first);
        in_flight.done(undo);
        assert_eq!(in_flight.ask(&resolve(true)), None);
    }

    fn check(state: ChecksState) -> PullRequestCheck {
        PullRequestCheck {
            name: "ci".into(),
            state,
            skipped: false,
            url: None,
        }
    }

    #[test]
    fn checks_that_were_all_skipped_are_not_said_to_pass() {
        let passed = check(ChecksState::Passing);
        let skipped = PullRequestCheck {
            skipped: true,
            ..passed.clone()
        };
        let label = |checks: &[PullRequestCheck]| checks_summary(checks).unwrap().1;

        assert_eq!(label(std::slice::from_ref(&skipped)), "All checks skipped");
        assert_eq!(label(&[skipped, passed]), "All checks passed");
    }

    #[test]
    fn failing_checks_win_over_running_ones() {
        assert_eq!(checks_summary(&[]), None);
        let mixed = [
            check(ChecksState::Passing),
            check(ChecksState::Pending),
            check(ChecksState::Failing),
        ];
        assert_eq!(
            checks_summary(&mixed).map(|(state, _)| state),
            Some(ChecksState::Failing)
        );
        let running = [check(ChecksState::Passing), check(ChecksState::Pending)];
        assert_eq!(
            checks_summary(&running).map(|(state, _)| state),
            Some(ChecksState::Pending)
        );
        let passing = [check(ChecksState::Passing)];
        assert_eq!(
            checks_summary(&passing).map(|(state, _)| state),
            Some(ChecksState::Passing)
        );
    }

    #[test]
    fn review_threads_read_as_where_then_who_said_what() {
        let comment = |author: Option<&str>, body: &str| ReviewComment {
            id: String::new(),
            author: author.map(str::to_owned),
            body: body.into(),
            created_at: "2026-11-12T10:00:00Z".into(),
            url: "u".into(),
            source: String::new(),
            mentions: Vec::new(),
        };
        let open = ReviewThread {
            id: "1".into(),
            path: Some("src/a.rs".into()),
            line: Some(12),
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![
                comment(Some("ana"), " Rename this\nplease "),
                comment(None, "ok"),
            ],
        };
        let moved = ReviewThread {
            id: "2".into(),
            path: Some("b.rs".into()),
            line: None,
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![comment(Some("bo"), "Why?")],
        };
        let resolved = ReviewThread {
            resolved: true,
            ..moved.clone()
        };
        let general = ReviewThread {
            id: "3".into(),
            path: None,
            line: None,
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![comment(Some("cy"), "Add a changelog entry")],
        };

        assert_eq!(
            format_review_threads(&[open, resolved, moved, general], None),
            "- src/a.rs:12\n  - ana: Rename this\n    please\n  - ?: ok\n- b.rs\n  - bo: Why?\n- General comment\n  - cy: Add a changelog entry"
        );
    }

    #[test]
    fn open_tasks_join_the_prompt_or_make_their_own() {
        let task = |body: &str, resolved: bool| PullRequestTask {
            id: "1".into(),
            body: body.into(),
            resolved,
            author: None,
            comment_id: None,
            created_at: "2026-11-12T10:00:00Z".into(),
        };
        let tasks = [
            task("Bump the version", true),
            task(
                "Add a test
for login",
                false,
            ),
        ];
        let thread = ReviewThread {
            id: "1".into(),
            path: None,
            line: None,
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![ReviewComment {
                id: "1".into(),
                author: Some("bo".into()),
                body: "Why?".into(),
                created_at: "2026-11-12T10:00:00Z".into(),
                url: "u".into(),
                source: String::new(),
                mentions: Vec::new(),
            }],
        };

        assert_eq!(format_address_prompt(4, String::new(), &tasks[..1]), None);
        let only_tasks = format_address_prompt(4, String::new(), &tasks).unwrap();
        assert!(only_tasks.starts_with("Do the open tasks on pull request #4"));
        assert!(only_tasks.ends_with(
            "- Add a test
  for login"
        ));
        let both =
            format_address_prompt(4, format_review_threads(&[thread], None), &tasks).unwrap();
        assert!(both.contains(
            "- General comment
  - bo: Why?"
        ));
        assert!(both.ends_with(
            "Do these open tasks too:

- Add a test
  for login"
        ));
    }

    #[test]
    fn label_colors_are_six_hex_digits() {
        assert!(label_color("d73a4a").is_some());
        assert!(label_color("#0e8a16").is_some());
        assert!(label_color("zzz").is_none());
        assert!(label_color("fff").is_none());
    }

    #[test]
    fn markdown_keeps_its_first_indent_and_loses_the_blank_lines_around() {
        assert_eq!(
            super::markdown_sent("\n\n    first();\n    second();\n  \n"),
            "    first();\n    second();"
        );
        assert_eq!(super::markdown_sent("  Done  "), "  Done");
    }
}
