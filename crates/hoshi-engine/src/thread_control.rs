//! Tools an agent controls other threads with: how a message reaches a thread, its queue, the
//! questions it waits on, what it runs on, and how the user's sidebar keeps it.

use crate::thread_tools::{cut, page};
use crate::{QueuedMessage, State, delegation, lock, now};
use hoshi_core::{
    Command, ItemContent, ModelChoice, RequestResponse, Thread, edit_queued_message, mark_unread,
    record_title,
};
use serde_json::{Value, json};
use std::sync::{Mutex, Weak};

const LISTED_CHARS: usize = 1_000;
const READ_CHARS: usize = 16_000;
const QUEUE_ACTIONS: &str = "list, read, edit, cancel, move, steer";
const QUESTION_ACTIONS: &str = "list, read, answer";
const UPDATE_ACTIONS: &str =
    "rename, regenerate_title, pin, unpin, archive, unarchive, mark_unread, interrupt";

/// `thread_configure` from the MCP server: the provider's models are read outside the lock.
pub(crate) fn configure_thread(
    state: &Weak<Mutex<State>>,
    caller: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let shared = state.upgrade().ok_or("hoshi is closing")?;
    let asked = lock(&shared).configure_target(caller, arguments)?;
    let read = asked.map(AskedSetting::read);
    lock(&shared).configure(caller, arguments, read)
}

/// What a `thread_configure` call sets a thread to run on, before its models are read.
struct AskedSetting {
    target: delegation::AskedTarget,
    /// What the thread ran on when it was asked.
    shown: Option<ModelChoice>,
}

struct ReadSetting {
    target: delegation::ReadTarget,
    shown: Option<ModelChoice>,
}

impl AskedSetting {
    /// Can run the provider's CLI.
    fn read(self) -> ReadSetting {
        ReadSetting {
            target: self.target.read(),
            shown: self.shown,
        }
    }
}

fn text_argument<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn entry(message: &QueuedMessage, max_chars: usize) -> Value {
    let (text, truncated) = cut(&message.text, max_chars);
    let mut entry = entry_with(message, text);
    if truncated {
        entry["truncated"] = json!(true);
    }
    entry
}

fn entry_with(message: &QueuedMessage, text: String) -> Value {
    let mut entry = json!({ "messageId": message.id, "text": text });
    if !message.attachments.is_empty() {
        entry["attachments"] = json!(message.attachments.len());
    }
    if message.held {
        entry["held"] = json!(true);
    }
    entry
}

impl State {
    /// The thread `threadId` names, or the caller's own when it names none.
    fn target_thread(&self, caller: &str, arguments: &Value) -> Result<Thread, String> {
        let thread_id = text_argument(arguments, "threadId").unwrap_or(caller);
        self.model
            .thread(thread_id)
            .cloned()
            .ok_or_else(|| format!("no thread {thread_id}"))
    }

