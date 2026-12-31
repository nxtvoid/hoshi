//! At the end of a resting thread's transcript: what still works for it, the tasks it delegated
//! and the commands its agent left running, as one row whose Stop stops it all.

use crate::delegations::TaskBoard;
use crate::m;
use crate::state::ThreadState;
use crate::tool_calls::{is_subagent, row_line};
use crate::transcript::TranscriptView;
use crate::turn_status::{elapsed, running_title};
use chrono::{DateTime, Utc};
use gpui_kit::component::{Icon, Selectable as _};
use gpui_kit::*;
use hoshi_core::{ItemContent, ThreadBackgroundTasks};
use hoshi_ui::prelude::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// What a piece of work is, in the order the row lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Task,
    Subagent,
    Command,
}

/// What a click on a piece of work in the details opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opens {
    Thread(String),
    Item(String),
    Nothing,
}

/// A task or command that still works for the thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
    pub kind: Kind,
    /// Its own words for what it does, on one line; empty when it has none.
    pub label: String,
    /// The thread waits for it to answer, rather than leaving it running.
    pub holds: bool,
    /// Unix milliseconds.
    pub started_at: Option<i64>,
    /// What it said last.
    pub activity: Option<String>,
    pub updated_at: String,
    pub opens: Opens,
}

impl Work {
    fn shown_label(&self) -> String {
        if !self.label.is_empty() {
            return self.label.clone();
        }
        match self.kind {
            Kind::Task => m::delegation_task(),
            Kind::Subagent => m::subagent(),
            Kind::Command => m::background_task(),
        }
    }
}

/// How the row reads: "Waiting · Fix CI", or "Waiting on 2 tasks and 1 command", and under
/// it what the work last said.
#[derive(Debug, PartialEq, Eq)]
pub struct Shown {
    /// Before the label of the only piece of work, when it has one.
    pub status: Option<String>,
    pub title: String,
    pub description: Option<String>,
}

fn status_word(holds: bool) -> String {
    if holds {
        m::background_waiting()
    } else {
        m::background_running()
    }
}

fn joined(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [first, last] => m::list_of_two(first, last),
        [rest @ .., last] => m::list_of_many(last, rest.join(", ")),
    }
}

/// How `work`, sorted by kind, reads in the row; `None` when nothing works.
pub fn present(work: &[Work]) -> Option<Shown> {
    let waiting = work.iter().any(|work| work.holds);
    match work {
        [] => None,
        [only] => {
            let (status, title) = if only.label.is_empty() {
                let title = match (only.kind, waiting) {
                    (Kind::Task, _) => m::pending_waiting_on_task(),
                    (Kind::Subagent, _) => m::pending_waiting_on_subagent(),
                    (Kind::Command, true) => m::pending_waiting_on_command(),
                    (Kind::Command, false) => m::pending_running_command(),
                };
                (None, title)
            } else {
                (Some(status_word(waiting)), only.label.clone())
            };
            Some(Shown {
                status,
                title,
                description: only.activity.clone(),
            })
        }
        _ => {
            let groups: Vec<String> = [Kind::Task, Kind::Subagent, Kind::Command]
                .into_iter()
                .filter_map(|kind| {
                    let count = work.iter().filter(|work| work.kind == kind).count();
                    (count > 0).then(|| match kind {
                        Kind::Task => m::pending_tasks(count),
                        Kind::Subagent => m::pending_subagents(count),
                        Kind::Command => m::pending_commands(count),
                    })
                })
                .collect();
            let groups = joined(&groups);
            let newest = work
                .iter()
                .filter(|work| work.activity.is_some())
                .max_by(|a, b| a.updated_at.cmp(&b.updated_at));
            let description = match newest {
                Some(newest) => m::pending_activity(
                    newest.activity.clone().unwrap_or_default(),
                    newest.shown_label(),
                ),
                None => joined(&work.iter().map(Work::shown_label).collect::<Vec<_>>()),
            };
            Some(Shown {
                status: None,
                title: if waiting {
                    m::pending_waiting_on(groups)
                } else {
                    m::pending_running(groups)
                },
                description: Some(description),
            })
        }
    }
}

fn millis_of(time: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|time| time.with_timezone(&Utc).timestamp_millis())
}

