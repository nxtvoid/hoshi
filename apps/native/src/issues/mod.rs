//! The issues of the threads, as the tracker the user connected last told: a chip and its card
//! in the header, and the pieces the side panel shows them with.

mod card;
mod parts;

pub use card::chip;
pub use parts::{
    error_message, external_button, key_and_kind, kind_icon, moves_menu, stage_color, status_tag,
    watching_mark,
};

use crate::state::Workspace;
use gpui_kit::*;
use hoshi_core::{IssueAction, IssueDetail, TrackerAccount};
use hoshi_engine::Engine;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The least between two looks at an issue that no one asked for.
const REFRESH_AFTER: Duration = Duration::from_secs(5);
/// The same once one failed, as without a connection or past the tracker's limit.
const REFRESH_AFTER_FAILURE: Duration = Duration::from_secs(2 * 60);

/// An issue to show for a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadIssue {
    pub key: String,
    /// The thread works on it, so the panel can show it.
    pub own: bool,
    /// The thread's agent waits for comments on it.
    pub watched: bool,
}

/// What is known of an issue.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub detail: Option<IssueDetail>,
    /// Why the last read or change failed, until the next one.
    pub error: Option<String>,
    pub reading: bool,
    /// A change is on its way to the tracker.
    pub changing: bool,
    refresh_from: Option<Instant>,
}

/// A text being written in a box of its own, beside the one for a new comment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Writing {
    Description,
    /// An answer in the thread that comment starts.
    Reply(String),
    /// The signed-in account's comment of that id, rewritten.
    Edit(String),
}

/// What was being written about an issue when its panel closed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    pub comment: String,
    pub to_customer: bool,
    pub title: Option<String>,
    pub writings: HashMap<Writing, String>,
}

impl Draft {
    /// Lets go of what `action` sent.
    fn sent(&mut self, action: &IssueAction) {
        match action {
            IssueAction::Comment { reply_to: None, .. } => {
                self.comment.clear();
                self.to_customer = false;
            }
            IssueAction::Edit { title, description } => {
                if title.is_some() {
                    self.title = None;
                }
                if description.is_some() {
                    self.writings.remove(&Writing::Description);
                }
            }
            action => {
                if let Some(writing) = written_in(action) {
                    self.writings.remove(&writing);
                }
            }
        }
    }
}

/// The box whose text `action` sends, but for the title's and the new comment's.
pub fn written_in(action: &IssueAction) -> Option<Writing> {
    match action {
        IssueAction::Comment {
            reply_to: Some(id), ..
        } => Some(Writing::Reply(id.clone())),
        IssueAction::EditComment { id, .. } => Some(Writing::Edit(id.clone())),
        IssueAction::Edit {
            description: Some(_),
            ..
        } => Some(Writing::Description),
        _ => None,
    }
}

/// The tracker took a change to the issue `key`.
pub struct Taken {
    pub key: String,
    pub action: IssueAction,
}

impl EventEmitter<Taken> for Issues {}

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
    /// The engine's number for that account; see [`Engine::issue_account`].
    account_number: u64,
    /// Looks up the open thread's issue; another look takes its place.
    look_up: Option<[Task<()>; 2]>,
    /// The open thread, as its issue was last looked up.
    followed: Option<Followed>,
    /// Each thread's issue, by thread id, once looked up.
    keys: HashMap<String, String>,
    /// The issue each thread's agent waits for comments on, by thread id, once looked up.
    watched: HashMap<String, String>,
    issues: HashMap<String, Shown>,
    /// By issue, until its panel shows again.
    drafts: HashMap<String, Draft>,
    /// Counts the changes of account, so an answer for the previous one is let go.
    generation: usize,
}

