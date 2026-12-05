//! The subagents `agy` starts. Its `invoke_subagent` call ends at once over ACP and the child
//! works on in a conversation of its own, which only its files tell of: the message that
//! started it names the call, and its transcript holds its steps. This reads them while the
//! turn runs and reports them under the call, which ends once the child does. Workers `agy`
//! adds to its swarm are children too: one has done its task once it reported on the swarm's
//! board and waits there.

use super::protocol::normalize;
use crate::acp::Translator;
use hoshi_core::{ProviderOutput, ToolDetail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A call that waits for its result but isn't shown: the child's report to its parent,
/// which is the launch call's own result.
const HIDDEN: (String, String, Value) = (String::new(), String::new(), Value::Null);
/// The tool `agy` starts a subagent with.
pub(super) const LAUNCH_TOOL: &str = "invoke_subagent";
const REPORT_TOOL: &str = "send_message";
/// What a swarm worker reports on the swarm's board with.
const BOARD_POST_TOOL: &str = "post_message";
/// What a swarm worker idles with once its task is done, until the board has news for it.
const BOARD_WAIT_TOOL: &str = "swarm_wait";
/// A folder made this long before the turn began can still be one of its children's.
const CLOCK_SLACK: Duration = Duration::from_secs(5);
const STEP_TEXT_MAX_CHARS: usize = 20_000;
const MAX_CHILDREN: usize = 32;

/// A child at work, and how far its transcript was read.
struct Child {
    call: String,
    transcript: PathBuf,
    read: u64,
    steps: HashSet<i64>,
    translator: Translator,
    /// Tool calls that wait for their result, oldest first: id, name and arguments.
    waiting: VecDeque<(String, String, Value)>,
    model_told: bool,
    /// What it sent back to its parent, else its last words.
    report: Option<String>,
    done: bool,
}

/// The children of one session, found and read as they work.
pub(super) struct Children {
    brain: PathBuf,
    parent: String,
    since: SystemTime,
    /// Launch calls whose children may still work.
    calls: HashSet<String>,
    children: HashMap<String, Child>,
    /// Folders that are no child of this session.
    strangers: HashSet<String>,
}

impl Children {
    pub(super) fn new(brain: PathBuf, parent: String, since: SystemTime) -> Self {
        Self {
            brain,
            parent,
            since,
            calls: HashSet::new(),
            children: HashMap::new(),
            strangers: HashSet::new(),
        }
    }

    /// The agent called `call` to start a child.
    pub(super) fn launched(&mut self, call: &str) {
        self.calls.insert(call.to_owned());
    }

    /// Whether the end `agy` reports for `call` waits for its child: it does while the
    /// call launched one that may still work.
    pub(super) fn holds(&self, call: &str) -> bool {
        self.calls.contains(call)
    }

    /// The launch `call` failed: no child comes of it.
    pub(super) fn failed(&mut self, call: &str) {
        self.calls.remove(call);
    }

    pub(super) fn is_idle(&self) -> bool {
        self.calls.is_empty()
    }

    /// What the children did since the last look, and the calls whose children finished.
    pub(super) fn poll(&mut self) -> Vec<ProviderOutput> {
        if self.calls.is_empty() {
            return Vec::new();
        }
        self.discover();
        let mut outputs = Vec::new();
        let ids: Vec<String> = self.children.keys().cloned().collect();
        for id in ids {
            let child = self.children.get_mut(&id).expect("listed above");
            if child.done {
                continue;
            }
            read_child(&id, &self.parent, child, &mut outputs);
        }
        let finished: Vec<String> = self
            .calls
            .iter()
            .filter(|call| {
                let mut children = self.children.values().filter(|child| &child.call == *call);
                let mut any = false;
                let all_done = children.all(|child| {
                    any = true;
                    child.done
                });
                any && all_done
            })
            .cloned()
            .collect();
        for call in finished {
            self.calls.remove(&call);
            outputs.push(self.completed(&call));
        }
        outputs
    }

    /// Ends every call still open, as the turn ends: a child still at work stops with it.
    pub(super) fn finish(&mut self) -> Vec<ProviderOutput> {
        let mut outputs = self.poll();
        let open: Vec<String> = self.calls.drain().collect();
        for call in open {
            for (_, child) in self
                .children
                .iter_mut()
                .filter(|(_, child)| child.call == call && !child.done)
            {
                let mut flushed = Vec::new();
                child.translator.flush(&mut flushed);
                for (tool, _, _) in child
                    .waiting
                    .drain(..)
                    .filter(|(tool, _, _)| !tool.is_empty())
                {
                    flushed.push(ProviderOutput::ToolCallStopped { item_id: tool });
                }
                outputs.extend(within(&call, flushed));
            }
            outputs.push(self.completed(&call));
            outputs.push(ProviderOutput::ToolCallStopped { item_id: call });
        }
        outputs
    }

    fn completed(&self, call: &str) -> ProviderOutput {
        let report = self
            .children
            .values()
            .filter(|child| child.call == call)
            .filter_map(|child| child.report.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        ProviderOutput::ToolCallCompleted {
            item_id: call.to_owned(),
            output: report,
            is_error: false,
            detail: None,
        }
    }

    /// Finds the folders of children this session's open calls started.
    fn discover(&mut self) {
        if self.children.values().filter(|child| !child.done).count() >= MAX_CHILDREN {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.brain) else {
            return;
        };
        let since = self.since - CLOCK_SLACK;
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if id == self.parent || self.children.contains_key(&id) || self.strangers.contains(&id)
            {
                continue;
            }
            let recent = entry
                .metadata()
                .and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
                .is_ok_and(|made| made >= since);
            if !recent {
                self.strangers.insert(id);
                continue;
            }
            let generated = entry.path().join(".system_generated");
            match launch_of(&generated.join("messages"), &self.parent) {
                Launch::By(call) if self.calls.contains(&call) => {
                    self.children.insert(
                        id,
                        Child {
                            call,
                            transcript: generated.join("logs").join("transcript_full.jsonl"),
                            read: 0,
                            steps: HashSet::new(),
                            translator: Translator::default(),
                            waiting: VecDeque::new(),
                            model_told: false,
                            report: None,
                            done: false,
                        },
                    );
                }
                Launch::By(_) | Launch::Stranger => {
                    self.strangers.insert(id);
                }
                Launch::NotYet => {}
            }
        }
    }
}

enum Launch {
    /// The parent's call that started the child.
    By(String),
    /// Started by someone else, or by no call.
    Stranger,
    /// No message arrived yet.
    NotYet,
}

/// Which of `parent`'s calls started the conversation whose messages are in `messages`.
fn launch_of(messages: &Path, parent: &str) -> Launch {
    let Ok(entries) = fs::read_dir(messages) else {
        return Launch::NotYet;
    };
    let mut any = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json")
            || path.file_name().is_some_and(|name| name == "read.json")
        {
            continue;
        }
        let Some(message) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        any = true;
        let tool = &message["sourceMetadata"]["tool"];
        if message["sender"] == parent
            && tool["conversationId"] == parent
            && let Some(call) = tool["toolCall"]["id"].as_str()
        {
            return Launch::By(call.to_owned());
        }
    }
    if any {
        Launch::Stranger
    } else {
        Launch::NotYet
    }
}