    /// Sends a message to the thread as `mode` says: `auto` starts the idle thread or joins
    /// its running turn, `queue` waits for a turn of its own, `steer` only joins, `restart`
    /// stops the running turn to start with it. How it went.
    pub(crate) fn deliver(
        &mut self,
        thread_id: &str,
        text: String,
        mode: &str,
    ) -> Result<(String, &'static str), String> {
        if !matches!(mode, "auto" | "queue" | "steer" | "restart") {
            return Err("`mode` is one of auto, queue, steer, restart".into());
        }
        let running = self
            .model
            .thread(thread_id)
            .is_some_and(|thread| thread.active_turn_id.is_some());
        if mode == "steer" && !running {
            return Err(format!(
                "thread {thread_id} runs no turn to steer: send with mode auto or queue"
            ));
        }
        let message_id = delegation::new_id();
        let own_turn = running && matches!(mode, "queue" | "restart");
        if own_turn {
            self.own_turns.insert(message_id.clone());
        }
        let send = Command::MessageSend {
            thread_id: thread_id.to_owned(),
            message_id: message_id.clone(),
            text,
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Agent,
        };
        if let Err(error) = self.send_routed(&message_id, None, send) {
            self.own_turns.remove(&message_id);
            return Err(error.to_string());
        }
        if !running {
            return Ok((message_id, "started"));
        }
        let queue = self.queued.get_mut(thread_id);
        let at = queue
            .as_ref()
            .and_then(|queue| queue.iter().position(|message| message.id == message_id));
        if mode != "restart" {
            let delivery = if at.is_some() { "queued" } else { "steered" };
            return Ok((message_id, delivery));
        }
        if let (Some(queue), Some(at)) = (queue, at)
            && let Some(message) = queue.remove(at)
        {
            queue.push_front(message);
            self.save_recovery(thread_id);
            self.show_queue(thread_id);
        }
        let interrupt = Command::TurnInterrupt {
            thread_id: thread_id.to_owned(),
        };
        self.run_command(interrupt)
            .map_err(|error| error.to_string())?;
        Ok((message_id, "restarted"))
    }

    /// `thread_queue`: the user's messages waiting in a thread's queue, and changes to them.
    pub(crate) fn queue_tool(&mut self, caller: &str, arguments: &Value) -> Result<Value, String> {
        let thread = self.target_thread(caller, arguments)?;
        let action = arguments["action"].as_str().unwrap_or_default();
        if !QUEUE_ACTIONS.split(", ").any(|known| known == action) {
            return Err(format!("`action` is one of {QUEUE_ACTIONS}"));
        }
        let thread_id = thread.id.as_str();
        if action == "list" {
            let messages: Vec<Value> = self
                .queued
                .get(thread_id)
                .into_iter()
                .flatten()
                .filter(|message| message.from_user)
                .map(|message| entry(message, LISTED_CHARS))
                .collect();
            return Ok(json!({ "threadId": thread_id, "messages": messages }));
        }
        let message_id = text_argument(arguments, "messageId").ok_or("`messageId` is required")?;
        let at = self
            .queued
            .get(thread_id)
            .and_then(|queue| {
                queue
                    .iter()
                    .position(|message| message.id == message_id && message.from_user)
            })
            .ok_or_else(|| {
                format!("thread {thread_id} has no queued message {message_id}; it may have gone")
            })?;
        if action == "read" {
            let message = &self.queued[thread_id][at];
            let offset = arguments["textOffset"].as_u64().unwrap_or(0) as usize;
            let (text, next) = page(&message.text, offset, READ_CHARS);
            let mut read = entry_with(message, text);
            read["nextTextOffset"] = json!(next);
            read["threadId"] = json!(thread_id);
            return Ok(read);
        }
        self.refuse_above_limit(caller, &thread)?;
        match action {
            "edit" => self.edit_queued(thread_id, at, arguments),
            "cancel" => {
                self.remove_queued(thread_id, Some(message_id))
                    .map_err(|error| error.to_string())?;
                Ok(json!({ "threadId": thread_id, "messageId": message_id, "cancelled": true }))
            }
            "move" => self.move_queued(thread_id, at, arguments),
            _ => self.steer_queued(&thread, at),
        }
    }

    fn edit_queued(
        &mut self,
        thread_id: &str,
        at: usize,
        arguments: &Value,
    ) -> Result<Value, String> {
        let text = text_argument(arguments, "text").ok_or("`text` is empty")?;
        let Some(message) = self
            .queued
            .get_mut(thread_id)
            .and_then(|queue| queue.get_mut(at))
        else {
            return Err("the message is no longer queued".into());
        };
        text.clone_into(&mut message.text);
        let message = message.clone();
        self.save_recovery(thread_id);
        // One sent while another provider's turn ran reaches the transcript only once it goes.
        if message.to.is_none()
            && let Some(item) = self
                .store
                .thread_item(thread_id, &message.id)
                .map_err(|error| error.to_string())?
        {
            let events = edit_queued_message(&item, text);
            self.commit(&events, &now())
                .map_err(|error| error.to_string())?;
        }
        self.show_queue(thread_id);
        let mut edited = entry(&message, LISTED_CHARS);
        edited["threadId"] = json!(thread_id);
        Ok(edited)
    }

