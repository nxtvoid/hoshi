//! What agents of threads on Bitbucket read and do on pull requests and their Pipelines, with
//! the user's stored credentials, which they never see. On GitHub, agents use `gh`.

use crate::agent_repository::Moment;
use crate::agent_repository::full_name;
use crate::pull_request_link::same_repository;
use crate::pull_request_tool::{agent_error, text};
use crate::{State, confirm_thread_origin, git, lock, refresh_thread_origin};
use crate::{comment_images, image_requests};
use hoshi_core::{
    AccessMode, ChecksState, DiffPlace, DiffSide, ForgeKind, MergeMethod, PullRequest,
    PullRequestAction, PullRequestCheck, PullRequestDetail, PullRequestState, ReviewThread,
    ReviewerCandidate,
};
use hoshi_forge::{Forge, ForgeError, PullRequestConversation, RepositoryRef};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, Weak};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

const READ: &str = "pull_request_read";
const ACT: &str = "pull_request_act";
const LOGS: &str = "pipeline_logs";
const RERUN: &str = "pipeline_rerun";
const IMAGES: &str = "pull_request_images";

const LISTED_THREADS: usize = 50;
const COMMENT_CHARS: usize = 4_000;
const DESCRIPTION_CHARS: usize = 8_000;
const LOG_LINES: u64 = 200;
/// People one refusal names.
const LISTED_PEOPLE: usize = 10;
const MAX_LOG_LINES: u64 = 1_000;
/// Checks whose logs one call reads.
const LOGGED_CHECKS: usize = 3;

pub(crate) fn is_tool(tool: &str) -> bool {
    matches!(tool, READ | ACT | LOGS | RERUN | IMAGES)
}

/// The tools as agents see them.
pub(crate) fn definitions() -> Vec<Value> {
    let number = json!({ "type": "integer", "description": "Defaults to this thread's." });
    vec![
        json!({
            "name": READ,
            "description": "Read a Bitbucket pull request: description, checks, open tasks, what holds its merge, and unresolved comment threads in full with their ids.",
            "inputSchema": { "type": "object", "properties": {
                "number": number,
                "resolved": { "type": "boolean", "description": "Resolved threads too." },
            } },
        }),
        json!({
            "name": ACT,
            "description": "Act on a Bitbucket pull request as the user: comment (body, and path with line for one on the diff); reply (id of a thread, body); resolve or reopen (id of a thread); complete_task (id); edit (title, body: the description). Only when the user asks for it: ready (out of draft), draft (back to it), add_reviewer and remove_reviewer (reviewer), approve, request_changes, decline, merge.",
            "inputSchema": { "type": "object", "properties": {
                "action": { "type": "string", "enum": ["comment", "reply", "resolve", "reopen", "complete_task", "edit", "ready", "draft", "add_reviewer", "remove_reviewer", "approve", "request_changes", "decline", "merge"] },
                "id": { "type": "string" },
                "reviewer": { "type": "string", "description": "Name, @login or id." },
                "title": { "type": "string" },
                "path": { "type": "string" },
                "line": { "type": "integer", "description": "In the new file." },
                "body": { "type": "string", "description": "Markdown." },
                "method": { "type": "string", "enum": ["merge", "squash", "rebase", "fastForward"], "description": "For merge; the branch's default without it." },
                "head": { "type": "string", "description": "For approve and merge: the head commit you read." },
                "number": number,
            }, "required": ["action"] },
        }),
        json!({
            "name": LOGS,
            "description": "The end of the logs of the steps that failed in a pull request's Bitbucket Pipelines.",
            "inputSchema": { "type": "object", "properties": {
                "check": { "type": "string", "description": "A check's name; every failing one without it." },
                "lines": { "type": "integer", "description": "200 by default, at most 1000." },
                "number": number,
            } },
        }),
        json!({
            "name": RERUN,
            "description": "Run a pull request's failed Bitbucket Pipelines again, whole, on the same commit. For a flaky failure; a fix runs them when pushed.",
            "inputSchema": { "type": "object", "properties": {
                "check": { "type": "string", "description": "A check's name; every failing one without it." },
                "number": number,
            } },
        }),
        json!({
            "name": IMAGES,
            "description": "Ask the user, in a card they paste into, for images of a Bitbucket pull request's comments, shown as [image <id>] in pull_request_read: Bitbucket gives them to nobody else. Waits. Only when a comment you have to act on or explain can't be understood from its text and the code; pass just those images.",
            "inputSchema": { "type": "object", "properties": {
                "images": { "type": "array", "items": { "type": "string" }, "description": "Image ids." },
                "number": number,
            }, "required": ["images"] },
        }),
    ]
}

