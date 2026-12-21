//! The subagents `agy` starts. Its `invoke_subagent` call ends at once over ACP and the child
//! works on in a conversation of its own, which only its files tell of: the message that
//! started it names the call, and its transcript holds its steps. This reads them while the
//! turn runs and reports them under the call, which ends once the child does. Workers `agy`
//! adds to its swarm are children too: one has done its task once it reported on the swarm's
//! board and waits there.

use super::protocol::{normalize, starts_children};
use crate::acp::Translator;
use hoshi_core::{ProviderOutput, ToolDetail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// A call that waits for its result but isn't shown: the child's report to its parent,
/// which is the launch call's own result.
const HIDDEN: (String, String, Value) = (String::new(), String::new(), Value::Null);
/// The tool `agy` starts a subagent with.
pub(super) const LAUNCH_TOOL: &str = "invoke_subagent";
const SWARM_TOOL: &str = "swarm";
const REPORT_TOOL: &str = "send_message";
/// What a swarm worker reports on the swarm's board with.
const BOARD_POST_TOOL: &str = "post_message";
/// What a swarm worker idles with once its task is done, until the board has news for it.
const BOARD_WAIT_TOOL: &str = "swarm_wait";
/// A folder made this long before the turn began can still be one of its children's.
const CLOCK_SLACK: Duration = Duration::from_secs(5);
const STEP_TEXT_MAX_CHARS: usize = 20_000;
const MAX_CHILDREN: usize = 32;
/// The most of a transcript one look reads; a longer line is skipped whole.
const TRANSCRIPT_READ_MAX_BYTES: u64 = 4 * 1024 * 1024;
const RECORD_MAX_BYTES: u64 = 1024 * 1024;
const MAX_MESSAGE_FILES: usize = 256;
const KILLED_SUBAGENT: &str = "SUBAGENT_STATE_KILLED";

/// A child at work, and how far its transcript was read.
struct Child {
    call: String,
    read: u64,
    /// Whether the read stopped inside a line too long to read whole.
    skipping: bool,
    steps: HashSet<i64>,
    translator: Translator,
    /// Tool calls that wait for their result, oldest first: id, name and arguments.
    waiting: VecDeque<(String, String, Value)>,
    model_told: bool,
    /// What it sent back to its parent, else its last words.
    report: Option<String>,
    /// Why its last answer failed, while no later one succeeded.
    error: Option<String>,
    done: bool,
}

impl Child {
    fn new(call: String) -> Self {
        Self {
            call,
            read: 0,
            skipping: false,
            steps: HashSet::new(),
            translator: Translator::default(),
            waiting: VecDeque::new(),
            model_told: false,
            report: None,
            error: None,
            done: false,
        }
    }

    fn runs_tool(&self) -> bool {
        !self.done && self.waiting.iter().any(|(tool, _, _)| !tool.is_empty())
    }

    /// Stops the tool calls still waiting, which no result will answer.
    fn unanswered(&mut self, made: &mut Vec<ProviderOutput>) {
        let open: Vec<String> = self
            .waiting
            .drain(..)
            .map(|(tool, _, _)| tool)
            .filter(|tool| !tool.is_empty())
            .collect();
        if open.is_empty() {
            return;
        }
        self.translator.flush(made);
        made.extend(
            open.into_iter()
                .map(|item_id| ProviderOutput::ToolCallStopped { item_id }),
        );
    }

    fn end(&mut self, made: &mut Vec<ProviderOutput>) {
        self.done = true;
        self.unanswered(made);
        self.translator.flush(made);
    }
}

/// The children of one session, found and read as they work.
pub(super) struct Children {
    brain: PathBuf,
    parent: String,
    since: SystemTime,
    /// Launch calls whose children may still work, and how many children each starts.
    calls: HashMap<String, usize>,
    /// Launch calls whose children are done, or that started none.
    retired: HashSet<String>,
    children: HashMap<String, Child>,
    /// Folders that are no child of this session.
    strangers: HashSet<String>,
    /// When a call was last launched or a child last did something.
    heard: Instant,
}

impl Children {
    pub(super) fn new(brain: PathBuf, parent: String, since: SystemTime) -> Self {
        Self {
            brain,
            parent,
            since,
            calls: HashMap::new(),
            retired: HashSet::new(),
            children: HashMap::new(),
            strangers: HashSet::new(),
            heard: Instant::now(),
        }
    }

    fn launched(&mut self, call: &str, workers: usize) {
        if self.retired.contains(call) {
            return;
        }
        self.heard = Instant::now();
        let expected = self.calls.entry(call.to_owned()).or_insert(1);
        *expected = (*expected).max(workers);
    }

    fn retire(&mut self, call: &str) {
        self.calls.remove(call);
        self.retired.insert(call.to_owned());
    }

    /// Notes what `update` tells of a call that starts children; whether it is the end `agy`
    /// reports for it at once, which waits for the children's own.
    pub(super) fn held(&mut self, update: &Value) -> bool {
        let Some(call) = update["toolCallId"].as_str() else {
            return false;
        };
        let starts = starts_children(update);
        if !starts && !self.calls.contains_key(call) && !self.retired.contains(call) {
            return false;
        }
        match update["status"].as_str() {
            Some("failed") => {
                let held = self.retired.contains(call) && !self.calls.contains_key(call);
                self.retire(call);
                held
            }
            Some("completed") => {
                if starts {
                    self.launched(call, workers(update));
                }
                true
            }
            _ => {
                if starts {
                    self.launched(call, workers(update));
                }
                false
            }
        }
    }

    /// Whether `call` is a launch these children answer for.
    pub(super) fn launches(&self, call: &str) -> bool {
        self.calls.contains_key(call) || self.retired.contains(call)
    }

    pub(super) fn is_idle(&self) -> bool {
        self.calls.is_empty()
    }

    /// When the children were last heard from; now while one of them runs a tool.
    pub(super) fn heard(&self) -> Instant {
        let running = self
            .children
            .values()
            .any(|child| self.calls.contains_key(&child.call) && child.runs_tool());
        if running { Instant::now() } else { self.heard }
    }

    /// What the children did since the last look, and the calls whose children finished.
    pub(super) fn poll(&mut self) -> Vec<ProviderOutput> {
        if self.calls.is_empty() {
            return Vec::new();
        }
        let found = self.discover();
        let mut outputs = Vec::new();
        let stopped = self.stopped();
        let ids: Vec<String> = self.children.keys().cloned().collect();
        for id in ids {
            let child = self.children.get_mut(&id).expect("listed above");
            if child.done {
                continue;
            }
            read_child(&self.brain, &id, &self.parent, child, &mut outputs);
            if !child.done && stopped.contains(&id) {
                let mut made = Vec::new();
                child.end(&mut made);
                outputs.extend(within(&child.call, made));
            }
        }
        let finished: Vec<String> = self
            .calls
            .iter()
            .filter(|(call, expected)| {
                let mut count = 0;
                let mut all_done = true;
                for child in self.children.values().filter(|child| &child.call == *call) {
                    count += 1;
                    all_done &= child.done;
                }
                count >= **expected && all_done
            })
            .map(|(call, _)| call.clone())
            .collect();
        for call in finished {
            self.retire(&call);
            outputs.push(self.completed(&call));
        }
        if found || !outputs.is_empty() {
            self.heard = Instant::now();
        }
        outputs
    }

    /// Ends every call still open, as the turn ends: a child still at work stops with it.
    pub(super) fn finish(&mut self) -> Vec<ProviderOutput> {
        let mut outputs = self.poll();
        let open: Vec<String> = self.calls.keys().cloned().collect();
        for call in open {
            self.retire(&call);
            for child in self
                .children
                .values_mut()
                .filter(|child| child.call == call && !child.done)
            {
                let mut flushed = Vec::new();
                child.translator.flush(&mut flushed);
                child.unanswered(&mut flushed);
                outputs.extend(within(&call, flushed));
            }
            outputs.push(self.completed(&call));
            outputs.push(ProviderOutput::ToolCallStopped { item_id: call });
        }
        outputs
    }

    fn completed(&self, call: &str) -> ProviderOutput {
        let children: Vec<&Child> = self
            .children
            .values()
            .filter(|child| child.call == call)
            .collect();
        let report = children
            .iter()
            .filter_map(|child| child.report.as_deref().or(child.error.as_deref()))
            .collect::<Vec<_>>()
            .join("\n\n");
        ProviderOutput::ToolCallCompleted {
            item_id: call.to_owned(),
            output: report,
            is_error: children.iter().any(|child| child.error.is_some()),
            detail: None,
        }
    }

    /// The children the parent killed or stopped: its records of them say so, as they never
    /// report again.
    fn stopped(&self) -> HashSet<String> {
        let mut stopped = HashSet::new();
        if !plain_id(&self.parent) {
            return stopped;
        }
        let generated = [self.parent.as_str(), ".system_generated"];
        if let Some(members) = inside(&self.brain, &[&generated[..], &["swarm", "members.json"]])
            .and_then(|file| record(&file))
        {
            for member in members["members"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
            {
                let ended = member["killed"] == true
                    || ["desired_state", "phase"]
                        .iter()
                        .any(|key| matches!(member[*key].as_str(), Some("KILLED" | "STOPPED")));
                if ended && let Some(id) = member["conversation_id"].as_str() {
                    stopped.insert(id.to_owned());
                }
            }
        }
        for (id, _) in self.children.iter().filter(|(_, child)| !child.done) {
            let name = format!("{id}.json");
            let killed = inside(&self.brain, &[&generated[..], &["subagents", &name]])
                .and_then(|file| record(&file))
                .is_some_and(|subagent| {
                    subagent["state"] == KILLED_SUBAGENT
                        && subagent["conversationId"]
                            .as_str()
                            .is_none_or(|conversation| conversation == id)
                });
            if killed {
                stopped.insert(id.clone());
            }
        }
        stopped
    }

    /// Finds the folders of children this session's open calls started; whether it found one.
    fn discover(&mut self) -> bool {
        let mut room =
            MAX_CHILDREN.saturating_sub(self.children.values().filter(|child| !child.done).count());
        if room == 0 {
            return false;
        }
        let Ok(entries) = fs::read_dir(&self.brain) else {
            return false;
        };
        let since = self
            .since
            .checked_sub(CLOCK_SLACK)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut found = false;
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if room == 0 {
                break;
            }
            if id == self.parent || self.children.contains_key(&id) || self.strangers.contains(&id)
            {
                continue;
            }
            let recent = entry.file_type().is_ok_and(|kind| kind.is_dir())
                && plain_id(&id)
                && entry
                    .metadata()
                    .and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
                    .is_ok_and(|made| made >= since);
            if !recent {
                self.strangers.insert(id);
                continue;
            }
            match launch_of(&self.brain, &id, &self.parent) {
                Launch::By(call) if self.calls.contains_key(&call) => {
                    self.children.insert(id, Child::new(call));
                    room -= 1;
                    found = true;
                }
                Launch::By(call) if self.retired.contains(&call) => {
                    self.strangers.insert(id);
                }
                Launch::Stranger => {
                    self.strangers.insert(id);
                }
                Launch::By(_) | Launch::NotYet => {}
            }
        }
        found
    }
}

/// How many children the launch `update` reports starts: one, else the workers a swarm adds
/// or the subagents an older `agy` starts together.
fn workers(update: &Value) -> usize {
    let raw = match &update["rawInput"] {
        Value::Object(_) => &update["rawInput"],
        _ => &update["args"],
    };
    let listed = |key: &str| raw[key].as_array().map_or(0, Vec::len);
    let count = match update["name"].as_str() {
        Some(SWARM_TOOL) => listed("tasks").max(
            raw["n"]
                .as_f64()
                .filter(|n| n.is_finite())
                .map_or(0, |n| n.max(0.0) as usize),
        ),
        _ => listed("Subagents"),
    };
    count.clamp(1, MAX_CHILDREN)
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `brain` joined with `segments`, when it is there and no part of it is a link that could
/// lead out of it.
fn inside(brain: &Path, segments: &[&[&str]]) -> Option<PathBuf> {
    let mut path = brain.to_path_buf();
    for segment in segments.iter().flat_map(|part| part.iter()) {
        path.push(segment);
        if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
            return None;
        }
    }
    Some(path)
}

/// The JSON object in a small file.
fn record(path: &Path) -> Option<Value> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > RECORD_MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(RECORD_MAX_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

enum Launch {
    /// The parent's call that started the child.
    By(String),
    /// Started by someone else, or by no call.
    Stranger,
    /// No message arrived yet.
    NotYet,
}

/// Which of `parent`'s calls started the conversation `id`, by the messages it received.
fn launch_of(brain: &Path, id: &str, parent: &str) -> Launch {
    let Some(entries) = inside(brain, &[&[id, ".system_generated", "messages"]])
        .and_then(|messages| fs::read_dir(messages).ok())
    else {
        return Launch::NotYet;
    };
    let mut any = false;
    for entry in entries.flatten().take(MAX_MESSAGE_FILES) {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json")
            || path.file_name().is_some_and(|name| name == "read.json")
            || entry.file_type().is_ok_and(|kind| kind.is_symlink())
        {
            continue;
        }
        let Some(message) = record(&path) else {
            continue;
        };
        any = true;
        let tool = &message["sourceMetadata"]["tool"];
        let launch = matches!(
            tool["toolCall"]["name"].as_str(),
            Some(LAUNCH_TOOL | SWARM_TOOL)
        );
        let from_parent = tool["conversationId"]
            .as_str()
            .is_none_or(|conversation| conversation == parent);
        if message["sender"] == parent
            && launch
            && from_parent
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

/// The whole lines `child` added to its transcript since the last look, a bounded read at a
/// time: a line too long to read whole is skipped.
fn added_lines(brain: &Path, id: &str, child: &mut Child) -> Vec<u8> {
    let Some(mut file) = inside(
        brain,
        &[&[id, ".system_generated", "logs", "transcript_full.jsonl"]],
    )
    .and_then(|path| fs::File::open(path).ok()) else {
        return Vec::new();
    };
    let Ok(metadata) = file.metadata() else {
        return Vec::new();
    };
    if !metadata.is_file() {
        return Vec::new();
    }
    if metadata.len() < child.read {
        child.read = 0;
        child.skipping = false;
    }
    if file.seek(SeekFrom::Start(child.read)).is_err() {
        return Vec::new();
    }
    let mut added = Vec::new();
    if file
        .take(TRANSCRIPT_READ_MAX_BYTES)
        .read_to_end(&mut added)
        .is_err()
    {
        return Vec::new();
    }
    let mut start = 0;
    if child.skipping {
        let Some(end) = added.iter().position(|byte| *byte == b'\n') else {
            child.read += added.len() as u64;
            return Vec::new();
        };
        start = end + 1;
        child.skipping = false;
    }
    match added[start..].iter().rposition(|byte| *byte == b'\n') {
        Some(end) => {
            child.read += (start + end + 1) as u64;
            added.truncate(start + end);
            added.drain(..start);
            added
        }
        None if start == 0 && added.len() as u64 == TRANSCRIPT_READ_MAX_BYTES => {
            child.read += added.len() as u64;
            child.skipping = true;
            Vec::new()
        }
        None => {
            child.read += start as u64;
            Vec::new()
        }
    }
}

/// Reads what `child` added to its transcript since the last look.
fn read_child(
    brain: &Path,
    id: &str,
    parent: &str,
    child: &mut Child,
    outputs: &mut Vec<ProviderOutput>,
) {
    let added = added_lines(brain, id, child);
    let mut made = Vec::new();
    for line in added.split(|byte| *byte == b'\n') {
        let Ok(step) = serde_json::from_str::<Value>(String::from_utf8_lossy(line).trim()) else {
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
        if matches!(
            step["type"].as_str(),
            Some("PLANNER_RESPONSE" | "SYSTEM_MESSAGE" | "USER_INPUT" | "ERROR_MESSAGE")
        ) {
            child.unanswered(&mut made);
        }
        for update in updates(id, parent, index, &step, child) {
            if let Some(update) = normalize(&update) {
                made.extend(child.translator.update(&update));
            }
        }
    }
    if child.done {
        child.end(&mut made);
    }
    outputs.extend(within(&child.call, made));
}

/// The ACP updates a step of a child's transcript stands for.
fn updates(id: &str, parent: &str, index: i64, step: &Value, child: &mut Child) -> Vec<Value> {
    let mut updates = Vec::new();
    let failed = step["status"] != "DONE";
    match step["type"].as_str().unwrap_or_default() {
        "SYSTEM_MESSAGE" | "USER_INPUT" | "CHECKPOINT" => {}
        "ERROR_MESSAGE" => {
            if let Some(error) = error_text(step) {
                updates.push(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": format!("{id}-{index}"),
                    "content": { "type": "text", "text": error },
                }));
                child.error = Some(error);
            }
        }
        "PLANNER_RESPONSE" => {
            let calls = step["tool_calls"].as_array().cloned().unwrap_or_default();
            match step["status"].as_str() {
                Some("ERROR") => child.error = Some(error_text(step).unwrap_or_default()),
                Some("DONE") => child.error = None,
                _ => {}
            }
            if let Some(thinking) = step["thinking"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
            {
                updates.push(json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "messageId": format!("{id}-{index}-thinking"),
                    "content": { "type": "text", "text": thinking },
                }));
            }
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
                let failed = kind.contains("ERROR") || failed;
                let text = if failed {
                    error_text(step).unwrap_or_else(|| result_text(step))
                } else {
                    result_text(step)
                };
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
                        "content": { "type": "text", "text": text },
                    }],
                }));
            }
        }
    }
    updates
}