    fn move_queued(
        &mut self,
        thread_id: &str,
        at: usize,
        arguments: &Value,
    ) -> Result<Value, String> {
        let before = text_argument(arguments, "beforeMessageId");
        let Some(queue) = self.queued.get_mut(thread_id) else {
            return Err("the message is no longer queued".into());
        };
        let Some(message) = queue.remove(at) else {
            return Err("the message is no longer queued".into());
        };
        match before {
            Some(before) => {
                let Some(to) = queue
                    .iter()
                    .position(|queued| queued.id == before && queued.from_user)
                else {
                    queue.insert(at, message);
                    return Err(format!(
                        "thread {thread_id} has no other queued message {before}"
                    ));
                };
                queue.insert(to, message);
            }
            None => queue.push_back(message),
        }
        let order: Vec<&str> = queue
            .iter()
            .filter(|message| message.from_user)
            .map(|message| message.id.as_str())
            .collect();
        let result = json!({ "threadId": thread_id, "messageIds": order });
        self.save_recovery(thread_id);
        self.show_queue(thread_id);
        Ok(result)
    }

    /// Takes a queued message into the thread's running turn, as the user steers it.
    fn steer_queued(&mut self, thread: &Thread, at: usize) -> Result<Value, String> {
        let thread_id = thread.id.as_str();
        let Some(message) = self
            .queued
            .get(thread_id)
            .and_then(|queue| queue.get(at))
            .cloned()
        else {
            return Err("the message is no longer queued".into());
        };
        if message.to.is_some() || message.moves(thread) {
            return Err(
                "it moves the thread to another provider, so it waits for the running turn to end"
                    .into(),
            );
        }
        let Some(turn) = self.turns.get(thread_id) else {
            return Err(format!(
                "thread {thread_id} runs no turn; its queue goes on when it can"
            ));
        };
        let attachments = self.turn_attachments(message.attachments.clone());
        if !turn
            .running
            .steer(&message.id, &message.text, &attachments, true)
        {
            return Err("its turn is ending; the message starts a turn of its own after it".into());
        }
        if let Some(queue) = self.queued.get_mut(thread_id) {
            queue.remove(at);
            if queue.is_empty() {
                self.queued.remove(thread_id);
            }
        }
        self.save_recovery(thread_id);
        self.show_queue(thread_id);
        Ok(json!({ "threadId": thread_id, "messageId": message.id, "delivery": "steered" }))
    }