/// The pull request a call is about.
struct Target {
    forge: Arc<dyn Forge>,
    repository: RepositoryRef,
    number: u32,
}

impl Target {
    fn error(&self, error: &ForgeError) -> String {
        match error {
            ForgeError::NotFound => format!(
                "Bitbucket shows the user's account no pull request #{}, or nothing by that id in it, in {}/{}",
                self.number, self.repository.owner, self.repository.name
            ),
            error => agent_error(error, &self.repository),
        }
    }

    fn detail(&self) -> Result<PullRequestDetail, String> {
        self.forge
            .pull_request_detail(&self.repository, self.number)
            .map_err(|error| self.error(&error))
    }

    fn conversation(&self, comments: bool) -> Result<PullRequestConversation, String> {
        self.forge
            .pull_request_conversation(&self.repository, self.number, comments)
            .map_err(|error| self.error(&error))
    }

    /// Everyone who can review it.
    fn people(&self) -> Result<Vec<ReviewerCandidate>, String> {
        self.forge
            .reviewer_candidates(&self.repository, "")
            .map_err(|error| match error {
                ForgeError::Forbidden { scopes, .. } if !scopes.is_empty() => {
                    self.error(&ForgeError::Forbidden {
                        message: String::new(),
                        scopes,
                    })
                }
                ForgeError::NotFound | ForgeError::Forbidden { .. } => format!(
                    "Bitbucket doesn't show the user's account the members of the workspace {}, so hoshi can't tell who to ask: tell the user to add the reviewer on Bitbucket",
                    self.repository.owner
                ),
                error => self.error(&error),
            })
    }

    fn summary(&self) -> Result<PullRequest, String> {
        self.forge
            .pull_request(&self.repository, self.number)
            .map_err(|error| self.error(&error))
    }
}