/// Reads what `child` added to its transcript since the last look.
fn read_child(id: &str, parent: &str, child: &mut Child, outputs: &mut Vec<ProviderOutput>) {
    let Ok(mut file) = fs::File::open(&child.transcript) else {
        return;
    };
    if file.seek(SeekFrom::Start(child.read)).is_err() {
        return;
    }
    let mut added = String::new();
    if file.read_to_string(&mut added).is_err() {
        return;
    }
    let Some(whole) = added.rfind('\n') else {
        return;
    };
    child.read += whole as u64 + 1;
    let mut made = Vec::new();
    for line in added[..whole].lines() {
        let Ok(step) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !matches!(
            step["status"].as_str(),
            Some("DONE" | "ERROR" | "CANCELED" | "CANCELLED")
        ) {
            continue;
        }
        let Some(index) = step["step_index"].as_i64() else {
            continue;
        };
        if !child.steps.insert(index) {
            continue;
        }
        if !child.model_told
            && let Some(model) = step["model"].as_str()
        {
            child.model_told = true;
            outputs.push(ProviderOutput::ToolCallDetail {
                item_id: child.call.clone(),
                detail: ToolDetail::Subagent {
                    model: model.to_owned(),
                    effort: None,
                    resume_id: None,
                },
            });
        }
        for update in updates(id, parent, index, &step, child) {
            if let Some(update) = normalize(&update) {
                made.extend(child.translator.update(&update));
            }
        }
    }
    if child.done {
        child.translator.flush(&mut made);
    }
    outputs.extend(within(&child.call, made));
}