    /// `thread_questions`: what a thread's agent asked the user and waits on; never its
    /// approvals or permission requests.
    pub(crate) fn questions_tool(
        &mut self,
        caller: &str,
        arguments: &Value,
    ) -> Result<Value, String> {
        let thread = self.target_thread(caller, arguments)?;
        let action = arguments["action"].as_str().unwrap_or_default();
        if !QUESTION_ACTIONS.split(", ").any(|known| known == action) {
            return Err(format!("`action` is one of {QUESTION_ACTIONS}"));
        }
        let thread_id = thread.id.clone();
        let pending: Vec<(String, Vec<hoshi_core::Question>)> = self
            .model
            .pending_requests(&thread_id)
            .into_iter()
            .filter_map(|item| match &item.content {
                ItemContent::Questions { questions, .. } => {
                    Some((item.id.clone(), questions.clone()))
                }
                _ => None,
            })
            .collect();
        if action == "list" {
            let listed: Vec<Value> = pending
                .iter()
                .map(|(request_id, questions)| {
                    let asked: Vec<&str> = questions
                        .iter()
                        .map(|question| question.question.as_str())
                        .collect();
                    json!({ "requestId": request_id, "questions": asked })
                })
                .collect();
            return Ok(json!({ "threadId": thread_id, "requests": listed }));
        }
        let request_id = text_argument(arguments, "requestId").ok_or("`requestId` is required")?;
        let Some((_, questions)) = pending.into_iter().find(|(id, _)| id == request_id) else {
            return Err(format!(
                "thread {thread_id} has no pending question {request_id}"
            ));
        };
        if action == "read" {
            return Ok(json!({
                "threadId": thread_id,
                "requestId": request_id,
                "questions": questions,
            }));
        }
        self.refuse_above_limit(caller, &thread)?;
        let answers: Option<Vec<String>> = arguments["answers"].as_array().map(|answers| {
            answers
                .iter()
                .map(|answer| answer.as_str().unwrap_or_default().trim().to_owned())
                .collect()
        });
        let answers = answers
            .filter(|answers| answers.len() == questions.len())
            .filter(|answers| answers.iter().any(|answer| !answer.is_empty()))
            .ok_or_else(|| {
                format!(
                    "`answers` needs {} strings, one per question in order",
                    questions.len()
                )
            })?;
        let respond = Command::RequestRespond {
            answer_attachments: Vec::new(),
            thread_id: thread_id.clone(),
            request_id: request_id.to_owned(),
            response: RequestResponse::Answers { answers },
        };
        self.run_command(respond)
            .map_err(|error| error.to_string())?;
        Ok(json!({ "threadId": thread_id, "requestId": request_id, "answered": true }))
    }

    /// `thread_configure` under the lock throughout; [`configure_thread`] reads the models
    /// outside it.
    pub(crate) fn configure_tool(
        &mut self,
        caller: &str,
        arguments: &Value,
    ) -> Result<Value, String> {
        let asked = self.configure_target(caller, arguments)?;
        let read = asked.map(AskedSetting::read);
        self.configure(caller, arguments, read)
    }

    /// What a `thread_configure` call sets the thread to run on; `None` when it only reads it.
    fn configure_target(
        &self,
        caller: &str,
        arguments: &Value,
    ) -> Result<Option<AskedSetting>, String> {
        let thread = self.target_thread(caller, arguments)?;
        let sets = ["provider", "model", "effort"]
            .iter()
            .any(|key| !arguments[key].is_null());
        if !sets {
            return Ok(None);
        }
        self.refuse_above_limit(caller, &thread)?;
        let shown = self.shown_choice(&thread.id);
        let mut arguments = arguments.clone();
        if text_argument(&arguments, "provider").is_none()
            && let Some(shown) = &shown
        {
            arguments["provider"] = json!(shown.provider);
        }
        let target = self.delegation_target(&thread.id, &arguments)?;
        Ok(Some(AskedSetting { target, shown }))
    }

    /// `thread_configure`: what a thread's next turn runs on; or sets its provider, model or
    /// effort, checked as `delegate_task` checks them. Its permissions never change here.
    fn configure(
        &mut self,
        caller: &str,
        arguments: &Value,
        read: Option<ReadSetting>,
    ) -> Result<Value, String> {
        let mut thread = self.target_thread(caller, arguments)?;
        let sets = read.is_some();
        if let Some(read) = read {
            self.refuse_above_limit(caller, &thread)?;
            let shown = self.shown_choice(&thread.id);
            if text_argument(arguments, "provider").is_none() && shown != read.shown {
                return Err(format!(
                    "what thread {} runs on changed meanwhile: try again",
                    thread.id
                ));
            }
            if let Some(shown) = shown {
                thread.provider = shown.provider;
                thread.model = shown.model;
                thread.effort = shown.effort;
                thread.fast_mode = shown.fast_mode;
                thread.ultracode = shown.ultracode;
            }
            let target = self.settle_target(read.target);
            if target.provider != thread.provider && self.adapter_for(&target.provider).is_none() {
                return Err(format!("{} was turned off meanwhile", target.provider));
            }
            let picked = delegation::child_model(&thread, &target, arguments)?;
            let choice = ModelChoice {
                provider: target.provider,
                model: picked.model,
                effort: picked.effort,
                fast_mode: picked.fast_mode,
                ultracode: picked.ultracode,
            };
            self.choose(&thread.id, choice)
                .map_err(|error| error.to_string())?;
        }
        let choice = self
            .shown_choice(&thread.id)
            .ok_or_else(|| format!("no thread {}", thread.id))?;
        let mut read = json!({
            "threadId": thread.id,
            "provider": choice.provider,
            "model": choice.model,
            "effort": choice.effort,
            "accessMode": thread.access_mode,
            "planMode": thread.plan_mode,
        });
        if sets {
            read["next"] = json!("It applies from the thread's next turn.");
        }
        Ok(read)
    }