/// The tasks `thread` delegated that still work for it and the commands its agent left
/// running, in the row's order.
pub fn pending_work(
    thread: &ThreadState,
    background: Option<&ThreadBackgroundTasks>,
    board: Option<&TaskBoard>,
) -> Vec<Work> {
    let tasks = board.into_iter().flat_map(|board| {
        board
            .pending(&thread.thread_id)
            .into_iter()
            .map(|task| Work {
                kind: Kind::Task,
                label: row_line(&task.title),
                holds: true,
                started_at: millis_of(&task.created_at),
                activity: board.preview(&task.id).filter(|text| !text.is_empty()),
                updated_at: task.updated_at.clone(),
                opens: Opens::Thread(task.id.clone()),
            })
    });
    let commands = background.into_iter().flat_map(|background| {
        background.tasks.iter().map(|task| {
            let subagent = task.tool_call_id.as_deref().is_some_and(|id| {
                thread.items.iter().any(|item| {
                    item.id == id
                        && matches!(&item.content, ItemContent::ToolCall { name, .. } if is_subagent(name))
                })
            });
            Work {
                kind: if subagent {
                    Kind::Subagent
                } else {
                    Kind::Command
                },
                label: if subagent {
                    row_line(&task.description)
                } else {
                    running_title(&background.thread_id, &task.task_id, &task.description)
                        .to_string()
                },
                holds: subagent || background.waiting,
                started_at: Some(task.started_at as i64),
                activity: None,
                updated_at: String::new(),
                opens: task
                    .tool_call_id
                    .clone()
                    .map_or(Opens::Nothing, Opens::Item),
            }
        })
    });
    let mut work: Vec<Work> = tasks.chain(commands).collect();
    work.sort_by_key(|work| work.kind);
    work
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// The row: what works and what it said last, how long the only one has, the details of each,
/// and Stop, which stops the thread as a whole while it is `stopping` no more.
pub fn pending_row(
    thread: &ThreadState,
    background: Option<&ThreadBackgroundTasks>,
    stopping: bool,
    view: WeakEntity<TranscriptView>,
    colors: &Colors,
    cx: &App,
) -> AnyElement {
    let workspace = crate::markdown::workspace(cx);
    let board = workspace
        .as_ref()
        .map(|workspace| TaskBoard::new(workspace.read(cx)));
    let work = pending_work(thread, background, board.as_ref());
    let Some(shown) = present(&work) else {
        return div().into_any_element();
    };
    let icon = if work.iter().all(|work| work.kind == Kind::Command) {
        IconName::SquareTerminal
    } else if work.iter().any(|work| work.kind == Kind::Task) {
        IconName::GitFork
    } else {
        IconName::Bot
    };
    let since = match work.as_slice() {
        [only] => only.started_at,
        _ => None,
    };
    let dot = || div().flex_none().child("·");
    let stop_view = view.clone();
    div()
        .debug_selector(|| "pending-work".into())
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(colors.muted_foreground)
        .child(Icon::new(icon).size_4().flex_none())
        .when_some(shown.status, |row, status| {
            row.child(div().flex_none().child(status)).child(dot())
        })
        .child(
            div()
                .debug_selector(|| "pending-work-title".into())
                .flex_shrink_0()
                .max_w(relative(0.5))
                .truncate()
                .text_color(colors.foreground.opacity(0.8))
                .child(shown.title),
        )
        .when_some(shown.description, |row, description| {
            row.child(dot()).child(
                div()
                    .debug_selector(|| "pending-work-description".into())
                    .min_w_0()
                    .truncate()
                    .child(description),
            )
        })
        .when_some(since, |row, since| {
            row.child(dot())
                .child(div().flex_none().child(elapsed(now_millis() - since)))
        })
        .child(details(work, view))
        .child(
            div().debug_selector(|| "pending-work-stop".into()).child(
                Button::new("pending-work-stop")
                    .label(if stopping {
                        m::stopping()
                    } else {
                        m::background_task_stop()
                    })
                    .size(ButtonSize::Xs)
                    .variant(ButtonVariant::Ghost)
                    .disabled(stopping)
                    .on_click(move |_, _, cx| {
                        stop_view
                            .update(cx, |view, cx| view.stop_pending_work(cx))
                            .ok();
                    }),
            ),
        )
        .into_any_element()
}

const DETAILS_MAX_WIDTH: Pixels = px(420.);

/// Each piece of work, with whether the thread waits for it and since when; a task opens its thread, a
/// command or subagent shows where it started.
fn details(work: Vec<Work>, view: WeakEntity<TranscriptView>) -> AnyElement {
    div()
        .debug_selector(|| "pending-work-details".into())
        .child(
            Popover::new("pending-work-details")
                .side(Side::Top)
                .align(Align::End)
                .max_w(DETAILS_MAX_WIDTH)
                .trigger(|open| {
                    Button::new("pending-work-details-trigger")
                        .label(m::pending_details())
                        .size(ButtonSize::Xs)
                        .variant(ButtonVariant::Ghost)
                        .selected(open)
                })
                .menu(move |menu, _, _| {
                    let now = now_millis();
                    let options = work.into_iter().enumerate().map(|(index, work)| {
                        let view = view.clone();
                        let opens = work.opens.clone();
                        let status = match work.started_at {
                            Some(since) => {
                                format!("{} · {}", status_word(work.holds), elapsed(now - since))
                            }
                            None => status_word(work.holds),
                        };
                        MenuOption::new(("pending-work-item", index), work.shown_label())
                            .icon(match work.kind {
                                Kind::Task => IconName::GitFork,
                                Kind::Subagent => IconName::Bot,
                                Kind::Command => IconName::SquareTerminal,
                            })
                            .when(work.kind == Kind::Command, MenuOption::mono)
                            .shortcut(status)
                            .disabled(opens == Opens::Nothing)
                            .on_select(move |_, cx| match &opens {
                                Opens::Thread(id) => {
                                    if let Some(workspace) = crate::markdown::workspace(cx) {
                                        workspace.update(cx, |workspace, cx| {
                                            workspace.open_thread(id, cx)
                                        });
                                    }
                                }
                                Opens::Item(id) => {
                                    view.update(cx, |view, cx| view.reveal(id, cx)).ok();
                                }
                                Opens::Nothing => {}
                            })
                    });
                    menu.heading(m::pending_details_heading()).items(options)
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod tests {
    use super::{Kind, Opens, Shown, Work, present};

    fn work(kind: Kind, label: &str, holds: bool) -> Work {
        Work {
            kind,
            label: label.into(),
            holds,
            started_at: None,
            activity: None,
            updated_at: String::new(),
            opens: Opens::Nothing,
        }
    }

    #[test]
    fn one_piece_of_work_reads_as_its_label_and_what_it_said_last() {
        let mut task = work(Kind::Task, "Fix CI", true);
        task.activity = Some("Reading the logs".into());
        assert_eq!(
            present(&[task]),
            Some(Shown {
                status: Some("Waiting".into()),
                title: "Fix CI".into(),
                description: Some("Reading the logs".into()),
            })
        );
        assert_eq!(
            present(&[work(Kind::Command, "bun run dev", false)]),
            Some(Shown {
                status: Some("Running".into()),
                title: "bun run dev".into(),
                description: None,
            })
        );
        assert_eq!(
            present(&[work(Kind::Task, "", true)]).map(|shown| shown.title),
            Some("Waiting on a task".into())
        );
        assert_eq!(present(&[]), None);
    }

    #[test]
    fn several_read_as_counts_and_wait_while_any_holds() {
        let mut fix = work(Kind::Task, "Fix CI", true);
        fix.activity = Some("Pushed".into());
        fix.updated_at = "2026-11-20T10:00:02Z".into();
        let mut docs = work(Kind::Task, "Docs", true);
        docs.activity = Some("Writing".into());
        docs.updated_at = "2026-11-20T10:00:01Z".into();
        let server = work(Kind::Command, "bun run dev", false);
        assert_eq!(
            present(&[fix, docs.clone(), server.clone()]),
            Some(Shown {
                status: None,
                title: "Waiting on 2 tasks and 1 command".into(),
                description: Some("Fix CI: Pushed".into()),
            })
        );
        let watcher = work(Kind::Command, "", false);
        assert_eq!(
            present(&[server, watcher]),
            Some(Shown {
                status: None,
                title: "Running 2 commands".into(),
                description: Some("bun run dev and Background task".into()),
            })
        );
    }
}
