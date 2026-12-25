use super::frame::{Entry, Frame, Group, Row, Target};
use super::{Palette, PaletteEvent};
use crate::m;
use crate::sections::View;
use gpui_kit::{App, AppContext as _, Context, Task};
use hoshi_core::{Command, CommandError, Issue, ThreadWorkspace, issue_branch};
use std::time::Duration;

const SEARCH_DELAY: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct IssueSearch {
    /// Each with whether the project has a thread on it; `None` until the first search answers.
    results: Option<Vec<(Issue, bool)>>,
    error: Option<String>,
    /// What shows still answers the query before.
    pub(super) searching: bool,
    task: Option<Task<()>>,
}

fn start_error_message(error: &CommandError) -> String {
    match error {
        CommandError::WorktreeFailed { detail } => m::issue_thread_failed(detail),
        CommandError::NotAGitRepository { .. } => m::error_not_a_git_repository(),
        error => crate::issues::error_message(error),
    }
}

impl Palette {
    pub(super) fn search_issues(&mut self, cx: &mut Context<Self>) {
        let Some(project_id) = self.selected_project(cx) else {
            return;
        };
        let engine = self.workspace.read(cx).engine.clone();
        let query = self.query.clone();
        self.issues.searching = true;
        self.issues.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = cx
                .background_spawn(async move {
                    let found = engine.search_issues(&query)?;
                    Ok::<_, CommandError>(
                        found
                            .into_iter()
                            .map(|issue| {
                                let thread = engine.thread_on_issue(&project_id, &issue.key);
                                (issue, thread.is_some())
                            })
                            .collect(),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.issues.searching = false;
                match found {
                    Ok(found) => {
                        this.issues.results = Some(found);
                        this.issues.error = None;
                    }
                    Err(error) => {
                        this.issues.results = Some(Vec::new());
                        this.issues.error = Some(start_error_message(&error));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn issues_frame(&self, _: &App) -> Frame {
        let entries: Vec<Entry> = self
            .issues
            .results
            .iter()
            .flatten()
            .map(|(issue, existing)| {
                Entry::new(
                    format!("issue:{}", issue.key),
                    Target::Issue(Box::new(issue.clone())),
                    Row::Issue {
                        issue: Box::new(issue.clone()),
                        existing: *existing,
                    },
                )
            })
            .collect();
        let groups = if entries.is_empty() {
            Vec::new()
        } else if self.query.trim().is_empty() {
            vec![Group::new(m::palette_own_issues(), entries)]
        } else {
            vec![Group::new(m::palette_issues(), entries)]
        };
        let empty = match (&self.issues.results, &self.issues.error) {
            (None, _) => Some(m::loading_issues()),
            (Some(_), Some(_)) => None,
            (Some(_), None) => Some(m::no_open_issues()),
        };
        let mut frame = Frame::new(groups, empty);
        frame.status = self.issues.error.clone();
        frame
    }

    /// Opens the issue's thread, or starts one in a worktree on a branch named after it, with
    /// what to ask already written.
    pub(super) fn start_from_issue(&mut self, key: String, issue: Issue, cx: &mut Context<Self>) {
        let Some(project_id) = self.selected_project(cx) else {
            return;
        };
        let workspace = self.workspace.read(cx);
        let choices = workspace.new_thread_choices(Some(&project_id));
        let engine = workspace.engine.clone();
        let new_id = uuid::Uuid::new_v4().to_string();
        let create = Command::ThreadCreate {
            thread_id: new_id.clone(),
            project_id: Some(project_id.clone()),
            title: format!("{} {}", issue.key, issue.title),
            workspace: ThreadWorkspace::NamedWorktree {
                branch: issue_branch(&issue.key, &issue.title),
            },
            provider: choices.model.provider.clone(),
            model: choices.model.model.clone(),
            effort: choices.model.effort,
            fast_mode: choices.model.fast_mode,
            ultracode: choices.model.ultracode,
            access_mode: choices.access_mode,
            plan_mode: choices.plan_mode,
        };
        let prompt = m::issue_start_prompt(&issue.key, &issue.title);
        self.busy = Some(key);
        self.issues.error = None;
        cx.notify();
        let project = project_id.clone();
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_spawn(async move {
                    if let Some(thread_id) = engine.thread_on_issue(&project_id, &issue.key) {
                        return Ok((thread_id, false));
                    }
                    engine.dispatch(create)?;
                    if let Err(error) = engine.link_issue(&new_id, Some(&issue.key)) {
                        eprintln!("hoshi: didn't link {} to its thread: {error}", issue.key);
                    }
                    Ok::<_, CommandError>((new_id, true))
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = None;
                match opened {
                    Ok((thread_id, new)) => {
                        cx.emit(PaletteEvent::ShowView {
                            view: View::Project,
                            project_id: Some(project),
                        });
                        this.workspace.update(cx, |workspace, cx| {
                            if new {
                                workspace.set_draft(
                                    &crate::drafts::key(Some(&thread_id), None),
                                    crate::drafts::Draft::from_text(&prompt),
                                    cx,
                                );
                            }
                            workspace.open_thread(&thread_id, cx)
                        });
                        this.close(cx);
                    }
                    Err(error) => this.issues.error = Some(start_error_message(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