    /// `thread_update`: renames, pins, archives or marks a thread unread, or interrupts its
    /// running turn.
    pub(crate) fn update_tool(&mut self, caller: &str, arguments: &Value) -> Result<Value, String> {
        let thread = self.target_thread(caller, arguments)?;
        let action = arguments["action"].as_str().unwrap_or_default();
        if !UPDATE_ACTIONS.split(", ").any(|known| known == action) {
            return Err(format!("`action` is one of {UPDATE_ACTIONS}"));
        }
        self.refuse_above_limit(caller, &thread)?;
        let thread_id = thread.id.clone();
        let commanded = match action {
            "rename" => {
                let title = text_argument(arguments, "title").ok_or("`title` is required")?;
                let events = record_title(&self.model, &thread_id, &thread.title, title);
                self.commit(&events, &now())
            }
            "regenerate_title" => {
                self.rename_from_conversation(&thread_id, true);
                Ok(())
            }
            "pin" | "unpin" => self.run_command(Command::ThreadPin {
                thread_id: thread_id.clone(),
                pinned: action == "pin",
            }),
            "archive" | "unarchive" => self.run_command(Command::ThreadArchive {
                thread_id: thread_id.clone(),
                archived: action == "archive",
            }),
            "mark_unread" => {
                if thread.last_turn_ended_at.is_none() {
                    return Err(format!(
                        "thread {thread_id} has no finished turn to mark unread"
                    ));
                }
                let events = mark_unread(&self.model, &thread_id);
                self.commit(&events, &now())
            }
            _ => return self.interrupt_thread(caller, &thread),
        };
        commanded.map_err(|error| error.to_string())?;
        let thread = self
            .model
            .thread(&thread_id)
            .ok_or_else(|| format!("no thread {thread_id}"))?;
        let mut result = json!({
            "threadId": thread_id,
            "title": thread.title,
            "pinned": thread.pinned,
            "archived": thread.archived,
            "unread": thread.has_unseen_turn(),
        });
        if action == "regenerate_title" {
            result["next"] = json!("The new title arrives in a moment.");
        }
        Ok(result)
    }

    /// Stops a top-level thread's running turn, as an interrupt does: what waits in its queue
    /// goes on.
    fn interrupt_thread(&mut self, caller: &str, thread: &Thread) -> Result<Value, String> {
        if thread.id == caller {
            return Err("this is your own thread: end your turn instead".into());
        }
        if thread.parent_thread_id.is_some() {
            return Err(format!(
                "thread {} is a delegated task: stop it with task_cancel",
                thread.id
            ));
        }
        let running = thread.active_turn_id.is_some();
        if running {
            let interrupt = Command::TurnInterrupt {
                thread_id: thread.id.clone(),
            };
            self.run_command(interrupt)
                .map_err(|error| error.to_string())?;
        }
        Ok(json!({ "threadId": thread.id, "interrupted": running }))
    }
}

#[cfg(test)]
mod tests;
