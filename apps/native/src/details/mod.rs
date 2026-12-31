pub(crate) mod agents;
mod commit;
mod git;
pub(crate) mod prefs;
mod rows;
mod servers;
#[cfg(test)]
mod tests;
mod usage;

mod actions;
mod agents_view;
mod content;
mod git_view;
mod place_rows;
mod servers_view;
mod view_state;

use crate::issues::{Issues, ThreadIssue};
use crate::m;
use crate::panel::check_look;
use crate::sections::{relative_time, short_age};
use crate::sidebar::cards::checks_label;
use crate::sidebar::pull_request_mark;
use crate::state::Workspace;
use crate::usage::limits::{SectionState, section_state};
pub use agents::track_pending_tasks;
use agents::{AgentKind, AgentState, ThreadAgent, busy_threads, subagent_calls, thread_agents};
use chrono::Utc;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;
use hoshi_core::{
    BranchChanges, ChangesSummary, CommandError, DiffScope, Editor, GitAction, GitActionRequest,
    GitActionResult, GitStatus, LocalServer, PullRequest, PullRequestState, Thread, ThreadItem,
    UsageLimits,
};
use hoshi_ui::prelude::*;
use prefs::{Prefs, editor_label, open_shortcut, open_target};
use rows::{
    CARD_CLEARANCE, CARD_GAP, CARD_WIDTH, INLINE_MIN_WIDTH, SHADOW_ROOM, diff_count, editor_icon,
    error_line, exact_diff_count, icon, panel, panel_header, row, row_static,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a finished action's result stays in place of the button.
const DONE_FOR: Duration = Duration::from_secs(10);
/// How long the main git action waits, undoable, before it runs.
const UNDO_FOR: Duration = Duration::from_secs(3);

/// The main git action, pressed and waiting [`UNDO_FOR`] before it runs.
struct PendingGit {
    request: GitActionRequest,
    label: git::Label,
    started: Instant,
}
/// While a turn adds items, the checkout is read again at most this often.
const ACTIVITY_EVERY: Duration = Duration::from_secs(1);

/// What a row of the card asks the window to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Diff(DiffScope),
    PullRequest,
    Issue,
}