/// Refuses to write once `origin` can't be read, or isn't where the agent read the target.
fn refuse_moved(shared: &Mutex<State>, caller: &str, target: &Target) -> Result<(), String> {
    confirm_thread_origin(shared, caller);
    let state = lock(shared);
    refuse_unread_origin(&state, caller)?;
    let current = state
        .pull_request_target_of(caller)
        .map(|(_, repository)| repository);
    if let Some(current) = &current {
        state.refuse_unread(caller, current, Some(target.number))?;
    }
    if current.is_none_or(|current| !same_repository(&current, &target.repository)) {
        return Err(
            "nothing was done: the thread's repository changed meanwhile. Call pull_request_read, then call again"
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn refuse_unread_origin(state: &State, caller: &str) -> Result<(), String> {
    if state.has_origin_failure_for_thread(caller) {
        return Err(
            "failed to read the repository's `origin`: check `.git/config` and try again".into(),
        );
    }
    Ok(())
}

/// What a call wants its target for.
enum Use<'a> {
    /// To read it, asked for at that moment.
    Read(&'a Moment),
    Write,
}

fn target(
    shared: &Mutex<State>,
    caller: &str,
    arguments: &Value,
    wanted: Use<'_>,
) -> Result<Target, String> {
    let write = matches!(wanted, Use::Write);
    if write {
        confirm_thread_origin(shared, caller);
    } else {
        refresh_thread_origin(shared, caller);
    }
    let (forge, repository, known, cwd) = {
        let state = lock(shared);
        if write {
            refuse_unread_origin(&state, caller)?;
        }
        let (forge, repository) = state
            .pull_request_target_of(caller)
            .filter(|(forge, _)| forge.kind() == ForgeKind::Bitbucket)
            .ok_or("this thread's repository isn't on Bitbucket: use the forge's own CLI, such as `gh`")?;
        if write {
            state.refuse_unread(caller, &repository, None)?;
        }
        (
            forge,
            repository,
            state.pull_requests.number(caller),
            state.cwd(caller),
        )
    };
    let asked = match &arguments["number"] {
        Value::Null => None,
        number => Some(
            number
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .filter(|number| *number > 0)
                .ok_or("`number` is not a pull request number")?,
        ),
    };
    let number = match asked.or(known) {
        Some(number) => number,
        None => {
            let branch = cwd
                .and_then(|cwd| git::current_branch(&cwd))
                .ok_or("this thread has no pull request: pass `number`")?;
            let found = forge
                .pull_request_for_branch(&repository, &branch)
                .map_err(|error| agent_error(&error, &repository))?;
            match found {
                Some(found) => found.number,
                None => {
                    let name = full_name(&repository);
                    if let Use::Read(asked) = wanted {
                        lock(shared).agent_read(caller, asked, &repository, None);
                    }
                    return Err(format!(
                        "{branch} has no pull request in {name}: pass `number`"
                    ));
                }
            }
        }
    };
    let target = Target {
        forge,
        repository,
        number,
    };
    if write {
        refuse_moved(shared, caller, &target)?;
    }
    Ok(target)
}

pub(crate) fn call(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let shared = weak.upgrade().ok_or("hoshi is closing")?;
    let asked = lock(&shared).agent_moment(caller);
    let reads = || Use::Read(&asked);
    match tool {
        READ => {
            let target = target(&shared, caller, arguments, reads())?;
            let answer = read(&target, arguments)?;
            lock(&shared).agent_read(caller, &asked, &target.repository, Some(target.number));
            Ok(answer)
        }
        ACT => {
            let action = Asked::from(arguments)?;
            allow(&lock(&shared), caller, &action)?;
            let target = target(&shared, caller, arguments, Use::Write)?;
            let done = act(&target, action, arguments, &|| {
                refuse_moved(&shared, caller, &target)
            });
            show_changes(&shared, caller, target.number);
            done
        }
        IMAGES => {
            let open = image_requests::cards_open_now(&mut lock(&shared), caller);
            let target = target(&shared, caller, arguments, reads())?;
            let conversation = target.conversation(image_requests::asks_for_comments(arguments))?;
            drop(shared);
            image_requests::request_images(weak, caller, &asked, open, &conversation, arguments)
        }
        LOGS => logs(&target(&shared, caller, arguments, reads())?, arguments),
        RERUN => {
            may_rerun(&lock(&shared), caller)?;
            let target = target(&shared, caller, arguments, Use::Write)?;
            let done = rerun(&target, arguments, &|| {
                refuse_moved(&shared, caller, &target)
            });
            show_changes(&shared, caller, target.number);
            done
        }
        _ => Err(format!("unknown tool {tool}")),
    }
}

/// Reads the thread's pull request again when it is the one that changed.
fn show_changes(shared: &Mutex<State>, caller: &str, number: u32) {
    let mut state = lock(shared);
    if state.pull_requests.number(caller) != Some(number) {
        return;
    }
    state.pull_request_cache.outdate(caller);
    let _ = state.pull_request_detail(caller);
    state.pull_requests.note_change(caller);
    state.wake_sync();
}

fn thread(thread: &ReviewThread) -> Value {
    let comments: Vec<Value> = thread
        .comments
        .iter()
        .map(|comment| {
            json!({
                "author": comment.author,
                "at": comment.created_at,
                "body": comment_images::mark_and_cut(&comment.id, &comment.body, COMMENT_CHARS),
            })
        })
        .collect();
    let mut shown = json!({ "id": thread.id, "comments": comments });
    if let Some(path) = &thread.path {
        shown["path"] = json!(path);
        shown["line"] = json!(thread.line);
    }
    if thread.resolved {
        shown["resolved"] = json!(true);
    }
    shown
}

fn read(target: &Target, arguments: &Value) -> Result<Value, String> {
    let summary = target.summary()?;
    let detail = target.detail()?;
    let resolved = arguments["resolved"].as_bool().unwrap_or(false);
    let (listed, left): (Vec<&ReviewThread>, Vec<&ReviewThread>) = detail
        .review_threads
        .iter()
        .partition(|thread| resolved || !thread.resolved);
    let mut answer = json!({
        "number": summary.number,
        "title": summary.title,
        "url": summary.url,
        "state": summary.state,
        "author": summary.author,
        "head": { "branch": summary.head_branch, "commit": summary.head_sha },
        "base": summary.base_branch,
        "description": comment_images::mark_and_cut(comment_images::DESCRIPTION, &detail.body, DESCRIPTION_CHARS),
        "mergeability": detail.mergeability,
        "mergeBlockers": detail.merge_blockers,
        "reviewers": detail.reviewers,
        "checks": detail.checks,
        "openTasks": detail
            .tasks
            .iter()
            .filter(|task| !task.resolved)
            .map(|task| json!({ "id": task.id, "body": task.body }))
            .collect::<Vec<_>>(),
        "threads": listed.iter().take(LISTED_THREADS).map(|each| thread(each)).collect::<Vec<_>>(),
    });
    if listed.len() > LISTED_THREADS {
        answer["threadsNotShown"] = json!(listed.len() - LISTED_THREADS);
    }
    if !left.is_empty() {
        answer["resolvedThreads"] = json!(left.len());
    }
    Ok(answer)
}

/// What an agent asked to do, before what it needs of the pull request is read.
#[derive(Debug, PartialEq)]
enum Asked {
    Ready(PullRequestAction),
    Edit {
        title: Option<String>,
        body: Option<String>,
    },
    AddReviewer(String),
    RemoveReviewer(String),
    Approve,
    Merge(Option<MergeMethod>),
}

impl Asked {
    fn from(arguments: &Value) -> Result<Self, String> {
        let id = || {
            text(arguments, "id")
                .map(str::to_owned)
                .ok_or("`id` is required: pull_request_read lists them")
        };
        let body = || {
            text(arguments, "body")
                .map(str::to_owned)
                .ok_or("`body` is empty")
        };
        Ok(Self::Ready(match text(arguments, "action") {
            Some("comment") => match (text(arguments, "path"), &arguments["line"]) {
                (None, Value::Null) => PullRequestAction::Comment { body: body()? },
                (path, line) => PullRequestAction::CommentOnLine {
                    place: DiffPlace {
                        path: path.ok_or("`line` needs its `path`")?.to_owned(),
                        line: line
                            .as_u64()
                            .and_then(|line| u32::try_from(line).ok())
                            .ok_or("`path` needs a `line`")?,
                        side: DiffSide::New,
                    },
                    body: body()?,
                    pending: false,
                },
            },
            Some("reply") => PullRequestAction::ReplyToThread {
                thread_id: id()?,
                body: body()?,
            },
            Some(action @ ("resolve" | "reopen")) => PullRequestAction::SetThreadResolved {
                thread_id: id()?,
                resolved: action == "resolve",
            },
            Some("complete_task") => PullRequestAction::SetTaskResolved {
                task_id: id()?,
                resolved: true,
            },
            Some(action @ ("ready" | "draft")) => PullRequestAction::SetDraft {
                draft: action == "draft",
            },
            Some("request_changes") => PullRequestAction::SetChangesRequested { requested: true },
            Some("decline") => PullRequestAction::SetOpen { open: false },
            Some(action @ ("add_reviewer" | "remove_reviewer")) => {
                let reviewer = text(arguments, "reviewer")
                    .filter(|name| *name != "@")
                    .map(str::to_owned)
                    .ok_or("`reviewer` is empty")?;
                return Ok(if action == "add_reviewer" {
                    Self::AddReviewer(reviewer)
                } else {
                    Self::RemoveReviewer(reviewer)
                });
            }
            Some("approve") => return Ok(Self::Approve),
            Some("edit") => {
                let title = text(arguments, "title").map(str::to_owned);
                let body = arguments["body"].as_str().map(str::to_owned);
                if title.is_none() && body.is_none() {
                    return Err("pass `title`, `body` or both".into());
                }
                return Ok(Self::Edit { title, body });
            }
            Some("merge") => {
                let method = match &arguments["method"] {
                    Value::Null => None,
                    method => Some(
                        serde_json::from_value(method.clone())
                            .map_err(|_| format!("unknown merge method {method}"))?,
                    ),
                };
                return Ok(Self::Merge(method));
            }
            _ => return Err("unknown `action`".into()),
        }))
    }

    /// A decision on the pull request that is the user's to make.
    fn decides(&self) -> bool {
        match self {
            Self::Approve | Self::Merge(_) => true,
            Self::Edit { .. } | Self::AddReviewer(_) | Self::RemoveReviewer(_) => false,
            Self::Ready(action) => matches!(
                action,
                PullRequestAction::SetOpen { .. } | PullRequestAction::SetChangesRequested { .. }
            ),
        }
    }
}

/// hoshi's tools run without asking, so what an agent would be asked about elsewhere is
/// refused where the user approves each command.
fn allow(state: &State, caller: &str, asked: &Asked) -> Result<(), String> {
    let thread = state
        .model
        .thread(caller)
        .ok_or("this thread no longer exists")?;
    if thread.plan_mode {
        return Err(
            "this thread is planning: change the pull request once the plan is approved".into(),
        );
    }
    if asked.decides() && thread.access_mode < AccessMode::Auto {
        return Err("this thread's permissions leave that to the user: tell them to do it in hoshi's pull request panel".into());
    }
    Ok(())
}

/// A run can deploy and spends the workspace's minutes, so it is asked about like a command.
fn may_rerun(state: &State, caller: &str) -> Result<(), String> {
    let thread = state
        .model
        .thread(caller)
        .ok_or("this thread no longer exists")?;
    if thread.plan_mode {
        return Err("this thread is planning: run it again once the plan is approved".into());
    }
    if thread.access_mode < AccessMode::Auto {
        return Err("this thread's permissions leave that to the user: tell them to run it again on Bitbucket".into());
    }
    Ok(())
}

/// `ready` is asked right before each change, as what is read first can take a while.
fn act(
    target: &Target,
    asked: Asked,
    arguments: &Value,
    ready: &dyn Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let at_head = || -> Result<(), String> {
        let head = target.summary()?.head_sha.unwrap_or_default();
        match text(arguments, "head") {
            Some(read) if same_commit(read, &head) => Ok(()),
            Some(_) => Err(format!(
                "the head is now {head}: read what changed, then call again with it"
            )),
            None => Err(format!(
                "pass `head`, the commit you read; it is now {head}"
            )),
        }
    };
    let decided = matches!(asked, Asked::Approve | Asked::Merge(_));
    let mut changed = None;
    let action = match asked {
        Asked::Ready(action) => action,
        Asked::Approve => {
            at_head()?;
            PullRequestAction::SetApproved { approved: true }
        }
        Asked::Merge(method) => {
            at_head()?;
            let methods = target.detail()?.merge_methods;
            let method = match method {
                Some(method) if !methods.contains(&method) => {
                    return Err(format!("the base branch allows only {}", json!(methods)));
                }
                Some(method) => method,
                None => *methods.first().ok_or("the base branch allows no merge")?,
            };
            PullRequestAction::Merge { method }
        }
        Asked::AddReviewer(name) => {
            let person = pick_person(&target.people()?, &name, "in the workspace")?;
            changed = Some(person_label(&person));
            PullRequestAction::RequestReviewers {
                ids: vec![person.id],
            }
        }
        Asked::RemoveReviewer(name) => {
            let reviewers = target
                .forge
                .reviewers(&target.repository, target.number)
                .map_err(|error| target.error(&error))?;
            let person = pick_person(&reviewers, &name, "among its reviewers")?;
            changed = Some(person_label(&person));
            PullRequestAction::RemoveReviewers {
                names: vec![person.id],
            }
        }
        Asked::Edit { title, body } => PullRequestAction::Edit {
            title: match title {
                Some(title) => title,
                None => target.summary()?.title,
            },
            body,
        },
    };
    let act = |action: &PullRequestAction| {
        let id = target.number.to_string();
        target
            .forge
            .act(&target.repository, target.number, &id, action)
            .map_err(|error| target.error(&error))
    };
    ready()?;
    act(&action)?;
    let mut answer = json!({ "done": true, "number": target.number });
    let merges = matches!(action, PullRequestAction::Merge { .. });
    let mut after = decided.then(|| target.summary());
    // The merge can land while the pull request is being read.
    if merges && matches!(&after, Some(Ok(summary)) if !summary.state.is_finished()) {
        after = Some(target.summary());
    }
    let unread = matches!(after, Some(Err(_)));
    let after = after.and_then(Result::ok);
    let state = after.as_ref().map(|summary| summary.state);
    let merged = state == Some(PullRequestState::Merged);
    let closed = state == Some(PullRequestState::Closed);
    let headless = after
        .as_ref()
        .is_some_and(|summary| summary.head_sha.is_none());
    if merges && unread {
        answer = json!({
            "number": target.number,
            "unconfirmed": "Bitbucket accepted the merge, but the pull request couldn't be read afterwards, so it isn't known whether it merged. Check with pull_request_read before telling the user, and don't merge again until then.",
        });
    } else if !merges && (unread || headless) {
        answer["warning"] = json!(
            "the pull request's head couldn't be read after approving it, so a push may have come in between: check its head with pull_request_read, and tell the user if it isn't the commit you read"
        );
    } else if merges && closed {
        answer["done"] = json!(false);
        answer["closed"] = json!(
            "the pull request was closed without merging, after Bitbucket accepted the merge: tell the user"
        );
    } else if merges && !merged {
        answer["done"] = json!(false);
        answer["pending"] = json!(
            "Bitbucket accepted the merge but doesn't show it as merged yet: it may be in a merge queue, and it can still fail. Tell the user it isn't merged yet, and don't merge again; pull_request_read shows its state."
        );
    }
    if let Some(changed) = changed {
        answer["reviewer"] = json!(changed);
    }
    // Bitbucket takes no commit to decide on, so a push can come in between.
    if decided
        && !(merges && closed)
        && let Some(read) = text(arguments, "head")
        && let Some(head) = after.and_then(|summary| summary.head_sha)
        && !same_commit(read, &head)
    {
        if action == (PullRequestAction::SetApproved { approved: true }) {
            act(&PullRequestAction::SetApproved { approved: false }).map_err(|error| {
                format!(
                    "a push moved the head to {head} meanwhile, and taking the approval back failed, so the pull request stays approved with commits nobody read: tell the user ({error})"
                )
            })?;
            return Err(format!(
                "a push moved the head to {head} meanwhile, so the approval was taken back: read what changed, then call again with it"
            ));
        }
        answer["warning"] = json!(format!(
            "a push moved the head to {head} meanwhile, and that is what {}: tell the user",
            if merged {
                "was merged"
            } else {
                "would be merged"
            }
        ));
    }
    Ok(answer)
}

fn person_label(person: &ReviewerCandidate) -> String {
    match &person.name {
        Some(name) if *name != person.login => format!("{name} ({})", person.login),
        _ => person.login.clone(),
    }
}

/// The people `asked` names: by id, by `@login`, or by whole words of their login or name,
/// accents aside, so that "ana" is never a Mariana. A name that fits several is all of them,
/// even when it is the whole name of one.
fn matching<'a>(people: &'a [ReviewerCandidate], asked: &str) -> Vec<&'a ReviewerCandidate> {
    let find = |matches: &dyn Fn(&ReviewerCandidate) -> bool| -> Vec<&'a ReviewerCandidate> {
        people.iter().filter(|person| matches(person)).collect()
    };
    let whole = |text: &str| text.to_lowercase().nfc().collect::<String>();
    if let Some(login) = asked.strip_prefix('@') {
        return find(&|person| whole(&person.login) == whole(login));
    }
    let by_id = find(&|person| person.id == asked);
    if !by_id.is_empty() {
        return by_id;
    }
    let named = |person: &ReviewerCandidate, matches: &dyn Fn(&str) -> bool| {
        matches(&person.login) || person.name.as_deref().is_some_and(matches)
    };
    let wanted = words(asked);
    if wanted.is_empty() {
        return find(&|person| named(person, &|text| whole(text) == whole(asked)));
    }
    find(&|person| {
        named(person, &|text| {
            let mut left = words(text);
            wanted.iter().all(|word| {
                let at = left.iter().position(|each| each == word);
                at.map(|at| left.swap_remove(at)).is_some()
            })
        })
    })
}

