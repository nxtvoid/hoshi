//! The issues of the threads, as the tracker the user connected last told: a chip and its card
//! in the header, and the pieces the side panel shows them with.

mod card;
mod parts;

pub use card::chip;
pub use parts::{error_message, external_button, key_and_kind, kind_icon, moves_menu, status_mark};

use crate::state::Workspace;
use gpui_kit::*;
use hoshi_core::{IssueAction, IssueDetail, TrackerAccount};
use hoshi_engine::Engine;
use std::collections::HashMap;
use std::sync::Arc;

/// What is known of an issue.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub detail: Option<IssueDetail>,
    /// Why the last read or change failed, until the next one.
    pub error: Option<String>,
    pub reading: bool,
    /// A change is on its way to the tracker.
    pub changing: bool,
}

/// What a thread's issue is looked up by.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Followed {
    thread_id: String,
    branch: Option<String>,
    pull_request: Option<String>,
}

pub struct Issues {
    engine: Arc<Engine>,
    account: Option<TrackerAccount>,
    /// The open thread, as its issue was last looked up.
    followed: Option<Followed>,
    /// Each thread's issue, by thread id, once looked up.
    keys: HashMap<String, String>,
    issues: HashMap<String, Shown>,
    /// Counts the changes of account, so an answer for the previous one is let go.
    generation: usize,
}

impl Issues {
    pub fn new(engine: Arc<Engine>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            engine,
            account: None,
            followed: None,
            keys: HashMap::new(),
            issues: HashMap::new(),
            generation: 0,
        };
        this.reload_account(cx);
        this
    }

    pub fn account(&self) -> Option<&TrackerAccount> {
        self.account.as_ref()
    }

    pub fn key_of(&self, thread_id: &str) -> Option<&str> {
        self.account.as_ref()?;
        self.keys.get(thread_id).map(String::as_str)
    }

    pub fn shown(&self, key: &str) -> Shown {
        self.issues.get(key).cloned().unwrap_or_default()
    }

    /// Another account reads the issues, or none: nothing read with the last one stays.
    pub fn reload_account(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let account = cx
                .background_spawn(async move { engine.issue_account() })
                .await;
            this.update(cx, |this, cx| {
                if this.account != account {
                    this.keys.clear();
                    this.issues.clear();
                    this.generation += 1;
                }
                this.account = account;
                this.look_up(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Keeps up with the open thread, whose issue can change with its branch.
    fn follow(&mut self, followed: Option<Followed>, cx: &mut Context<Self>) {
        if self.followed != followed {
            self.followed = followed;
            self.look_up(cx);
        }
    }

    /// The thread is on another issue, or on none.
    pub fn thread_changed(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        if self
            .followed
            .as_ref()
            .is_some_and(|followed| followed.thread_id == thread_id)
        {
            self.look_up(cx);
        } else if self.keys.remove(thread_id).is_some() {
            cx.notify();
        }
    }

    fn look_up(&mut self, cx: &mut Context<Self>) {
        let Some(followed) = self.followed.clone().filter(|_| self.account.is_some()) else {
            return;
        };
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let id = followed.thread_id.clone();
            let found = cx
                .background_spawn(async move { engine.thread_issue(&id) })
                .await;
            this.update(cx, |this, cx| {
                if this.followed.as_ref() != Some(&followed) || this.account.is_none() {
                    return;
                }
                match found {
                    Ok(Some(key)) => {
                        this.keys.insert(followed.thread_id, key.clone());
                        this.read(&key, false, cx);
                    }
                    Ok(None) => {
                        this.keys.remove(&followed.thread_id);
                    }
                    Err(error) => eprintln!("hoshi: couldn't tell the thread's issue: {error}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reads the issue, unless it was in the last minute and `fresh` isn't asked.
    pub fn read(&mut self, key: &str, fresh: bool, cx: &mut Context<Self>) {
        let shown = self.issues.entry(key.to_owned()).or_default();
        if shown.reading {
            return;
        }
        shown.reading = true;
        cx.notify();
        let (engine, key) = (self.engine.clone(), key.to_owned());
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let asked = key.clone();
            let read = cx
                .background_spawn(async move { engine.issue(&asked, fresh) })
                .await;
            this.update(cx, |this, cx| {
                let Some(shown) = this.of_generation(generation, &key) else {
                    return;
                };
                shown.reading = false;
                match read {
                    Ok(detail) => {
                        shown.detail = Some(detail);
                        shown.error = None;
                    }
                    Err(error) => shown.error = Some(error_message(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Changes the issue, one change at a time; whether the tracker took it.
    pub fn act(&mut self, key: &str, action: IssueAction, cx: &mut Context<Self>) -> Task<bool> {
        let shown = self.issues.entry(key.to_owned()).or_default();
        if shown.changing {
            return Task::ready(false);
        }
        shown.changing = true;
        shown.error = None;
        cx.notify();
        let (engine, key) = (self.engine.clone(), key.to_owned());
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let asked = key.clone();
            let changed = cx
                .background_spawn(async move { engine.act_on_issue(&asked, &action) })
                .await;
            this.update(cx, |this, cx| {
                let Some(shown) = this.of_generation(generation, &key) else {
                    return false;
                };
                shown.changing = false;
                let took = changed.is_ok();
                match changed {
                    Ok(detail) => shown.detail = Some(detail),
                    Err(error) => shown.error = Some(error_message(&error)),
                }
                cx.notify();
                took
            })
            .unwrap_or(false)
        })
    }

    fn of_generation(&mut self, generation: usize, key: &str) -> Option<&mut Shown> {
        self.issues
            .get_mut(key)
            .filter(|_| self.generation == generation)
    }

    pub fn receive(&mut self, detail: IssueDetail, cx: &mut Context<Self>) {
        if let Some(shown) = self.issues.get_mut(&detail.issue.key) {
            shown.detail = Some(detail);
            cx.notify();
        }
    }

    pub fn dismiss_error(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(shown) = self.issues.get_mut(key) {
            shown.error = None;
            cx.notify();
        }
    }
}

/// Keeps the issues up with the thread `workspace` has open.
pub fn follow(workspace: &Entity<Workspace>, cx: &mut App) {
    cx.observe(workspace, |workspace, cx| {
        let shown = workspace.read(cx);
        let followed = shown
            .open_thread_id(cx)
            .and_then(|id| shown.model.thread(&id))
            .map(|thread| Followed {
                thread_id: thread.id.clone(),
                branch: thread.branch.clone(),
                pull_request: shown
                    .pull_requests
                    .get(&thread.id)
                    .map(|pull_request| pull_request.title.clone()),
            });
        let issues = shown.issues.clone();
        issues.update(cx, |issues, cx| issues.follow(followed, cx));
    })
    .detach();
}

#[cfg(test)]
mod tests;