/// What the card is about: the open thread, the project a new thread will start in, or the
/// thread id a new chat will start as.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Subject {
    Thread(String),
    Draft(String),
    ChatDraft(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailsEvent {
    ShowSurface {
        thread_id: String,
        surface: Surface,
    },
    /// A git action ran in the thread's checkout.
    CheckoutChanged {
        thread_id: String,
    },
    /// Scroll the transcript to the item, as a subagent's row asks.
    ShowItem {
        thread_id: String,
        item_id: String,
    },
}

/// When the open thread's checkout was last read, and as what it stood.
struct Freshness {
    thread_id: String,
    checkout: String,
    activity: String,
    at: Instant,
}

/// Where the open thread's subagent calls are in its transcript, while the transcript holds
/// the same items.
struct SubagentCalls {
    key: (String, usize, Option<String>, Option<String>),
    calls: Vec<usize>,
}

/// The thread details: a card floating over the top-right corner of the chat while it is wide
/// enough, else a popover from the header button.
pub struct ThreadDetails {
    workspace: Entity<Workspace>,
    inline: bool,
    /// The chat's width [`Self::expect_width`] was last told.
    expected_width: Option<Pixels>,
    /// Times the card was drawn, or left out, for a width the chat didn't have.
    #[cfg(test)]
    pub misdrawn: usize,
    popover_open: bool,
    editor_anchor: PopoverAnchor,
    branch_anchor: PopoverAnchor,
    agents_anchor: PopoverAnchor,
    /// The agent list's scroll, and the thread it belongs to.
    agents_scroll: ScrollHandle,
    agents_scroll_thread: Option<String>,
    servers_anchor: PopoverAnchor,
    home: Option<PathBuf>,
    prefs: Prefs,
    prefs_saving: Option<Task<()>>,
    /// Editors on this machine; `None` until found.
    editors: Option<Vec<Editor>>,
    /// Each thread's uncommitted changes and checkout, as last read.
    changes: HashMap<String, ChangesSummary>,
    /// What each thread's branch committed, as last read; `None` with nothing to compare with.
    branch_changes: HashMap<String, Option<BranchChanges>>,
    /// Threads whose branch is being read, and whether to read it again after.
    branch_reads: HashMap<String, bool>,
    statuses: HashMap<String, GitStatus>,
    chat_folders: HashMap<String, String>,
    running: HashMap<String, Instant>,
    pending_git: HashMap<String, PendingGit>,
    done: HashMap<String, GitActionResult>,
    fresh: Option<Freshness>,
    refresh_pending: bool,
    next_tick: Option<Instant>,
    shown_thread: Option<String>,
    shown_subject: Option<Subject>,
    /// Grows each time the card turns to another subject, so a late result of the last one
    /// is dropped.
    subject_changes: u64,
    /// Grows with each engine call the card runs, so only the latest one tells its failure.
    runs: u64,
    subagent_calls: Option<SubagentCalls>,
    stopping: Option<(u32, u16)>,
    error: Option<String>,
    server_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DetailsEvent> for ThreadDetails {}

impl ThreadDetails {
    pub fn new(workspace: Entity<Workspace>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let home = workspace
            .read(cx)
            .settings_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let mut prefs: Prefs = home.as_deref().map(prefs::load).unwrap_or_default();
        let closed = prefs.closed_threads.len();
        prefs
            .closed_threads
            .retain(|thread_id| workspace.read(cx).thread_or_draft(thread_id));
        let pruned = prefs.closed_threads.len() != closed;
        let engine = workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let editors = cx.background_spawn(async move { engine.editors() }).await;
            this.update(cx, |this, cx| {
                this.editors = Some(editors);
                cx.notify();
            })
            .ok();
        })
        .detach();
        let this = cx.weak_entity();
        let keys = cx.intercept_keystrokes(move |event, _, cx| {
            let keystroke = &event.keystroke;
            let modifiers = keystroke.modifiers;
            if keystroke.key != "o" || !modifiers.secondary(cx) || modifiers.shift || modifiers.alt
            {
                return;
            }
            let handled = this
                .update(cx, |details, cx| details.open_in_target(cx))
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
        let observe = cx.observe(&workspace, |this, workspace, cx| {
            let thread = workspace.read(cx).open_thread_id(cx);
            if thread != this.shown_thread {
                this.show_thread(thread, cx);
            }
            let subject = this.subject(cx);
            if subject != this.shown_subject {
                if let Some(Subject::ChatDraft(thread_id)) = &subject {
                    this.load_chat_folder(thread_id.clone(), cx);
                }
                this.shown_subject = subject;
                this.subject_changes += 1;
                this.popover_open = false;
                this.error = None;
            }
            cx.notify();
        });
        let issues = workspace.read(cx).issues.clone();
        let observe_issues = cx.observe(&issues, |_, _, cx| cx.notify());
        let mut this = Self {
            workspace,
            inline: true,
            expected_width: None,
            #[cfg(test)]
            misdrawn: 0,
            editor_anchor: PopoverAnchor::new(),
            branch_anchor: PopoverAnchor::new(),
            agents_anchor: PopoverAnchor::new(),
            agents_scroll: ScrollHandle::new(),
            agents_scroll_thread: None,
            servers_anchor: PopoverAnchor::new(),
            popover_open: false,
            home,
            prefs,
            prefs_saving: None,
            editors: None,
            changes: HashMap::new(),
            branch_changes: HashMap::new(),
            branch_reads: HashMap::new(),
            statuses: HashMap::new(),
            chat_folders: HashMap::new(),
            running: HashMap::new(),
            pending_git: HashMap::new(),
            done: HashMap::new(),
            fresh: None,
            refresh_pending: false,
            next_tick: None,
            shown_thread: None,
            shown_subject: None,
            subject_changes: 0,
            runs: 0,
            subagent_calls: None,
            stopping: None,
            error: None,
            server_error: None,
            _subscriptions: vec![keys, observe, observe_issues],
        };
        if pruned {
            this.save_prefs(cx);
        }
        this
    }
}

impl Render for ThreadDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        let inline = self.inline;
        let measure = canvas(
            move |bounds, _, cx| {
                let wide = bounds.size.width >= px(INLINE_MIN_WIDTH);
                if wide != inline {
                    cx.defer(move |cx| {
                        this.update(cx, |this, cx| {
                            #[cfg(test)]
                            {
                                this.misdrawn += 1;
                            }
                            this.set_inline(wide, cx)
                        })
                        .ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let subject = self.subject(cx);
        let open = self.is_open(cx);
        let card = subject.filter(|_| open && self.inline).map(|subject| {
            let content = self.subject_content(&subject, window, cx);
            div()
                .absolute()
                .size_full()
                .p(px(CARD_GAP - SHADOW_ROOM))
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .id("thread-details")
                        .occlude()
                        .max_h_full()
                        .overflow_y_scroll()
                        .p(px(SHADOW_ROOM))
                        .child(crate::browser::obstacle(crate::browser::Obstacle::Details))
                        .child(
                            div()
                                .debug_selector(|| "thread-details-card".into())
                                .w(px(CARD_WIDTH))
                                .child(content),
                        ),
                )
        });
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(measure)
            .children(card)
    }
}

fn worktree_badge(thread: &Thread) -> Option<String> {
    thread.worktree_path.as_ref()?;
    Some(if thread.worktree_released {
        m::worktree_released_badge()
    } else {
        m::worktree_badge()
    })
}

fn servers_notice(count: usize, colors: &Colors) -> Stateful<Div> {
    let hover = colors.foreground.opacity(0.05);
    let foreground = colors.foreground;
    div()
        .id("details-servers-notice")
        .flex()
        .flex_none()
        .h(px(26.))
        .items_center()
        .gap(px(6.))
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .px_2()
        .text_xs()
        .whitespace_nowrap()
        .text_color(colors.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(foreground))
        .child(
            div()
                .flex_none()
                .size(px(7.))
                .rounded_full()
                .bg(colors.status_done),
        )
        .child(if count == 1 {
            m::servers_running_one()
        } else {
            m::servers_running(count)
        })
}

fn pull_request_row(
    pull_request: &hoshi_core::PullRequest,
    watching: bool,
    colors: &Colors,
) -> Stateful<Div> {
    let (name, color) = pull_request_mark(pull_request, colors);
    row("details-pull-request", colors)
        .child(Icon::new(name).size_4().flex_none().text_color(color))
        .child(div().flex_none().child(format!("#{}", pull_request.number)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::NORMAL)
                .text_color(colors.muted_foreground)
                .child(pull_request.title.clone()),
        )
        .when(watching, |this| {
            this.child(
                div()
                    .id("details-pr-watching")
                    .flex_none()
                    .child(icon(IconName::Eye, colors))
                    .with_tooltip(Tooltip::new(m::pr_watching_tooltip())),
            )
        })
        .when_some(pull_request.checks, |this, checks| {
            let (name, color) = check_look(checks, colors);
            this.child(
                div()
                    .id("details-pr-checks")
                    .debug_selector(|| "details-pr-checks".into())
                    .flex_none()
                    .size_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(name).size_3p5().text_color(color))
                    .with_tooltip(Tooltip::new(checks_label(checks))),
            )
        })
}

fn issue_row(
    ThreadIssue { key, own, watched }: &ThreadIssue,
    issue: Option<&hoshi_core::Issue>,
    colors: &Colors,
) -> Stateful<Div> {
    let selector = if *own {
        "details-issue"
    } else {
        "details-watched-issue"
    };
    let mark = issue.and_then(crate::issues::kind_icon);
    row(selector, colors)
        .debug_selector(move || selector.into())
        .child(match mark {
            Some(mark) => mark.into_any_element(),
            None => icon(IconName::Ticket, colors).into_any_element(),
        })
        .child(div().flex_none().child(key.clone()))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::NORMAL)
                .text_color(colors.muted_foreground)
                .children(issue.map(|issue| issue.title.clone())),
        )
        .when(*watched, |this| {
            this.child(crate::issues::watching_mark(px(16.), colors))
        })
        .when_some(issue, |this, issue| {
            let color = crate::issues::stage_color(issue.status.stage, colors);
            this.child(
                div()
                    .id("details-issue-status")
                    .flex_none()
                    .size_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size_1p5().rounded_full().bg(color))
                    .with_tooltip(Tooltip::new(issue.status.name.clone())),
            )
        })
}

