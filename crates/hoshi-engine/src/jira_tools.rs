//! What agents read and do on Jira's issues, with the user's stored credentials, which they
//! never see.

use crate::issue_watch::{self, UNWATCH, WATCH};
use crate::pull_request_tool::text;
use crate::secret_requests::{Asked, DEFAULT_WAIT, ask};
use crate::{State, issues, lock};
use hoshi_core::{
    AccessMode, Issue, IssueAction, IssueComment, IssueDetail, ItemContent, NewIssue,
    RequestResponse, RequestStatus,
};
use hoshi_forge::{ForgeError, is_issue_key, parse_issue_url};
use serde_json::{Value, json};
use std::sync::{Mutex, Weak};

const SEARCH: &str = "jira_search";
const READ: &str = "jira_read";
const ACT: &str = "jira_act";
/// Apart from [`ACT`]: a resumed conversation keeps the tools it loaded as they were then, so it
/// only finds out about new ones.
const ORDER: &str = "jira_order_subtasks";
const DELETE: &str = "jira_delete_issue";
/// What the app knows the card that asks to delete an issue by.
const DELETE_APPROVAL: &str = "mcp__hoshi__jira_delete_issue";

const FOUND: usize = 30;
const DESCRIPTION_CHARS: usize = 12_000;
const COMMENT_CHARS: usize = 4_000;
const BROUGHT_FILES: usize = 10;
const FILE_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn is_tool(tool: &str) -> bool {
    matches!(tool, SEARCH | READ | ACT | ORDER | DELETE | WATCH | UNWATCH)
}

/// The tools as agents see them.
pub(crate) fn definitions() -> Vec<Value> {
    let key =
        json!({ "type": "string", "description": "Such as SHOP-142; this thread's without it." });
    vec![
        json!({
            "name": SEARCH,
            "description": "Find Jira issues by words of their title or by JQL; without either, the user's open ones.",
            "inputSchema": { "type": "object", "properties": {
                "text": { "type": "string" },
                "jql": { "type": "string" },
            } },
        }),
        json!({
            "name": READ,
            "description": "Read a Jira issue: description, status and the moves it can take, subtasks in order, comments, and its attachments, each with the path of a local copy to read.",
            "inputSchema": { "type": "object", "properties": { "key": key } },
        }),
        json!({
            "name": ACT,
            "description": "Change a Jira issue as the user, when they ask for it: comment (body, reply_to to answer in a comment's thread); move (to: a move or status jira_read lists); assign (person: a name, \"me\" or \"nobody\"); edit (title, body: the description); create (project, title, body, type such as Bug, parent).",
            "inputSchema": { "type": "object", "properties": {
                "action": { "type": "string", "enum": ["comment", "move", "assign", "edit", "create"] },
                "key": key,
                "body": { "type": "string", "description": "Markdown." },
                "to_customer": { "type": "boolean", "description": "A service request's comment is an internal note without it. Only when the user asks to answer the customer." },
                "reply_to": { "type": "string", "description": "A comment's id, as jira_read lists it." },
                "to": { "type": "string" },
                "person": { "type": "string" },
                "title": { "type": "string" },
                "project": { "type": "string", "description": "Its key." },
                "type": { "type": "string" },
                "parent": { "type": "string" },
            }, "required": ["action"] },
        }),
        json!({
            "name": ORDER,
            "description": "Reorder a Jira issue's subtasks, when the user asks for it.",
            "inputSchema": { "type": "object", "properties": {
                "key": key,
                "subtasks": { "type": "array", "items": { "type": "string" }, "description": "The keys of all of them, first to last." },
            }, "required": ["subtasks"] },
        }),
        json!({
            "name": DELETE,
            "description": "Delete a Jira issue for good, when the user asks for it. For one this thread didn't create, hoshi itself asks the user first: don't ask too.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string" },
            }, "required": ["key"] },
        }),
        json!({
            "name": WATCH,
            "description": "Watch a Jira issue when asked to, or when your work waits for an answer there: hoshi wakes you with a message when someone other than the user comments. One issue per thread. Handle the comments already there first. After this call, end your turn. The watch stays on after each wake.",
            "inputSchema": { "type": "object", "properties": { "key": key } },
        }),
        json!({
            "name": UNWATCH,
            "description": "Stop watching the Jira issue, once nothing is left to wait for.",
            "inputSchema": { "type": "object", "properties": {} },
        }),
    ]
}