/// The words of `text` in lowercase and without accents.
fn words(text: &str) -> Vec<String> {
    let plain: String = text
        .to_lowercase()
        .nfd()
        .filter(|letter| !is_combining_mark(*letter))
        .collect();
    plain
        .split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The one of `people` that `asked` names; several are told apart by their ids, never guessed.
/// `place` is where they were looked for.
fn pick_person(
    people: &[ReviewerCandidate],
    asked: &str,
    place: &str,
) -> Result<ReviewerCandidate, String> {
    match matching(people, asked).as_slice() {
        [] => Err(format!(
            "nobody {place} is named {asked}: ask the user who they mean"
        )),
        [person] => Ok((*person).clone()),
        several => Err(format!(
            "{} people match {asked}: ask the user which, then pass their id as `reviewer`. {}: {}",
            several.len(),
            if several.len() > LISTED_PEOPLE {
                "The first ones"
            } else {
                "They are"
            },
            several
                .iter()
                .take(LISTED_PEOPLE)
                .map(|person| format!("{} {}", person_label(person), person.id))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Whether `read`, as an agent gives it, names the commit `head`; either may be short.
fn same_commit(read: &str, head: &str) -> bool {
    let (read, head) = (read.to_lowercase(), head.to_lowercase());
    read.len() >= 7 && head.len() >= 7 && (read.starts_with(&head) || head.starts_with(&read))
}

/// The checks a call names, or every failing one; those of one run count once.
fn checks(target: &Target, arguments: &Value) -> Result<Vec<PullRequestCheck>, String> {
    pick_checks(target.detail()?.checks, text(arguments, "check"))
}

fn pick_checks(
    all: Vec<PullRequestCheck>,
    name: Option<&str>,
) -> Result<Vec<PullRequestCheck>, String> {
    let names = json!(all.iter().map(|check| &check.name).collect::<Vec<_>>());
    let mut picked: Vec<PullRequestCheck> = Vec::new();
    for check in all {
        let wanted = match name {
            Some(name) => check.name.eq_ignore_ascii_case(name),
            None => check.state == ChecksState::Failing,
        };
        let known = check.url.is_some() && picked.iter().any(|each| each.url == check.url);
        if wanted && !known {
            picked.push(check);
        }
    }
    if picked.is_empty() {
        return Err(match name {
            Some(name) => format!("there is no check {name}, only {names}"),
            None => format!("no check is failing; pass `check` to name one of {names}"),
        });
    }
    Ok(picked)
}

fn logs(target: &Target, arguments: &Value) -> Result<Value, String> {
    let checks = checks(target, arguments)?;
    let lines = arguments["lines"]
        .as_u64()
        .unwrap_or(LOG_LINES)
        .clamp(1, MAX_LOG_LINES) as usize;
    let shown = checks.len().min(LOGGED_CHECKS);
    let mut answers = Vec::new();
    for check in &checks[..shown] {
        let read = target
            .forge
            .check_logs(&target.repository, check, (lines / shown).max(1));
        answers.push(match read {
            Ok(logs) => {
                let steps: Vec<Value> = logs
                    .steps
                    .iter()
                    .map(|step| {
                        json!({
                            "step": step.name,
                            "result": step.result,
                            "log": step.log,
                            "truncated": step.truncated,
                        })
                    })
                    .collect();
                let mut answer =
                    json!({ "check": check.name, "result": logs.result, "steps": steps });
                if !logs.also_failed.is_empty() {
                    answer["alsoFailed"] = json!(logs.also_failed);
                }
                answer
            }
            Err(error) if shown == 1 => return Err(pipeline_error(target, &error)),
            Err(error) => json!({ "check": check.name, "error": pipeline_error(target, &error) }),
        });
    }
    let mut answer = json!({ "number": target.number, "checks": answers });
    if checks.len() > shown {
        let left: Vec<&str> = checks[shown..]
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        answer["notRead"] = json!(left);
    }
    Ok(answer)
}

fn rerun(
    target: &Target,
    arguments: &Value,
    ready: &dyn Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let checks = checks(target, arguments)?;
    let head = target.summary()?.head_sha.unwrap_or_default();
    let mut answers = Vec::new();
    for check in &checks {
        let started = ready().and_then(|()| {
            target
                .forge
                .rerun_check(&target.repository, check, &head)
                .map_err(|error| pipeline_error(target, &error))
        });
        answers.push(match started {
            Ok(url) => json!({ "check": check.name, "url": url }),
            Err(error) if checks.len() == 1 => return Err(error),
            Err(error) => json!({ "check": check.name, "error": error }),
        });
    }
    Ok(json!({ "number": target.number, "started": answers }))
}

fn pipeline_error(target: &Target, error: &ForgeError) -> String {
    match error {
        ForgeError::NotFound => "Bitbucket no longer has this pipeline".into(),
        ForgeError::Rejected(reason) => reason.clone(),
        error => agent_error(error, &target.repository),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, state: ChecksState, url: &str) -> PullRequestCheck {
        PullRequestCheck {
            name: name.into(),
            state,
            skipped: false,
            url: Some(url.into()),
        }
    }

    #[test]
    fn failing_checks_are_picked_once_per_run() {
        let all = vec![
            check("Lint", ChecksState::Passing, "r1"),
            check("Tests", ChecksState::Failing, "r2"),
            check("Tests (PR)", ChecksState::Failing, "r2"),
            check("Types", ChecksState::Failing, "r3"),
        ];
        let names = |name: Option<&str>| {
            pick_checks(all.clone(), name)
                .map(|checks| checks.into_iter().map(|c| c.name).collect::<Vec<_>>())
        };
        assert_eq!(names(None).unwrap(), ["Tests", "Types"]);
        assert_eq!(names(Some("lint")).unwrap(), ["Lint"]);
        assert!(names(Some("Deploy")).unwrap_err().contains("Types"));
        assert!(pick_checks(vec![all[0].clone()], None).is_err());
    }

    #[test]
    fn actions_say_what_they_lack_and_which_are_the_users() {
        let asked = |arguments: Value| Asked::from(&arguments);
        assert_eq!(
            asked(json!({ "action": "reply", "id": "9", "body": "Done" })),
            Ok(Asked::Ready(PullRequestAction::ReplyToThread {
                thread_id: "9".into(),
                body: "Done".into()
            }))
        );
        assert!(asked(json!({ "action": "reply", "body": "Done" })).is_err());
        assert!(asked(json!({ "action": "comment", "body": " " })).is_err());
        assert_eq!(
            asked(json!({ "action": "comment", "path": "a.rs", "line": 4, "body": "Why?" })),
            Ok(Asked::Ready(PullRequestAction::CommentOnLine {
                place: DiffPlace {
                    path: "a.rs".into(),
                    line: 4,
                    side: DiffSide::New
                },
                body: "Why?".into(),
                pending: false
            }))
        );
        for lacking in [json!({ "path": "a.rs" }), json!({ "line": 4 })] {
            let mut arguments = json!({ "action": "comment", "body": "Why?" });
            arguments
                .as_object_mut()
                .unwrap()
                .extend(lacking.as_object().unwrap().clone());
            assert!(asked(arguments).is_err());
        }
        assert!(asked(json!({ "action": "edit" })).is_err());
        assert!(asked(json!({ "action": "merge", "method": "octopus" })).is_err());
        for (action, decides) in [
            ("merge", true),
            ("decline", true),
            ("approve", true),
            ("request_changes", true),
        ] {
            let asked = asked(json!({ "action": action })).unwrap();
            assert_eq!(asked.decides(), decides, "{action}");
        }
        for (action, draft) in [("ready", false), ("draft", true)] {
            let asked = asked(json!({ "action": action })).unwrap();
            assert_eq!(asked, Asked::Ready(PullRequestAction::SetDraft { draft }));
            assert!(!asked.decides(), "{action}");
        }
        let add = asked(json!({ "action": "add_reviewer", "reviewer": "@ana" })).unwrap();
        assert_eq!(add, Asked::AddReviewer("@ana".into()));
        assert!(!add.decides());
        assert!(asked(json!({ "action": "remove_reviewer", "reviewer": "@" })).is_err());
        let resolve = asked(json!({ "action": "resolve", "id": "9" })).unwrap();
        assert!(!resolve.decides());
    }

    #[test]
    fn a_reviewer_is_picked_by_name_and_never_guessed() {
        let person = |id: &str, login: &str, name: &str| ReviewerCandidate {
            id: id.into(),
            login: login.into(),
            name: Some(name.into()),
            shares_login: false,
        };
        let pick = |asked: &str| {
            let people = vec![
                person("{1}", "ana", "Ana Lee"),
                person("{2}", "ana", "Ana Ruiz"),
                person("{3}", "bo", "Bo Chen"),
                person("{4}", "mariana", "Mariana Diaz"),
                person("{5}", "alex", "Alex Kim"),
                person("{6}", "akim", "Alex"),
                person("{7}", "cleo", "Cleo Park"),
                person("{8}", "cruz", "Cleo Cruz"),
                person("{9}", "jgil", "José Gil"),
                person("{10}", "jose.gil", "Jose Gil"),
                person("{11}", "lchen", "Li Chen"),
                person("{12}", "igarcia", "İrem García"),
                person("{13}", "jperez", "Juan Perez"),
                person("{14}", "jpg", "Juan Perez Gomez"),
            ];
            pick_person(&people, asked, "here").map(|person| person.id)
        };
        assert_eq!(pick("ana lee").as_deref(), Ok("{1}"));
        assert_eq!(pick("ruiz").as_deref(), Ok("{2}"));
        assert_eq!(pick("bo").as_deref(), Ok("{3}"));
        assert_eq!(pick("{2}").as_deref(), Ok("{2}"));
        let several = pick("ana").unwrap_err();
        assert!(several.contains("Ana Lee (ana) {1}") && several.contains("Ana Ruiz (ana) {2}"));
        for nobody in ["zoe", "mari", "@chen", "-", "Li Li", "garci", "@garcía"] {
            assert!(pick(nobody).unwrap_err().contains("nobody"), "{nobody}");
        }
        for garcia in ["irem garcia", "García", "Garci\u{301}a"] {
            assert_eq!(pick(garcia).as_deref(), Ok("{12}"), "{garcia}");
        }
        assert_eq!(pick("@Bo").as_deref(), Ok("{3}"));
        assert_eq!(pick("@cleo").as_deref(), Ok("{7}"));
        for (several, why) in [
            ("@ana", "they share it"),
            ("Alex", "one's login is another's name"),
            ("Cleo", "one's login is another's first name"),
            ("Jose Gil", "one has an accent"),
            ("Jose\u{301} Gil", "the other has none"),
            ("Juan Perez", "one's name starts another's"),
        ] {
            assert!(pick(several).unwrap_err().contains("2 people"), "{why}");
        }
    }

    #[test]
    fn a_head_matches_by_its_short_hash_but_never_by_nothing() {
        assert!(same_commit("1234567890ABCDEF", "1234567890ab"));
        assert!(same_commit("1234567", "1234567890ab"));
        assert!(!same_commit("", "1234567890ab"));
        assert!(!same_commit("1234567890ab", ""));
        assert!(!same_commit("7654321", "1234567890ab"));
    }
}