/// The ACP updates a step of a child's transcript stands for.
fn updates(id: &str, parent: &str, index: i64, step: &Value, child: &mut Child) -> Vec<Value> {
    let mut updates = Vec::new();
    match step["type"].as_str().unwrap_or_default() {
        "SYSTEM_MESSAGE" | "USER_INPUT" => {}
        "PLANNER_RESPONSE" => {
            let calls = step["tool_calls"].as_array().cloned().unwrap_or_default();
            if let Some(text) = step["content"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
            {
                updates.push(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": format!("{id}-{index}"),
                    "content": { "type": "text", "text": text },
                }));
                if calls.is_empty() && child.report.is_none() {
                    child.report = Some(text.trim().to_owned());
                }
            }
            let mut idles = false;
            for (at, call) in calls.iter().enumerate() {
                let name = call["name"].as_str().unwrap_or("tool");
                let args = &call["args"];
                let report = match name {
                    REPORT_TOOL if args["Recipient"] == parent => args["Message"].as_str(),
                    BOARD_POST_TOOL => args["text"].as_str(),
                    _ => None,
                };
                if let Some(message) = report {
                    child.report = Some(message.trim().to_owned());
                    child.waiting.push_back(HIDDEN);
                    continue;
                }
                if name == BOARD_WAIT_TOOL {
                    idles = true;
                    child.waiting.push_back(HIDDEN);
                    continue;
                }
                let tool_call_id = format!("{id}-{index}-{at}");
                child
                    .waiting
                    .push_back((tool_call_id.clone(), name.to_owned(), args.clone()));
                updates.push(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": tool_call_id,
                    "name": name,
                    "kind": kind_of(name),
                    "title": format!("Run {name}"),
                    "status": "in_progress",
                    "rawInput": args,
                }));
            }
            if calls.is_empty() || (idles && child.report.is_some()) {
                child.done = true;
            }
        }
        kind => {
            if let Some((tool_call_id, name, args)) = child
                .waiting
                .pop_front()
                .filter(|(tool_call_id, _, _)| !tool_call_id.is_empty())
            {
                let failed = kind.contains("ERROR") || step["status"] != "DONE";
                updates.push(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tool_call_id,
                    "name": name,
                    "kind": kind_of(&name),
                    "title": format!("Run {name}"),
                    "rawInput": args,
                    "status": if failed { "failed" } else { "completed" },
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": result_text(step) },
                    }],
                }));
            }
        }
    }
    updates
}

/// A tool's result without the times `agy` writes ahead of it.
fn result_text(step: &Value) -> String {
    let content = step["content"].as_str().unwrap_or_default();
    let text: Vec<&str> = content
        .lines()
        .skip_while(|line| line.starts_with("Created At:") || line.starts_with("Completed At:"))
        .collect();
    let text = text.join("\n");
    match text.char_indices().nth(STEP_TEXT_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text,
    }
}

/// What kind of call ACP reports `agy`'s tool `name` as.
fn kind_of(name: &str) -> &'static str {
    match name {
        "run_command" => "execute",
        "write_file" | "write_to_file" | "replace_file_content" | "multi_replace_file_content" => {
            "edit"
        }
        "read_file" | "view_file" | "view_file_outline" | "list_dir" => "read",
        "grep_search" | "find_by_name" => "search",
        "search_web" | "read_url_content" => "fetch",
        _ => "other",
    }
}

/// `outputs` as what the child the agent's `call` started did.
fn within(call: &str, outputs: Vec<ProviderOutput>) -> Vec<ProviderOutput> {
    outputs
        .into_iter()
        .filter(|output| {
            !matches!(
                output,
                ProviderOutput::ContextUsage(_) | ProviderOutput::TaskList { .. }
            )
        })
        .map(|output| ProviderOutput::Subagent {
            tool_use_id: call.to_owned(),
            output: Box::new(output),
        })
        .collect()
}

#[cfg(test)]
mod tests;