pub(crate) fn call(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let shared = weak.upgrade().ok_or("hoshi is closing")?;
    match tool {
        SEARCH => search(&shared, arguments),
        READ => {
            let key = key(&shared, caller, arguments)?;
            let read = issues::read(&shared, &key, true).map_err(|error| said(&error, &key))?;
            let answer = shown(&shared, read.detail.clone());
            issues::show(weak, read);
            Ok(answer)
        }
        ACT | ORDER => {
            let customer = arguments["to_customer"].as_bool().unwrap_or(false);
            allow(&lock(&shared), caller, customer)?;
            if tool == ACT && text(arguments, "action") == Some("create") {
                return create(&shared, caller, arguments);
            }
            let account = lock(&shared).issues.account;
            let key = key(&shared, caller, arguments)?;
            let action = match tool {
                ORDER => order(arguments)?,
                _ => action(&shared, &key, arguments)?,
            };
            let read = issues::act(&shared, &key, &action, Some(account))
                .map_err(|error| said(&error, &key))?;
            let Some(read) = read else {
                return Ok(json!({
                    "key": key,
                    "done": true,
                    "note": "Jira took the change but couldn't be read after it: don't make it again",
                }));
            };
            let detail = issues::show(weak, read);
            let mut answer = json!({
                "key": key,
                "status": detail.issue.status.name,
                "assignee": detail.issue.assignee,
            });
            if let IssueAction::OrderSubtasks { subtasks } = &action {
                answer["subtasks"] = json!(subtasks);
                let shown: Vec<&String> = detail.subtasks.iter().map(|each| &each.key).collect();
                if detail.subtasks_unranked || !shown.iter().copied().eq(subtasks) {
                    answer["note"] = json!(
                        "Jira took this order but doesn't show it yet: check with jira_read before changing it again"
                    );
                }
            }
            Ok(answer)
        }
        DELETE => {
            allow(&lock(&shared), caller, false)?;
            text(arguments, "key").ok_or("`key` is required")?;
            let from = {
                let state = lock(&shared);
                let thread = state.model.thread(caller);
                DeleteCall {
                    turn_id: thread
                        .and_then(|thread| thread.active_turn_id.clone())
                        .ok_or("this turn is over")?,
                    account: state.issues.account,
                }
            };
            let key = key(&shared, caller, arguments)?;
            drop(shared);
            delete(weak, caller, &key, &from)
        }
        WATCH => {
            let account = lock(&shared).issues.account;
            let key = key(&shared, caller, arguments)?;
            issue_watch::watch(&shared, caller, &key, account)
        }
        UNWATCH => issue_watch::unwatch(&shared, caller),
        _ => Err(format!("unknown tool {tool}")),
    }
}

fn allow(state: &State, caller: &str, customer: bool) -> Result<(), String> {
    let thread = state
        .model
        .thread(caller)
        .ok_or("this thread no longer exists")?;
    if thread.plan_mode {
        return Err("this thread is planning: change the issue once the plan is approved".into());
    }
    if customer && thread.access_mode < AccessMode::Auto {
        return Err("this thread's permissions leave answering customers to the user: tell them to do it in hoshi's issue panel".into());
    }
    Ok(())
}

fn key(shared: &Mutex<State>, caller: &str, arguments: &Value) -> Result<String, String> {
    let Some(asked) = text(arguments, "key") else {
        return issues::of_thread(shared, caller)
            .map_err(|error| said(&error, "this thread's issue"))?
            .ok_or_else(|| "this thread has no issue: pass `key`".into());
    };
    let named = match parse_issue_url(asked) {
        Some((host, key)) => {
            let tracker = lock(shared).issue_tracker().ok();
            let account = tracker.and_then(|tracker| tracker.account());
            let site = account.map(|account| account.site);
            if site.as_ref().is_some_and(|site| *site != host) {
                return Err(format!(
                    "{asked} is on another site than the one hoshi is connected to, {}",
                    site.unwrap_or_default()
                ));
            }
            key
        }
        None => asked.trim().to_uppercase(),
    };
    is_issue_key(&named)
        .then_some(named)
        .ok_or_else(|| format!("`{asked}` is not an issue key"))
}