impl Issues {
    pub fn new(engine: Arc<Engine>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            engine,
            account: None,
            account_number: 0,
            look_up: None,
            followed: None,
            keys: HashMap::new(),
            watched: HashMap::new(),
            issues: HashMap::new(),
            drafts: HashMap::new(),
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

    /// The issue the thread works on, then the one its agent watches when it is another.
    pub fn of_thread(&self, thread_id: &str) -> Vec<ThreadIssue> {
        if self.account.is_none() {
            return Vec::new();
        }
        let own = self.keys.get(thread_id);
        let watched = self.watched.get(thread_id);
        let other = watched.filter(|key| own != Some(*key));
        own.into_iter()
            .chain(other)
            .map(|key| ThreadIssue {
                key: key.clone(),
                own: own == Some(key),
                watched: watched == Some(key),
            })
            .collect()
    }

    pub fn shown(&self, key: &str) -> Shown {
        self.issues.get(key).cloned().unwrap_or_default()
    }

    /// Opens an issue the panel can't show, as it isn't its thread's, in the browser.
    pub fn browse(issues: &Entity<Self>, key: &str, cx: &mut App) {
        let known = issues.read(cx);
        let url = match (known.shown(key).detail, known.account()) {
            (Some(detail), _) => detail.issue.url,
            (None, Some(account)) => format!("https://{}/browse/{key}", account.site),
            (None, None) => return,
        };
        cx.open_url(&url);
    }

    pub fn generation(&self) -> usize {
        self.generation
    }

    pub fn draft(&self, key: &str) -> Draft {
        self.drafts.get(key).cloned().unwrap_or_default()
    }

    /// Keeps what was being written about an issue with the account of `generation`.
    pub fn keep_draft(&mut self, key: &str, generation: usize, draft: Draft) {
        if generation != self.generation {
            return;
        }
        if draft == Draft::default() {
            self.drafts.remove(key);
        } else {
            self.drafts.insert(key.to_owned(), draft);
        }
    }

    /// Another account reads the issues, or none: nothing read with the last one stays.
    pub fn reload_account(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let (number, account) = cx
                .background_spawn(async move { engine.issue_account() })
                .await;
            this.update(cx, |this, cx| this.connected(number, account, cx))
                .ok();
        })
        .detach();
    }

    fn connected(&mut self, number: u64, account: Option<TrackerAccount>, cx: &mut Context<Self>) {
        if number < self.account_number {
            return;
        }
        if self.account != account {
            self.keys.clear();
            self.watched.clear();
            self.issues.clear();
            self.drafts.clear();
            self.generation += 1;
        }
        self.account = account;
        self.account_number = number;
        self.look_up(cx);
        cx.notify();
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
        } else {
            let own = self.keys.remove(thread_id);
            let watched = self.watched.remove(thread_id);
            if own.or(watched).is_some() {
                cx.notify();
            }
        }
    }

    fn look_up(&mut self, cx: &mut Context<Self>) {
        self.look_up = None;
        let Some(followed) = self.followed.clone().filter(|_| self.account.is_some()) else {
            return;
        };
        let engine = self.engine.clone();
        let (asked, id) = (engine.clone(), followed.thread_id.clone());
        let watched = cx.spawn(async move |this, cx| {
            let thread_id = id.clone();
            let watched = cx
                .background_spawn(async move { asked.watched_issue(&id) })
                .await;
            this.update(cx, |this, cx| {
                match watched {
                    Some(key) => {
                        this.watched.insert(thread_id, key.clone());
                        this.read(&key, false, cx);
                    }
                    None => {
                        this.watched.remove(&thread_id);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        let own = cx.spawn(async move |this, cx| {
            let id = followed.thread_id.clone();
            let found = cx
                .background_spawn(async move { engine.thread_issue(&id) })
                .await;
            this.update(cx, |this, cx| {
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
        });
        self.look_up = Some([own, watched]);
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
                    Err(error) => {
                        shown.error = Some(error_message(&error));
                        shown.refresh_from = Some(cx.background_executor().now() + REFRESH_AFTER);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Looks whether the issue changed in the tracker, or tries again to read one that never
    /// was. A failure stays quiet: what was read last still shows.
    pub fn refresh(&mut self, key: &str, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(shown) = self.issues.get_mut(key).filter(|shown| {
            !shown.reading && !shown.changing && shown.refresh_from.is_none_or(|from| from <= now)
        }) else {
            return;
        };
        shown.reading = true;
        let (engine, key) = (self.engine.clone(), key.to_owned());
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let asked = key.clone();
            let read = cx
                .background_spawn(async move { engine.issue(&asked, true) })
                .await;
            this.update(cx, |this, cx| {
                let now = cx.background_executor().now();
                let Some(shown) = this.of_generation(generation, &key) else {
                    return;
                };
                shown.reading = false;
                shown.refresh_from = Some(match read {
                    Ok(_) => now + REFRESH_AFTER,
                    Err(_) => now + REFRESH_AFTER_FAILURE,
                });
                if let Ok(detail) = read {
                    this.receive(detail, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Looks again at the open thread's issue, as when the user comes back to the window.
    pub fn refresh_open(&mut self, cx: &mut Context<Self>) {
        let Some(followed) = &self.followed else {
            return;
        };
        for issue in self.of_thread(&followed.thread_id) {
            self.refresh(&issue.key, cx);
        }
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
            let (asked, sent) = (key.clone(), action.clone());
            let changed = cx
                .background_spawn(async move { engine.act_on_issue(&asked, &sent) })
                .await;
            this.update(cx, |this, cx| {
                let Some(shown) = this.of_generation(generation, &key) else {
                    return false;
                };
                shown.changing = false;
                let took = changed.is_ok();
                let mut unread = false;
                match changed {
                    Ok(Some(detail)) => shown.detail = Some(detail),
                    Ok(None) => {
                        shown.refresh_from = None;
                        unread = true;
                    }
                    Err(error) => shown.error = Some(error_message(&error)),
                }
                if unread {
                    this.refresh(&key, cx);
                }
                if took {
                    if let Some(draft) = this.drafts.get_mut(&key) {
                        draft.sent(&action);
                    }
                    cx.emit(Taken { key, action });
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

    /// Takes in what the engine says of an issue, which can arrive after its account is gone.
    pub fn told(&mut self, account: u64, detail: IssueDetail, cx: &mut Context<Self>) {
        if account >= self.account_number {
            self.receive(detail, cx);
        }
    }

    fn receive(&mut self, detail: IssueDetail, cx: &mut Context<Self>) {
        if let Some(shown) = self.issues.get_mut(&detail.issue.key)
            && shown.detail.as_ref() != Some(&detail)
        {
            if shown.detail.is_none() {
                shown.error = None;
            }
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