/// The error a step tells of, else its own text.
fn error_text(step: &Value) -> Option<String> {
    [&step["error"], &step["content"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(capped)
}

/// A tool's result without the times `agy` writes ahead of it.
fn result_text(step: &Value) -> String {
    let content = step["content"].as_str().unwrap_or_default();
    let text: Vec<&str> = content
        .lines()
        .skip_while(|line| line.starts_with("Created At:") || line.starts_with("Completed At:"))
        .collect();
    capped(&text.join("\n"))
}

fn capped(text: &str) -> String {
    match text.char_indices().nth(STEP_TEXT_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// What kind of call ACP reports `agy`'s tool `name` as.
fn kind_of(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "run_command" | "bash" | "shell" => "execute",
        "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => "edit",
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "list_dir" => "read",
        "grep_search" | "find_by_name" | "glob" | "ripgrep" => "search",
        "search_web" | "web_search" | "read_url_content" | "fetch_url" => "fetch",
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
                ProviderOutput::ContextUsage(_)
                    | ProviderOutput::ContextUsageCleared
                    | ProviderOutput::TaskList { .. }
                    | ProviderOutput::CompactionStarted { .. }
                    | ProviderOutput::CompactionFinished { .. }
                    | ProviderOutput::CompactionFailed { .. }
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