/// What a failure means to the agent, and who can fix it.
pub(crate) fn said(error: &ForgeError, about: &str) -> String {
    match error {
        ForgeError::Unauthorized => "hoshi isn't signed in to Jira, or the user's API token no longer works. Tell the user to connect Jira in hoshi's Settings › Source control. Never look for, ask for or use a token yourself.".into(),
        ForgeError::Forbidden { message, .. } => {
            format!("Jira refused: the user's account may not do this ({message}). Tell the user.")
        }
        ForgeError::NotFound => format!("Jira shows the user's account no {about}"),
        ForgeError::Conflict(message) | ForgeError::Rejected(message) => {
            format!("Jira refused: {message}")
        }
        ForgeError::RateLimited { retry_after_secs } => {
            format!("Jira is limiting requests: try again in {retry_after_secs} seconds")
        }
        ForgeError::Network(detail)
        | ForgeError::Unexpected(detail)
        | ForgeError::SameName(detail) => {
            format!("couldn't reach Jira: {detail}")
        }
        ForgeError::UnknownReviewers => format!("Jira refused: {error}"),
        ForgeError::AuthorAsReviewer => format!("Jira refused: {error}"),
    }
}

pub(crate) fn cut(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((at, _)) => format!("{}… [cut]", &text[..at]),
        None => text.to_owned(),
    }
}

fn brief(issue: &Issue) -> Value {
    json!({
        "key": issue.key,
        "title": issue.title,
        "type": issue.kind,
        "status": issue.status.name,
        "priority": issue.priority,
        "assignee": issue.assignee,
        "updated": issue.updated_at,
    })
}

fn search(shared: &Mutex<State>, arguments: &Value) -> Result<Value, String> {
    let tracker = lock(shared)
        .issue_tracker()
        .map_err(|error| said(&error, "issues"))?;
    let found = match text(arguments, "jql") {
        Some(jql) => tracker.query(jql, FOUND),
        None => tracker.search(text(arguments, "text").unwrap_or_default()),
    }
    .map_err(|error| said(&error, "issues"))?;
    Ok(json!({ "issues": found.iter().map(brief).collect::<Vec<_>>() }))
}

fn shown(shared: &Mutex<State>, detail: IssueDetail) -> Value {
    let (tracker, folder) = {
        let state = lock(shared);
        (state.issue_tracker().ok(), state.issue_files())
    };
    let site = issues::site_of(&detail.issue);
    let tracker = tracker.filter(|tracker| {
        let account = tracker.account();
        account.is_some_and(|account| account.site == site)
    });
    let brought: Vec<Option<String>> = std::thread::scope(|scope| {
        let reads: Vec<_> = detail
            .attachments
            .iter()
            .rev()
            .take(BROUGHT_FILES)
            .map(|attachment| {
                let (tracker, folder) = (tracker.as_deref(), &folder);
                scope.spawn(move || {
                    let path = tracker
                        .filter(|_| attachment.bytes <= FILE_BYTES)
                        .and_then(|tracker| {
                            issues::bring(tracker, folder, site, attachment, FILE_BYTES).ok()
                        })?;
                    Some(path.to_string_lossy().into_owned())
                })
            })
            .collect();
        reads
            .into_iter()
            .map(|read| read.join().ok().flatten())
            .collect()
    });
    issues::sweep(&folder);
    let attachments: Vec<Value> = detail
        .attachments
        .iter()
        .rev()
        .zip(brought.into_iter().chain(std::iter::repeat(None)))
        .map(|(attachment, path)| json!({ "name": attachment.name, "bytes": attachment.bytes, "path": path }))
        .collect();
    let detail = issues::placed(detail, &folder);
    let mut answer = brief(&detail.issue);
    answer["url"] = json!(detail.issue.url);
    answer["reporter"] = json!(detail.reporter);
    answer["labels"] = json!(detail.labels);
    answer["sprint"] = json!(detail.sprint);
    answer["parent"] = json!(detail.parent);
    answer["subtasks"] = detail
        .subtasks
        .iter()
        .map(|each| json!({ "key": each.key, "title": each.title, "status": each.status.name }))
        .collect();
    if detail.subtasks_unranked {
        answer["subtasksInOrder"] = json!(false);
    }
    answer["description"] = json!(cut(&detail.description, DESCRIPTION_CHARS));
    answer["moves"] = detail
        .moves
        .iter()
        .map(|each| json!({ "name": each.name, "to": each.to.name }))
        .collect();
    answer["comments"] = detail
        .comments
        .iter()
        .map(|comment| {
            let mut shown = json!({
                "id": comment.id,
                "author": comment.author,
                "at": comment.created_at,
                "body": cut(&comment.body, COMMENT_CHARS),
            });
            if comment.internal {
                shown["internal"] = json!(true);
            }
            if let Some(id) = &comment.reply_to {
                shown["replyTo"] = json!(id);
            }
            shown
        })
        .collect();
    answer["attachments"] = json!(attachments);
    if detail.older_comments > 0 {
        answer["olderCommentsNotShown"] = json!(detail.older_comments);
    }
    if detail.has_customer {
        answer["serviceRequest"] = json!(true);
    }
    answer
}