/// Why a git action of the menu can't run, beside it on hover.
fn blocker_tooltip(blocker: git::Blocker) -> Tooltip {
    Tooltip::new(git::blocker_text(blocker))
        .side(Side::Left)
        .max_width(px(240.))
}

fn agent_dot(state: AgentState, colors: &Colors) -> Hsla {
    match state {
        AgentState::Running => colors.status_working,
        AgentState::Waiting => colors.status_waiting,
        AgentState::Done => colors.status_done,
        AgentState::Stopped => colors.muted_foreground.opacity(0.5),
        AgentState::Failed => colors.status_error,
    }
}

fn error_message(error: &CommandError) -> String {
    match error {
        CommandError::InvalidPullRequestLink => m::invalid_pr_link(),
        CommandError::PullRequestWatched => m::unlink_pr_watched(),
        CommandError::ForgeRateLimited => m::forge_error_rate_limited(),
        CommandError::ForgeUnauthorized
        | CommandError::ForgeUnavailable
        | CommandError::ForgeRejected { .. }
        | CommandError::ForgeUnreachable { .. } => git::error_text(error),
        CommandError::GitFailed { detail } => detail.clone(),
        CommandError::ThreadBusy { .. } => m::error_thread_busy(),
        _ => m::error_generic(),
    }
}

fn stop_error(error: &CommandError) -> String {
    match error {
        CommandError::ServerNotFound { .. } => m::error_server_gone(),
        CommandError::ServerStopRefused { .. } => m::error_server_stop_refused(),
        CommandError::ServerStopFailed { detail } => detail.clone(),
        _ => m::error_generic(),
    }
}