fn action(shared: &Mutex<State>, key: &str, arguments: &Value) -> Result<IssueAction, String> {
    let needed = |name: &str| {
        text(arguments, name)
            .map(str::to_owned)
            .ok_or_else(|| format!("`{name}` is required"))
    };
    match text(arguments, "action") {
        Some("comment") => Ok(IssueAction::Comment {
            body: needed("body")?,
            to_customer: arguments["to_customer"].as_bool().unwrap_or(false),
            reply_to: match text(arguments, "reply_to") {
                Some(id) => Some(thread_of(shared, key, id)?),
                None => None,
            },
        }),
        Some("move") => {
            let to = needed("to")?;
            let read = issues::read(shared, key, true).map_err(|error| said(&error, key))?;
            pick_move(&read.detail, &to)
        }
        Some("assign") => {
            let person = needed("person")?;
            let tracker = lock(shared)
                .issue_tracker()
                .map_err(|error| said(&error, key))?;
            let person = match person.to_lowercase().as_str() {
                "nobody" => None,
                "me" => Some(tracker.me().map_err(|error| said(&error, key))?.id),
                _ => {
                    let found = tracker
                        .people(key, &person)
                        .map_err(|error| said(&error, key))?;
                    let same = |name: &str| name.to_lowercase() == person.to_lowercase();
                    let one = match found.as_slice() {
                        [one] => Some(one),
                        many => {
                            let mut named = many.iter().filter(|each| same(&each.name));
                            named.next().filter(|_| named.next().is_none())
                        }
                    };
                    let one = one.ok_or_else(|| {
                        let names: Vec<&str> =
                            found.iter().map(|each| each.name.as_str()).collect();
                        format!(
                            "`{person}` is not one person {key} can be assigned to; found: {}",
                            names.join(", ")
                        )
                    })?;
                    Some(one.id.clone())
                }
            };
            Ok(IssueAction::Assign { person })
        }
        Some("edit") => {
            let title = text(arguments, "title").map(str::to_owned);
            let description = arguments["body"].as_str().map(str::to_owned);
            if title.is_none() && description.is_none() {
                return Err("pass `title`, `body` or both".into());
            }
            Ok(IssueAction::Edit { title, description })
        }
        _ => Err("`action` must be comment, move, assign, edit or create".into()),
    }
}

fn order(arguments: &Value) -> Result<IssueAction, String> {
    let subtasks: Vec<String> = arguments["subtasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|each| Some(each.as_str()?.trim().to_uppercase()))
        .collect::<Option<_>>()
        .ok_or("`subtasks` takes keys, such as SHOP-142")?;
    if subtasks.is_empty() {
        return Err("`subtasks` is required".into());
    }
    Ok(IssueAction::OrderSubtasks { subtasks })
}

/// Jira only takes answers to the comment that starts a thread, not to those in it.
fn thread_of(shared: &Mutex<State>, key: &str, id: &str) -> Result<String, String> {
    let read = issues::read(shared, key, false).map_err(|error| said(&error, key))?;
    let comment = read.detail.comments.iter().find(|comment| comment.id == id);
    comment
        .map(|comment| comment.thread().to_owned())
        .ok_or_else(|| format!("{key} has no comment `{id}` among those jira_read lists"))
}

fn pick_move(detail: &IssueDetail, to: &str) -> Result<IssueAction, String> {
    let same = |name: &str| name.to_lowercase() == to.to_lowercase();
    let found = detail
        .moves
        .iter()
        .find(|each| same(&each.to.name))
        .or_else(|| detail.moves.iter().find(|each| same(&each.name)));
    match found {
        Some(found) => Ok(IssueAction::Move {
            id: found.id.clone(),
        }),
        None => {
            let names: Vec<&str> = detail
                .moves
                .iter()
                .map(|each| each.to.name.as_str())
                .collect();
            Err(format!(
                "{} is {} and can't move to `{to}`, only to: {}",
                detail.issue.key,
                detail.issue.status.name,
                names.join(", ")
            ))
        }
    }
}

/// What a deletion was asked under, and only goes on under.
struct DeleteCall {
    turn_id: String,
    account: u64,
}

impl DeleteCall {
    fn goes_on(&self, state: &State, caller: &str) -> Result<(), String> {
        allow(state, caller, false)?;
        if !state.turn_goes_on(caller, &self.turn_id) {
            return Err("the turn was stopped: nothing was deleted".into());
        }
        if state.issues.account != self.account {
            return Err("the Jira account changed meanwhile: nothing was deleted".into());
        }
        Ok(())
    }
}

/// Deletes an issue: at once when the thread's agent created it and nobody else wrote on it,
/// and otherwise once the user allows it, whatever the thread's permissions.
fn delete(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    asked: &str,
    from: &DeleteCall,
) -> Result<Value, String> {
    let closing = "hoshi is closing";
    let (tracker, detail, created) = {
        let shared = weak.upgrade().ok_or(closing)?;
        let tracker = {
            let state = lock(&shared);
            from.goes_on(&state, caller)?;
            state.issue_tracker().map_err(|error| said(&error, asked))?
        };
        let detail = tracker.issue(asked).map_err(|error| said(&error, asked))?;
        let created = lock(&shared)
            .store
            .created_issue(caller, issues::site_of(&detail.issue), &detail.issue.key)
            .map_err(|error| error.to_string())?;
        (tracker, detail, created)
    };
    // Its key now, as an issue moved to another project answers to the one it had.
    let (key, site) = (detail.issue.key.as_str(), issues::site_of(&detail.issue));
    if !detail.subtasks.is_empty() {
        let subtasks: Vec<&str> = detail
            .subtasks
            .iter()
            .map(|each| each.key.as_str())
            .collect();
        return Err(format!(
            "{key} has subtasks, which would go with it: {}. Nothing was deleted; if the user wants them gone too, delete them first.",
            subtasks.join(", ")
        ));
    }
    let others_wrote = |comments: &[IssueComment]| comments.iter().any(|comment| !comment.mine);
    let mut goes_at_once = created && !others_wrote(&detail.comments);
    if goes_at_once {
        // Someone can have written while the rest of the issue was read.
        let (comments, older) = tracker
            .comments(key, None)
            .map_err(|error| said(&error, key))?;
        goes_at_once = older == 0 && !others_wrote(&comments);
    }
    from.goes_on(&lock(&*weak.upgrade().ok_or(closing)?), caller)?;
    if !goes_at_once {
        let content = ItemContent::Approval {
            tool_call_id: None,
            tool_name: DELETE_APPROVAL.into(),
            input: json!({ "key": key, "title": detail.issue.title }).to_string(),
            reason: None,
            can_accept_for_session: false,
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        };
        let answer = ask(weak, caller, content, DEFAULT_WAIT, |state| {
            &mut state.approval_waits
        })?;
        match answer {
            Asked::Answered(RequestResponse::Decision { decision, .. }) if decision.accepts() => {}
            Asked::Answered(RequestResponse::Decision {
                feedback: Some(feedback),
                ..
            }) => {
                return Err(format!(
                    "The user didn't allow deleting {key}, and said: {feedback}"
                ));
            }
            Asked::Answered(_) => {
                return Err(format!(
                    "The user didn't allow deleting {key}. Don't try again unless they ask."
                ));
            }
            Asked::Cancelled => return Err(format!("The card closed with the turn: {key} stays.")),
            Asked::TimedOut => {
                return Err(format!(
                    "The user didn't answer in time: {key} stays. Tell them, and don't try again unless they ask."
                ));
            }
        }
    }
    let shared = weak.upgrade().ok_or(closing)?;
    from.goes_on(&lock(&shared), caller)?;
    tracker.delete(key).map_err(|error| said(&error, key))?;
    let mut state = lock(&shared);
    state.end_issue_watch(caller, site, key);
    state.forget_issue(site, key);
    if asked != key {
        state.end_issue_watch(caller, site, asked);
        state.forget_issue(site, asked);
    }
    Ok(json!({ "key": key, "deleted": true }))
}

fn create(shared: &Mutex<State>, caller: &str, arguments: &Value) -> Result<Value, String> {
    let given = |name: &str| text(arguments, name).map(str::to_owned);
    let issue = NewIssue {
        project: given("project").ok_or("`project` is required")?,
        kind: given("type"),
        title: given("title").ok_or("`title` is required")?,
        description: given("body").unwrap_or_default(),
        parent: given("parent"),
    };
    let tracker = lock(shared)
        .issue_tracker()
        .map_err(|error| said(&error, "project"))?;
    let (key, url) = tracker
        .create(&issue)
        .map_err(|error| said(&error, &format!("project {}", issue.project)))?;
    // Without this, deleting it asks the user.
    if let Some(account) = tracker.account()
        && let Err(error) = lock(shared)
            .store
            .save_created_issue(caller, &account.site, &key)
    {
        eprintln!("hoshi: didn't keep that a thread created {key}: {error}");
    }
    Ok(json!({ "key": key, "url": url }))
}
