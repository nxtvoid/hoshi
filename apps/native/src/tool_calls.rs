//! How a tool call reads in the transcript: its action, a verb and its target, and what a
//! run of calls did, from the call's name and JSON input.

use std::collections::HashMap;
use std::ops::Range;

use hoshi_ui::CodePart;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolAction {
    Command,
    Edit,
    Read,
    Search,
    Web,
    Hoshi(HoshiTool),
    Other,
}

/// What a call to one of hoshi's own tools counts as in a run's summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HoshiTool {
    HtmlPreview,
    HtmlRender,
    Delegate,
    TaskStatus,
    TaskCancel,
    ThreadList,
    ThreadRead,
    ThreadSend,
    ThreadWait,
    ThreadSnooze,
    ThreadLaunch,
    SendToUser,
    MoveToWorktree,
    OpenPullRequest,
    LinkPullRequest,
    UnlinkPullRequest,
    AdoptTaskBranch,
    ReadPullRequest,
    ActOnPullRequest,
    PipelineLogs,
    PipelineRerun,
    SearchIssues,
    ReadIssue,
    ActOnIssue,
    DeleteIssue,
    TryToDeleteIssue,
    AskToDeleteIssue,
    WatchIssue,
    UnwatchIssue,
    WatchPullRequest,
    UnwatchPullRequest,
    BackgroundWait,
    Browser,
}

const HOSHI_PREFIX: &str = "mcp__hoshi__";

/// What a call that may not have deleted its issue goes by; see [`named_by_outcome`].
const TRIED_ISSUE: &str = "jira_delete_issue:tried";

/// The name a call is told by. One that deletes an issue and failed, as when the user didn't
/// allow it, has one of its own, so nothing says that the issue is gone, nor that it
/// stays: a stopped or cut call can still have deleted it.
pub fn named_by_outcome(name: &str, is_error: bool, interrupted: bool) -> &str {
    if (is_error || interrupted) && name == "mcp__hoshi__jira_delete_issue" {
        return "mcp__hoshi__jira_delete_issue:tried";
    }
    name
}

/// The name a call is counted by in a summary, where one still waiting for the user to allow
/// it hasn't deleted anything.
pub fn named_in_summary(name: &str, answered: bool, is_error: bool, interrupted: bool) -> &str {
    if !answered && !is_error && !interrupted && name == "mcp__hoshi__jira_delete_issue" {
        return "mcp__hoshi__jira_delete_issue:asked";
    }
    named_by_outcome(name, is_error, interrupted)
}

/// One of hoshi's own tools, by its name without the server.
fn hoshi_tool(name: &str) -> Option<&str> {
    name.strip_prefix(HOSHI_PREFIX)
        .filter(|tool| hoshi_group(tool).is_some())
}

fn hoshi_group(tool: &str) -> Option<HoshiTool> {
    Some(match tool {
        "html_preview" => HoshiTool::HtmlPreview,
        "html_render" => HoshiTool::HtmlRender,
        "delegate_task" => HoshiTool::Delegate,
        "task_status" => HoshiTool::TaskStatus,
        "task_cancel" => HoshiTool::TaskCancel,
        "thread_list" => HoshiTool::ThreadList,
        "thread_read" => HoshiTool::ThreadRead,
        "thread_send" => HoshiTool::ThreadSend,
        "thread_wait" => HoshiTool::ThreadWait,
        "thread_snooze" => HoshiTool::ThreadSnooze,
        "thread_launch" => HoshiTool::ThreadLaunch,
        "send_to_user" => HoshiTool::SendToUser,
        "move_to_worktree" => HoshiTool::MoveToWorktree,
        "create_pull_request" => HoshiTool::OpenPullRequest,
        "link_pull_request" => HoshiTool::LinkPullRequest,
        "unlink_pull_request" => HoshiTool::UnlinkPullRequest,
        "adopt_task_branch" => HoshiTool::AdoptTaskBranch,
        "pull_request_read" => HoshiTool::ReadPullRequest,
        "pull_request_act" => HoshiTool::ActOnPullRequest,
        "pipeline_logs" => HoshiTool::PipelineLogs,
        "pipeline_rerun" => HoshiTool::PipelineRerun,
        "jira_search" => HoshiTool::SearchIssues,
        "jira_read" => HoshiTool::ReadIssue,
        "jira_act" | "jira_order_subtasks" => HoshiTool::ActOnIssue,
        "jira_delete_issue" => HoshiTool::DeleteIssue,
        TRIED_ISSUE => HoshiTool::TryToDeleteIssue,
        "jira_delete_issue:asked" => HoshiTool::AskToDeleteIssue,
        "jira_watch" => HoshiTool::WatchIssue,
        "jira_unwatch" => HoshiTool::UnwatchIssue,
        "watch_pull_request" => HoshiTool::WatchPullRequest,
        "unwatch_pull_request" => HoshiTool::UnwatchPullRequest,
        "await_background_tasks" => HoshiTool::BackgroundWait,
        "preview_open"
        | "preview_navigate"
        | "preview_snapshot"
        | "preview_act"
        | "preview_evaluate"
        | "preview_wait_for"
        | "preview_resize"
        | "preview_set_appearance"
        | "preview_status"
        | "preview_close" => HoshiTool::Browser,
        _ => return None,
    })
}

/// What a call to one of hoshi's tools does while it runs, or did once done: "Previewed an
/// HTML page".
pub fn hoshi_label(name: &str, running: bool) -> Option<String> {
    use crate::m;
    let (live, done) = match hoshi_tool(name)? {
        "html_preview" => (
            m::hoshi_tool_live_html_preview(),
            m::hoshi_tool_done_html_preview(),
        ),
        "html_render" => (
            m::hoshi_tool_live_html_render(),
            m::hoshi_tool_done_html_render(),
        ),
        "delegate_task" => (m::hoshi_tool_live_delegate(), m::hoshi_tool_done_delegate()),
        "task_status" => (
            m::hoshi_tool_live_task_status(),
            m::hoshi_tool_done_task_status(),
        ),
        "task_cancel" => (
            m::hoshi_tool_live_task_cancel(),
            m::hoshi_tool_done_task_cancel(),
        ),
        "thread_list" => (
            m::hoshi_tool_live_thread_list(),
            m::hoshi_tool_done_thread_list(),
        ),
        "thread_read" => (
            m::hoshi_tool_live_thread_read(),
            m::hoshi_tool_done_thread_read(),
        ),
        "thread_send" => (
            m::hoshi_tool_live_thread_send(),
            m::hoshi_tool_done_thread_send(),
        ),
        "thread_wait" => (
            m::hoshi_tool_live_thread_wait(),
            m::hoshi_tool_done_thread_wait(),
        ),
        "thread_snooze" => (
            m::hoshi_tool_live_thread_snooze(),
            m::hoshi_tool_done_thread_snooze(),
        ),
        "thread_launch" => (
            m::hoshi_tool_live_thread_launch(),
            m::hoshi_tool_done_thread_launch(),
        ),
        "send_to_user" => (
            m::hoshi_tool_live_send_to_user(),
            m::hoshi_tool_done_send_to_user(),
        ),
        "move_to_worktree" => (
            m::hoshi_tool_live_move_to_worktree(),
            m::hoshi_tool_done_move_to_worktree(),
        ),
        "create_pull_request" => (
            m::hoshi_tool_live_open_pull_request(),
            m::hoshi_tool_done_open_pull_request(),
        ),
        "link_pull_request" => (
            m::hoshi_tool_live_link_pull_request(),
            m::hoshi_tool_done_link_pull_request(),
        ),
        "unlink_pull_request" => (
            m::hoshi_tool_live_unlink_pull_request(),
            m::hoshi_tool_done_unlink_pull_request(),
        ),
        "adopt_task_branch" => (
            m::hoshi_tool_live_adopt_task_branch(),
            m::hoshi_tool_done_adopt_task_branch(),
        ),
        "pull_request_read" => (
            m::hoshi_tool_live_read_pull_request(),
            m::hoshi_tool_done_read_pull_request(),
        ),
        "pull_request_act" => (
            m::hoshi_tool_live_act_on_pull_request(),
            m::hoshi_tool_done_act_on_pull_request(),
        ),
        "pipeline_logs" => (
            m::hoshi_tool_live_pipeline_logs(),
            m::hoshi_tool_done_pipeline_logs(),
        ),
        "pipeline_rerun" => (
            m::hoshi_tool_live_pipeline_rerun(),
            m::hoshi_tool_done_pipeline_rerun(),
        ),
        "jira_search" => (
            m::hoshi_tool_live_search_issues(),
            m::hoshi_tool_done_search_issues(),
        ),
        "jira_read" => (
            m::hoshi_tool_live_read_issue(),
            m::hoshi_tool_done_read_issue(),
        ),
        "jira_act" | "jira_order_subtasks" => (
            m::hoshi_tool_live_act_on_issue(),
            m::hoshi_tool_done_act_on_issue(),
        ),
        TRIED_ISSUE => (
            m::hoshi_tool_live_delete_issue(),
            m::hoshi_tool_done_try_to_delete_issue(),
        ),
        "jira_delete_issue" => (
            m::hoshi_tool_live_delete_issue(),
            m::hoshi_tool_done_delete_issue(),
        ),
        "jira_watch" => (
            m::hoshi_tool_live_watch_issue(),
            m::hoshi_tool_done_watch_issue(),
        ),
        "jira_unwatch" => (
            m::hoshi_tool_live_unwatch_issue(),
            m::hoshi_tool_done_unwatch_issue(),
        ),
        "watch_pull_request" => (
            m::hoshi_tool_live_watch_pull_request(),
            m::hoshi_tool_done_watch_pull_request(),
        ),
        "unwatch_pull_request" => (
            m::hoshi_tool_live_unwatch_pull_request(),
            m::hoshi_tool_done_unwatch_pull_request(),
        ),
        "await_background_tasks" => (
            m::hoshi_tool_live_background_wait(),
            m::hoshi_tool_done_background_wait(),
        ),
        "preview_open" => (
            m::hoshi_tool_live_browser_open(),
            m::hoshi_tool_done_browser_open(),
        ),
        "preview_navigate" => (
            m::hoshi_tool_live_browser_navigate(),
            m::hoshi_tool_done_browser_navigate(),
        ),
        "preview_snapshot" => (
            m::hoshi_tool_live_browser_snapshot(),
            m::hoshi_tool_done_browser_snapshot(),
        ),
        "preview_evaluate" => (
            m::hoshi_tool_live_browser_evaluate(),
            m::hoshi_tool_done_browser_evaluate(),
        ),
        "preview_wait_for" => (
            m::hoshi_tool_live_browser_wait(),
            m::hoshi_tool_done_browser_wait(),
        ),
        "preview_resize" => (
            m::hoshi_tool_live_browser_resize(),
            m::hoshi_tool_done_browser_resize(),
        ),
        "preview_set_appearance" => (
            m::hoshi_tool_live_browser_appearance(),
            m::hoshi_tool_done_browser_appearance(),
        ),
        "preview_status" => (
            m::hoshi_tool_live_browser_status(),
            m::hoshi_tool_done_browser_status(),
        ),
        "preview_close" => (
            m::hoshi_tool_live_browser_close(),
            m::hoshi_tool_done_browser_close(),
        ),
        _ => (
            m::hoshi_tool_live_browser_act(),
            m::hoshi_tool_done_browser_act(),
        ),
    };
    Some(if running { live } else { done })
}

pub fn tool_action(name: &str) -> ToolAction {
    if let Some(tool) = name.strip_prefix(HOSHI_PREFIX).and_then(hoshi_group) {
        return ToolAction::Hoshi(tool);
    }
    match name {
        "Bash" | "PowerShell" | "BashOutput" => ToolAction::Command,
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => ToolAction::Edit,
        "Read" => ToolAction::Read,
        "Grep" | "Glob" => ToolAction::Search,
        "WebFetch" | "WebSearch" => ToolAction::Web,
        _ => ToolAction::Other,
    }
}

/// Calls that ask the user something, shown as requests rather than among the work.
pub fn is_request(name: &str) -> bool {
    matches!(
        name,
        "AskUserQuestion"
            | "ExitPlanMode"
            | "TodoWrite"
            | "TaskCreate"
            | "TaskUpdate"
            | "TaskList"
            | "TaskGet"
            | "mcp__hoshi__request_secret"
            | "mcp__hoshi__pull_request_images"
    )
}

/// Calls that hand work to another agent, which stand on their own row.
pub fn is_agent(name: &str) -> bool {
    is_subagent(name) || is_delegation(name)
}

pub fn is_subagent(name: &str) -> bool {
    matches!(name, "Agent" | "Task")
}

/// A workflow of agents the agent started in the background, which can be stopped as a
/// subagent can.
pub fn is_workflow(name: &str) -> bool {
    name == "Workflow"
}

/// A task delegated to a child thread, which runs on its own.
pub fn is_delegation(name: &str) -> bool {
    name == "mcp__hoshi__delegate_task"
}

/// A message the agent showed the user, which shows as itself instead of as a call.
pub fn is_send_to_user(name: &str) -> bool {
    name == "mcp__hoshi__send_to_user"
}

/// A page the agent showed the user, on a row of its own.
pub fn is_html_render(name: &str) -> bool {
    name == "mcp__hoshi__html_render"
}

#[derive(Debug, PartialEq, Eq)]
pub struct ToolName {
    pub label: String,
    /// The MCP server an MCP tool comes from.
    pub source: Option<String>,
}

/// An MCP tool's own name, with its server: `mcp__claude_ai_Gmail__send_email` → `send email`
/// from `Gmail`.
pub fn tool_name(name: &str) -> ToolName {
    let words = |text: &str| {
        text.strip_prefix("claude_ai_")
            .unwrap_or(text)
            .replace('_', " ")
            .trim()
            .to_owned()
    };
    let Some((server, tool)) = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
    else {
        return ToolName {
            label: name.to_owned(),
            source: None,
        };
    };
    ToolName {
        label: words(tool),
        source: Some(words(server)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStatus {
    Running,
    Failed,
    Stopped,
    Done,
}

pub fn call_status(has_output: bool, is_error: bool, interrupted: bool) -> CallStatus {
    if interrupted {
        CallStatus::Stopped
    } else if is_error {
        CallStatus::Failed
    } else if has_output {
        CallStatus::Done
    } else {
        CallStatus::Running
    }
}

/// What a call does while it runs, or did once done; `None` for a tool known only by name.
pub fn verb(action: ToolAction, running: bool) -> Option<String> {
    Some(match (action, running) {
        (ToolAction::Command, true) => crate::m::tool_live_command(),
        (ToolAction::Edit, true) => crate::m::tool_live_edit(),
        (ToolAction::Read, true) => crate::m::tool_live_read(),
        (ToolAction::Search, true) => crate::m::tool_live_search(),
        (ToolAction::Web, true) => crate::m::tool_live_web(),
        (ToolAction::Command, false) => crate::m::tool_done_command(),
        (ToolAction::Edit, false) => crate::m::tool_done_edit(),
        (ToolAction::Read, false) => crate::m::tool_done_read(),
        (ToolAction::Search, false) => crate::m::tool_done_search(),
        (ToolAction::Web, false) => crate::m::tool_done_web(),
        (ToolAction::Hoshi(_) | ToolAction::Other, _) => return None,
    })
}

const PATH_KEYS: [&str; 3] = ["file_path", "notebook_path", "path"];
const TARGET_KEYS: [&str; 7] = [
    "command",
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "url",
    "query",
];

fn parse_input(input: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str(input) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Input with nothing in it: blank, JSON `null`, or a JSON object without fields.
pub fn is_empty_input(input: &str) -> bool {
    if input.trim().is_empty() {
        return true;
    }
    match serde_json::from_str(input) {
        Ok(Value::Null) => true,
        Ok(Value::Object(map)) => map.is_empty(),
        _ => false,
    }
}

/// The one argument that says what a call did, with paths made relative to `cwd`.
pub fn tool_target(name: &str, input: &str, cwd: Option<&str>) -> String {
    target_in(name, input, parse_input(input).as_ref(), cwd)
}

/// [`tool_target`] with the input already parsed as `value`.
fn target_in(
    name: &str,
    input: &str,
    value: Option<&Map<String, Value>>,
    cwd: Option<&str>,
) -> String {
    if name == "ToolSearch" || input.trim().is_empty() {
        return String::new();
    }
    let Some(value) = value else {
        return if is_empty_input(input) {
            String::new()
        } else {
            input.to_owned()
        };
    };
    if value.is_empty() {
        return String::new();
    }
    for key in TARGET_KEYS {
        if let Some(Value::String(target)) = value.get(key) {
            return if PATH_KEYS.contains(&key) {
                relative_path(target, cwd)
            } else {
                target.clone()
            };
        }
    }
    if tool_action(name) == ToolAction::Other {
        String::new()
    } else {
        input.to_owned()
    }
}

/// A call's arguments one per line, `key  value`, as an opened row shows them; the input as
/// it came when it isn't a JSON object.
pub fn input_lines(input: &str) -> String {
    let Some(value) = parse_input(input) else {
        return input.to_owned();
    };
    let width = value
        .keys()
        .map(|key| key.chars().count())
        .max()
        .unwrap_or(0);
    value
        .iter()
        .map(|(key, value)| {
            let text = match value {
                Value::String(text) if !text.is_empty() => text.clone(),
                other => other.to_string(),
            };
            format!("{key:width$}  {text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a call that ran on its own reads as: the description its agent gave it, else its
/// target, a command as [`command_preview`] shows it. `true` when it is a command's text.
pub fn task_title(name: &str, input: &str, cwd: Option<&str>) -> (String, bool) {
    let value = parse_input(input);
    let description = value
        .as_ref()
        .and_then(|value| value.get("description")?.as_str().map(one_line))
        .filter(|description| !description.is_empty());
    if let Some(description) = description {
        return (capped(description), false);
    }
    let target = target_in(name, input, value.as_ref(), cwd);
    if target.is_empty() {
        (tool_name(name).label, false)
    } else if tool_action(name) == ToolAction::Command {
        (command_preview(name, &target), true)
    } else {
        (capped(one_line(&target)), false)
    }
}

/// How long a one-line title gets; a row shows less, and a longer text costs every frame.
const MAX_TITLE_CHARS: usize = 300;

fn capped(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(MAX_TITLE_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` as a row draws it: on one line, its runs of spaces as one, cut at 1000 characters.
pub fn row_line(text: &str) -> String {
    let mut line = String::new();
    let mut room = 1_000;
    let mut gap = false;
    for character in text.trim_start().chars() {
        if character.is_whitespace() {
            gap = true;
            continue;
        }
        let taken = if gap { 2 } else { 1 };
        if room < taken {
            break;
        }
        room -= taken;
        if gap {
            line.push(' ');
            gap = false;
        }
        line.push(character);
    }
    line
}

const HIDDEN_BODY: &str = "…";

/// A command on one line: its lines joined as the shell runs them, the body of a heredoc or a
/// PowerShell here-string left out as `…`, cut at 300 characters.
pub fn command_preview(name: &str, command: &str) -> String {
    let command = CommandLines::read(name, command);
    let reading = &command.reading;
    let mut preview = String::new();
    let continuation = if command.powershell { '`' } else { '\\' };
    let mut bodies = reading.bodies.iter().peekable();
    let mut logical: Option<(String, bool)> = None;
    let mut index = 0;
    while index < command.lines.len() && preview.len() <= MAX_TITLE_CHARS * 4 {
        if let Some(body) = bodies.next_if(|body| body.lines.start == index) {
            if !preview.ends_with(HIDDEN_BODY) {
                preview.push(' ');
                preview.push_str(HIDDEN_BODY);
            }
            index = body.lines.end + 1;
            let rest = command
                .lines
                .get(body.lines.end)
                .filter(|_| command.powershell)
                .and_then(|closing| closing.get(2..))
                .map(one_line)
                .unwrap_or_default();
            if !rest.is_empty() {
                preview.push(' ');
                preview.push_str(&rest);
            }
            continue;
        }
        let line = command.lines[index];
        let continued = reading.continued[index];
        let (text, _) = logical.get_or_insert_with(|| (String::new(), reading.joined[index]));
        if continued {
            let line = if command.powershell {
                line.trim_end()
            } else {
                line
            };
            let goes_on = index + 1 < command.lines.len();
            text.push_str(
                line.strip_suffix(continuation)
                    .filter(|_| goes_on)
                    .unwrap_or(line),
            );
        } else {
            text.push_str(line);
        }
        index += 1;
        if !continued && let Some((text, joined)) = logical.take() {
            push_command(&mut preview, &text, joined);
        }
    }
    if let Some((text, joined)) = logical {
        push_command(&mut preview, &text, joined);
    }
    capped(preview)
}

/// Adds a command to a preview, after `; ` or, when it goes on from the one before, a space.
fn push_command(preview: &mut String, text: &str, joined: bool) {
    let line = one_line(text);
    if line.is_empty() {
        return;
    }
    if !preview.is_empty() {
        let together = joined || continues(preview) || line.starts_with(')');
        preview.push_str(if together { " " } else { "; " });
    }
    preview.push_str(&line);
}

/// The parts of a command to color: all of it as shell, and each heredoc's body in the language
/// it feeds, by the program it goes to or the file it writes. PowerShell reads whole as itself.
pub fn command_syntax(name: &str, command: &str) -> Vec<CodePart> {
    let command = CommandLines::read(name, command);
    let all = 0..command.lines.len();
    if command.powershell {
        return vec![(all, "ps1".to_owned())];
    }
    let mut parts = vec![(all, "sh".to_owned())];
    for body in &command.reading.bodies {
        let (line, at) = body.opened_at;
        let mut text = String::new();
        for before in &command.lines[body.command..line] {
            text.push_str(before.strip_suffix('\\').unwrap_or(before));
            text.push(' ');
        }
        let at = text.len() + at;
        text.push_str(command.lines[line]);
        parts.push((body.lines.clone(), body_language(&text, at)));
    }
    parts
}

/// A command's lines, without their line ends, and how they read.
struct CommandLines<'a> {
    lines: Vec<&'a str>,
    powershell: bool,
    reading: Reading,
}

/// Which lines of a command are the bodies of its heredocs or here-strings, and which go on
/// from the line before.
#[derive(Default)]
struct Reading {
    /// In order; a body's closing line is the one at its end.
    bodies: Vec<Body>,
    /// Lines that go on from the one before, after a continuation or inside a quote.
    joined: Vec<bool>,
    /// Lines that end in a continuation, `\` in a shell and `` ` `` in PowerShell.
    continued: Vec<bool>,
    /// The quote a shell's line ends inside, `'` or `"`.
    open_quote: Vec<Option<char>>,
}

struct Body {
    /// The first line of the command that opens it.
    command: usize,
    /// The line that opens it and where on that line, at its `<<`.
    opened_at: (usize, usize),
    lines: Range<usize>,
}

impl<'a> CommandLines<'a> {
    /// Reads a call's command, as PowerShell when the tool is PowerShell or its command lines
    /// look like it, else as a POSIX shell.
    fn read(name: &str, command: &'a str) -> Self {
        let lines: Vec<&str> = command
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        let mut closings = Closings::new(&lines);
        if name != "PowerShell" {
            let reading = read_shell(&lines, &mut closings);
            let mut body = vec![false; lines.len()];
            for line in reading
                .bodies
                .iter()
                .flat_map(|body| body.lines.start..=body.lines.end)
            {
                body[line] = true;
            }
            let powershell = (0..lines.len())
                .filter(|&line| !reading.joined[line] && !body[line])
                .any(|line| {
                    let quote = reading.open_quote[line];
                    looks_powershell(lines[line], line + 1, quote, &mut closings)
                });
            if !powershell {
                return Self {
                    lines,
                    powershell,
                    reading,
                };
            }
        }
        let reading = read_powershell(&lines, &mut closings);
        Self {
            lines,
            powershell: true,
            reading,
        }
    }
}

/// Where the lines that can close a body are. The first heredoc looks line by line; from the
/// second on, lines are indexed by their text, so that looking from each of many openers stays
/// fast.
struct Closings<'a> {
    lines: &'a [&'a str],
    looked: bool,
    /// Lines by their text, and by their text without leading tabs, for heredoc delimiters.
    texts: [Option<HashMap<&'a str, Vec<usize>>>; 2],
    /// Lines that start with `'@` and with `"@`.
    here_strings: Option<[Vec<usize>; 2]>,
}

impl<'a> Closings<'a> {
    fn new(lines: &'a [&'a str]) -> Self {
        Self {
            lines,
            looked: false,
            texts: [None, None],
            here_strings: None,
        }
    }

    /// The first line from `from` on that is `delimiter`, after the tabs `<<-` allows.
    fn heredoc(&mut self, delimiter: &str, tabs: bool, from: usize) -> Option<usize> {
        let text = |line: &'a str| {
            if tabs {
                line.trim_start_matches('\t')
            } else {
                line
            }
        };
        if !self.looked {
            self.looked = true;
            let lines = self.lines.get(from..)?;
            return lines
                .iter()
                .position(|line| text(line) == delimiter)
                .map(|at| from + at);
        }
        let lines = self.lines;
        let texts = self.texts[usize::from(tabs)].get_or_insert_with(|| {
            let mut texts: HashMap<&str, Vec<usize>> = HashMap::new();
            for (at, line) in lines.iter().enumerate() {
                texts.entry(text(line)).or_default().push(at);
            }
            texts
        });
        first_from(texts.get(delimiter)?, from)
    }

    /// The first line from `from` on that starts with `close`, `'@` or `"@`, as PowerShell
    /// wants it: at the start of the line.
    fn here_string(&mut self, close: &str, from: usize) -> Option<usize> {
        let lines = self.lines;
        let here_strings = self.here_strings.get_or_insert_with(|| {
            let mut here_strings = [Vec::new(), Vec::new()];
            for (at, line) in lines.iter().enumerate() {
                match line.get(..2) {
                    Some("'@") => here_strings[0].push(at),
                    Some("\"@") => here_strings[1].push(at),
                    _ => {}
                }
            }
            here_strings
        });
        first_from(&here_strings[usize::from(close != "'@")], from)
    }
}

fn first_from(lines: &[usize], from: usize) -> Option<usize> {
    lines
        .get(lines.partition_point(|line| *line < from))
        .copied()
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
    Backtick,
    /// `$(…)`, with how many of its own parentheses are open.
    Substitution(u32),
    /// `$((…))` or `((…))`, where `<<` shifts.
    Arithmetic(u32),
}

/// The heredoc bodies of a POSIX shell command and the lines that go on from the one before. A
/// heredoc whose delimiter never comes has no body: its lines read as commands.
fn read_shell(lines: &[&str], closings: &mut Closings) -> Reading {
    let mut quotes = Vec::new();
    let mut pending: Vec<Heredoc> = Vec::new();
    let mut reading = Reading {
        bodies: Vec::new(),
        joined: vec![false; lines.len()],
        continued: vec![false; lines.len()],
        open_quote: vec![None; lines.len()],
    };
    let mut continued = false;
    let mut command = 0;
    let mut index = 0;
    while index < lines.len() {
        reading.joined[index] = continued || in_word(&quotes);
        if !reading.joined[index] {
            command = index;
        }
        let opened = pending.len();
        continued = scan_shell(lines[index], &mut quotes, &mut pending);
        reading.continued[index] = continued;
        reading.open_quote[index] = match quotes.last() {
            Some(Quote::Single) => Some('\''),
            Some(Quote::Double) => Some('"'),
            _ => None,
        };
        for heredoc in &mut pending[opened..] {
            heredoc.command = command;
            heredoc.line = index;
        }
        index += 1;
        if continued || in_word(&quotes) {
            continue;
        }
        for heredoc in pending.drain(..) {
            if let Some(closing) = closings.heredoc(&heredoc.delimiter, heredoc.tabs, index) {
                reading.bodies.push(Body {
                    command: heredoc.command,
                    opened_at: (heredoc.line, heredoc.at),
                    lines: index..closing,
                });
                index = closing + 1;
            }
        }
    }
    reading
}

/// Whether a line break here falls inside a word, in a quote or arithmetic, rather than ending
/// a command line.
fn in_word(quotes: &[Quote]) -> bool {
    matches!(
        quotes.last(),
        Some(Quote::Single | Quote::Double | Quote::Backtick | Quote::Arithmetic(_))
    )
}

/// A heredoc a line opens: its delimiter, whether `<<-` lets tabs indent it, and where it opens,
/// the command and line left for the caller to fill in.
struct Heredoc {
    delimiter: String,
    tabs: bool,
    command: usize,
    line: usize,
    /// The byte of its `<<` on its line.
    at: usize,
}

/// Reads a line of shell, keeping track of quotes across lines and adding the heredocs it opens;
/// `true` when it ends in a `\` that joins the next line to it.
fn scan_shell(line: &str, quotes: &mut Vec<Quote>, heredocs: &mut Vec<Heredoc>) -> bool {
    let bytes = line.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        match (quotes.last_mut(), bytes[at]) {
            (Some(Quote::Single), b'\'') | (Some(Quote::Double), b'"') => {
                quotes.pop();
            }
            (Some(Quote::Backtick), b'`') => {
                quotes.pop();
            }
            (Some(Quote::Single), _) => {}
            (Some(Quote::Double | Quote::Backtick), b'\\') => at += 1,
            (Some(Quote::Arithmetic(open)), b'(') => *open += 1,
            (Some(Quote::Arithmetic(0)), b')') if rest.starts_with(b"))") => {
                quotes.pop();
                at += 1;
            }
            (Some(Quote::Arithmetic(open)), b')') => *open = open.saturating_sub(1),
            (Some(Quote::Arithmetic(_)), _) => {}
            (_, b'$') if rest.starts_with(b"$((") => {
                quotes.push(Quote::Arithmetic(0));
                at += 2;
            }
            (_, b'$') if rest.starts_with(b"$(") => {
                quotes.push(Quote::Substitution(0));
                at += 1;
            }
            (Some(Quote::Double), b'`') => quotes.push(Quote::Backtick),
            (Some(Quote::Double | Quote::Backtick), _) => {}
            (_, b'\\') if at + 1 == bytes.len() => return true,
            (_, b'\\') => at += 1,
            (_, b'\'') => quotes.push(Quote::Single),
            (_, b'"') => quotes.push(Quote::Double),
            (_, b'`') => quotes.push(Quote::Backtick),
            (_, b'#') if at == 0 || b" \t;&|(".contains(&bytes[at - 1]) => return false,
            (_, b'(') if rest.starts_with(b"((") => {
                quotes.push(Quote::Arithmetic(0));
                at += 1;
            }
            (Some(Quote::Substitution(open)), b'(') => *open += 1,
            (Some(Quote::Substitution(0)), b')') => {
                quotes.pop();
            }
            (Some(Quote::Substitution(open)), b')') => *open -= 1,
            (_, b'<') if rest.starts_with(b"<<<") => at += 2,
            (_, b'<') if rest.starts_with(b"<<") => {
                at += 1;
                let after = &line[at + 1..];
                if let Some((delimiter, length)) = heredoc_delimiter(after) {
                    heredocs.push(Heredoc {
                        delimiter,
                        tabs: after.starts_with('-'),
                        command: 0,
                        line: 0,
                        at: at - 1,
                    });
                    at += length;
                }
            }
            _ => {}
        }
        at += 1;
    }
    false
}

/// The delimiter of the heredoc whose `<<` comes right before `after`, its quotes removed, and
/// how many bytes of `after` it takes.
fn heredoc_delimiter(after: &str) -> Option<(String, usize)> {
    let start = after.len() - after.strip_prefix('-').unwrap_or(after).trim_start().len();
    let mut delimiter = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut quoted = false;
    let mut end = after.len();
    for (at, char) in after[start..].char_indices() {
        match (quote, char) {
            _ if escaped => {
                delimiter.push(char);
                escaped = false;
            }
            (Some(open), _) if char == open => quote = None,
            (Some(_), _) => delimiter.push(char),
            (None, '\'' | '"') => {
                quote = Some(char);
                quoted = true;
            }
            (None, '\\') => {
                escaped = true;
                quoted = true;
            }
            (None, _) if char.is_whitespace() || ";&|<>()".contains(char) => {
                end = start + at;
                break;
            }
            (None, _) => delimiter.push(char),
        }
    }
    let word = delimiter.starts_with(|char: char| char.is_alphanumeric() || char == '_');
    (word || quoted && !delimiter.is_empty()).then_some((delimiter, end))
}

/// The here-string bodies of a PowerShell command and the lines a trailing `` ` `` joins to the
/// one before. A here-string that never closes has no body.
fn read_powershell(lines: &[&str], closings: &mut Closings) -> Reading {
    let continued: Vec<bool> = lines
        .iter()
        .map(|line| line.trim_end().ends_with('`'))
        .collect();
    let mut reading = Reading {
        bodies: Vec::new(),
        joined: vec![false; lines.len()],
        continued,
        open_quote: vec![None; lines.len()],
    };
    let mut opener = 0;
    let mut index = 0;
    while index < lines.len() {
        reading.joined[index] = index > 0 && reading.continued[index - 1];
        if !reading.joined[index] {
            opener = index;
        }
        let line = lines[index];
        index += 1;
        let Some(closing) = here_string(line).and_then(|close| closings.here_string(close, index))
        else {
            continue;
        };
        reading.bodies.push(Body {
            command: opener,
            opened_at: (opener, 0),
            lines: index..closing,
        });
        index = closing + 1;
    }
    reading
}

/// The start of the line that closes the here-string `line` opens, `'@` or `"@`.
fn here_string(line: &str) -> Option<&'static str> {
    let line = line.trim_end();
    let (before, close) = if let Some(before) = line.strip_suffix("@'") {
        (before, "'@")
    } else {
        (line.strip_suffix("@\"")?, "\"@")
    };
    before
        .chars()
        .next_back()
        .is_none_or(|char| char.is_whitespace() || "=(,+".contains(char))
        .then_some(close)
}

const POWERSHELL_VERBS: &[&str] = &[
    "Add",
    "Clear",
    "Close",
    "Copy",
    "Enter",
    "Exit",
    "Find",
    "Format",
    "Get",
    "Hide",
    "Join",
    "Move",
    "New",
    "Open",
    "Pop",
    "Push",
    "Remove",
    "Rename",
    "Reset",
    "Resize",
    "Search",
    "Select",
    "Set",
    "Show",
    "Skip",
    "Split",
    "Switch",
    "Connect",
    "Disconnect",
    "Read",
    "Receive",
    "Send",
    "Write",
    "Compare",
    "Compress",
    "ConvertFrom",
    "ConvertTo",
    "Expand",
    "Export",
    "Group",
    "Import",
    "Measure",
    "Out",
    "Save",
    "Update",
    "Disable",
    "Enable",
    "Install",
    "Invoke",
    "Register",
    "Restart",
    "Resume",
    "Start",
    "Stop",
    "Uninstall",
    "Unregister",
    "Wait",
    "Resolve",
    "Test",
    "Trace",
    "ForEach",
    "Where",
    "Sort",
    "Tee",
];

/// Whether a line that starts a command reads as PowerShell: it runs a cmdlet, sets a variable
/// or opens a here-string that a line from `next` on closes. A shell would read the opener's
/// quote as one it opens, so the line must end inside that quote, `open_quote`.
fn looks_powershell(
    line: &str,
    next: usize,
    open_quote: Option<char>,
    closings: &mut Closings,
) -> bool {
    let line = line.trim();
    let word = line.split_whitespace().next().unwrap_or_default();
    let cmdlet = word.split_once('-').is_some_and(|(verb, noun)| {
        POWERSHELL_VERBS.contains(&verb)
            && noun.starts_with(|char: char| char.is_ascii_uppercase())
            && noun.chars().all(|char| char.is_ascii_alphanumeric())
    });
    let assigns = line.strip_prefix('$').is_some_and(|rest| {
        rest.get(..4)
            .is_some_and(|scope| scope.eq_ignore_ascii_case("env:"))
            || rest.split_once('=').is_some_and(|(name, _)| {
                let name = name.trim();
                !name.is_empty()
                    && name
                        .chars()
                        .all(|char| char.is_alphanumeric() || char == '_')
            })
    });
    cmdlet
        || assigns
        || here_string(line).is_some_and(|close| {
            open_quote == close.chars().next() && closings.here_string(close, next).is_some()
        })
}

/// The language of the body a heredoc's command opens: the program it feeds, else the extension
/// of the file it writes; empty when neither tells.
fn body_language(line: &str, at: usize) -> String {
    let start = line[..at]
        .rfind(['&', '|', ';', '(', '`'])
        .map_or(0, |separator| separator + 1);
    let rest = &line[at..];
    let end = [rest.find("&&"), rest.find("||"), rest.find(';')]
        .into_iter()
        .flatten()
        .min()
        .map_or(line.len(), |separator| at + separator);
    let command = &line[start..end];
    let language = match feeding_program(command).as_str() {
        "python" | "py" | "pypy" | "uv" => "py",
        "node" | "nodejs" => "js",
        "deno" | "bun" | "tsx" | "ts-node" => "ts",
        "ruby" | "irb" => "rb",
        "perl" => "pl",
        "php" => "php",
        "lua" | "luajit" => "lua",
        "psql" | "mysql" | "sqlite" | "duckdb" => "sql",
        "bash" | "sh" | "zsh" | "dash" | "ksh" => "sh",
        "pwsh" | "powershell" => "ps1",
        _ => "",
    };
    if language.is_empty() {
        written_extension(command).unwrap_or_default()
    } else {
        language.to_owned()
    }
}

/// The name of the program a heredoc's `<<` feeds, without its path, `.exe` or version.
fn feeding_program(command: &str) -> String {
    let before = &command[..command.find("<<").unwrap_or(command.len())];
    let segment = before
        .rsplit(['&', '|', ';', '(', '`'])
        .next()
        .unwrap_or_default();
    let program = segment
        .split_whitespace()
        .find(|word| {
            let assigns = word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|char| char.is_alphanumeric() || char == '_')
            });
            !assigns
                && !matches!(
                    *word,
                    "sudo" | "env" | "exec" | "time" | "command" | "nohup"
                )
        })
        .unwrap_or_default();
    let program = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let program = program.strip_suffix(".exe").unwrap_or(program);
    program
        .trim_end_matches(|char: char| char.is_ascii_digit() || char == '.')
        .to_owned()
}

/// The extension of the file a command writes with `>`, `>>` or `tee`.
fn written_extension(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    tokens.iter().enumerate().find_map(|(at, token)| {
        let token = token.trim_start_matches('1');
        let target = match token.strip_prefix(">>").or_else(|| token.strip_prefix('>')) {
            Some("") => tokens.get(at + 1).copied(),
            Some(rest) => Some(rest),
            None if token == "tee" => tokens[at + 1..]
                .iter()
                .find(|token| !token.starts_with('-'))
                .copied(),
            None => None,
        }?;
        let target = target.trim_end_matches([';', '|', '&', ')']);
        let target = target.trim_matches(['\'', '"']);
        let (_, extension) = target.rsplit_once('.')?;
        (!extension.is_empty() && !extension.contains(['/', '\\'])).then(|| extension.to_owned())
    })
}

/// Whether a command's next line goes on as part of `preview`'s last, rather than as a
/// command of its own.
fn continues(preview: &str) -> bool {
    let last_word = preview.rsplit(' ').next().unwrap_or_default();
    matches!(last_word, "do" | "then" | "else")
        || ["|", "&&", "||", "{", "(", ","]
            .iter()
            .any(|end| preview.ends_with(end))
}

pub fn relative_path(path: &str, cwd: Option<&str>) -> String {
    let Some(cwd) = cwd else {
        return path.to_owned();
    };
    let normalize = |value: &str| value.replace('\\', "/").trim_end_matches('/').to_owned();
    let (target, root) = (normalize(path), normalize(cwd));
    let windows = root.as_bytes().get(1) == Some(&b':')
        && root.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && root.as_bytes().get(2) == Some(&b'/');
    let compare = |value: &str| {
        if windows {
            value.to_lowercase()
        } else {
            value.to_owned()
        }
    };
    if compare(&target) == compare(&root) {
        return ".".into();
    }
    if compare(&target).starts_with(&format!("{}/", compare(&root))) {
        return target[root.len() + 1..].to_owned();
    }
    path.to_owned()
}

/// What a run of calls did, per action; `None` stands for the actions left unnamed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SummaryPart {
    pub action: Option<ToolAction>,
    pub count: usize,
}

const MAX_SUMMARY_ACTIONS: usize = 2;

fn priority(action: ToolAction) -> u8 {
    match action {
        ToolAction::Command | ToolAction::Edit => 0,
        ToolAction::Read | ToolAction::Search | ToolAction::Web | ToolAction::Hoshi(_) => 1,
        ToolAction::Other => 2,
    }
}

/// Counts per action, in the order they first ran: the two most telling are named, the rest
/// counted together. Edits count the files they touched. Takes `(name, input)` per call.
pub fn summarize<'a>(calls: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<SummaryPart> {
    let mut groups: Vec<(ToolAction, Vec<&str>)> = Vec::new();
    let mut total = 0;
    for (name, input) in calls {
        total += 1;
        let action = tool_action(name);
        match groups.iter_mut().find(|(known, _)| *known == action) {
            Some((_, inputs)) => inputs.push(input),
            None => groups.push((action, vec![input])),
        }
    }
    let mut named: Vec<_> = groups.iter().enumerate().collect();
    named.sort_by_key(|(index, (action, _))| (priority(*action), *index));
    named.truncate(MAX_SUMMARY_ACTIONS);
    named.sort_by_key(|(index, _)| *index);
    let calls: usize = named.iter().map(|(_, (_, inputs))| inputs.len()).sum();
    let mut parts: Vec<_> = named
        .into_iter()
        .map(|(_, (action, inputs))| SummaryPart {
            action: Some(*action),
            count: if *action == ToolAction::Edit {
                edited_files(inputs)
            } else {
                inputs.len()
            },
        })
        .collect();
    if total > calls {
        parts.push(SummaryPart {
            action: None,
            count: total - calls,
        });
    }
    parts
}

fn edited_files(inputs: &[&str]) -> usize {
    let mut files = std::collections::HashSet::new();
    let mut unnamed = 0;
    for input in inputs {
        let path = parse_input(input).and_then(|value| {
            PATH_KEYS.iter().find_map(|key| {
                value
                    .get(*key)?
                    .as_str()
                    .map(|path| path.replace('\\', "/"))
            })
        });
        match path {
            Some(path) => {
                files.insert(path);
            }
            None => unnamed += 1,
        }
    }
    files.len() + unnamed
}

fn hoshi_summary(tool: HoshiTool, count: usize) -> String {
    use crate::m;
    match tool {
        HoshiTool::HtmlPreview => m::hoshi_summary_html_preview(count),
        HoshiTool::HtmlRender => m::hoshi_summary_html_render(count),
        HoshiTool::Delegate => m::hoshi_summary_delegate(count),
        HoshiTool::TaskStatus => m::hoshi_summary_task_status(count),
        HoshiTool::TaskCancel => m::hoshi_summary_task_cancel(count),
        HoshiTool::ThreadList => m::hoshi_summary_thread_list(count),
        HoshiTool::ThreadRead => m::hoshi_summary_thread_read(count),
        HoshiTool::ThreadSend => m::hoshi_summary_thread_send(count),
        HoshiTool::ThreadWait => m::hoshi_summary_thread_wait(count),
        HoshiTool::ThreadSnooze => m::hoshi_summary_thread_snooze(count),
        HoshiTool::ThreadLaunch => m::hoshi_summary_thread_launch(count),
        HoshiTool::SendToUser => m::hoshi_summary_send_to_user(count),
        HoshiTool::MoveToWorktree => m::hoshi_summary_move_to_worktree(count),
        HoshiTool::OpenPullRequest => m::hoshi_summary_open_pull_request(count),
        HoshiTool::LinkPullRequest => m::hoshi_summary_link_pull_request(count),
        HoshiTool::UnlinkPullRequest => m::hoshi_summary_unlink_pull_request(count),
        HoshiTool::AdoptTaskBranch => m::hoshi_summary_adopt_task_branch(count),
        HoshiTool::ReadPullRequest => m::hoshi_summary_read_pull_request(count),
        HoshiTool::ActOnPullRequest => m::hoshi_summary_act_on_pull_request(count),
        HoshiTool::PipelineLogs => m::hoshi_summary_pipeline_logs(count),
        HoshiTool::PipelineRerun => m::hoshi_summary_pipeline_rerun(count),
        HoshiTool::SearchIssues => m::hoshi_summary_search_issues(count),
        HoshiTool::ReadIssue => m::hoshi_summary_read_issue(count),
        HoshiTool::ActOnIssue => m::hoshi_summary_act_on_issue(count),
        HoshiTool::AskToDeleteIssue => m::hoshi_summary_ask_to_delete_issue(count),
        HoshiTool::TryToDeleteIssue => m::hoshi_summary_try_to_delete_issue(count),
        HoshiTool::DeleteIssue => m::hoshi_summary_delete_issue(count),
        HoshiTool::WatchIssue => m::hoshi_summary_watch_issue(count),
        HoshiTool::UnwatchIssue => m::hoshi_summary_unwatch_issue(count),
        HoshiTool::WatchPullRequest => m::hoshi_summary_watch_pull_request(count),
        HoshiTool::UnwatchPullRequest => m::hoshi_summary_unwatch_pull_request(count),
        HoshiTool::BackgroundWait => m::hoshi_summary_background_wait(count),
        HoshiTool::Browser => m::hoshi_summary_browser(count),
    }
}

/// "Searched code 2 times and read 3 files".
pub fn summary_text(parts: &[SummaryPart]) -> String {
    let phrases: Vec<String> = parts
        .iter()
        .map(|part| match part.action {
            Some(ToolAction::Command) => crate::m::tool_summary_command(part.count),
            Some(ToolAction::Edit) => crate::m::tool_summary_edit(part.count),
            Some(ToolAction::Read) => crate::m::tool_summary_read(part.count),
            Some(ToolAction::Search) => crate::m::tool_summary_search(part.count),
            Some(ToolAction::Web) => crate::m::tool_summary_web(part.count),
            Some(ToolAction::Hoshi(tool)) => hoshi_summary(tool, part.count),
            Some(ToolAction::Other) => crate::m::tool_summary_other(part.count),
            None => crate::m::tool_summary_others(part.count),
        })
        .collect();
    let sentence = match phrases.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => crate::m::list_of_two(first, second),
        [rest @ .., last] => crate::m::list_of_many(last, rest.join(", ")),
    };
    let mut chars = sentence.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => sentence,
    }
}

/// One line of reasoning to show while it is folded: the latest while it streams, the first
/// once it is done, without markdown marks.
pub fn reasoning_preview(text: &str, streaming: bool) -> String {
    let mut lines = text
        .lines()
        .map(crate::markdown::plain_text)
        .filter(|line| !line.is_empty());
    let line = if streaming {
        lines.next_back()
    } else {
        lines.next()
    };
    line.unwrap_or_default()
}

const THOUGHT_SOURCE_CHARS: usize = 4000;

/// What a thought is about, as a running group shows it above its action: its bold heading
/// when it opens with one, else its first sentence, without markdown marks.
pub fn thought_line(thought: &str) -> String {
    let source: String = thought.chars().take(THOUGHT_SOURCE_CHARS).collect();
    let first = source.trim_start().lines().next().unwrap_or_default();
    if let Some(heading) = first
        .trim_end()
        .strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
        .filter(|heading| !heading.is_empty() && !heading.contains('*'))
    {
        return crate::markdown::plain_text(heading);
    }
    let text = crate::markdown::plain_text(&source);
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for (at, &(_, char)) in chars.iter().enumerate() {
        if !matches!(char, '.' | '?' | '!') {
            continue;
        }
        let mut end = at + 1;
        if chars
            .get(end)
            .is_some_and(|(_, next)| matches!(next, '"' | '\'' | '\u{201d}' | '\u{2019}' | ')'))
        {
            end += 1;
        }
        if chars.get(end).is_some_and(|(_, next)| next.is_whitespace()) {
            return text[..chars[end].0].to_owned();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{
        CallStatus, HoshiTool, SummaryPart, ToolAction, ToolName, call_status, command_preview,
        command_syntax, hoshi_label, input_lines, is_empty_input, named_by_outcome,
        named_in_summary, reasoning_preview, relative_path, row_line, summarize, summary_text,
        task_title, thought_line, tool_action, tool_name, tool_target, verb,
    };

    #[test]
    fn a_row_reads_as_one_line_without_the_gaps_of_its_indentation() {
        assert_eq!(
            row_line("cd /home/dev/project\npython3 - <<'E'\nd='\t\t        set(1)\r\n'"),
            "cd /home/dev/project python3 - <<'E' d=' set(1) '"
        );
        assert_eq!(row_line(" \n "), "");
        assert_eq!(row_line(&"é".repeat(5_000)).chars().count(), 1_000);
        let words = row_line(&"word ".repeat(5_000));
        assert!((990..=1_000).contains(&words.chars().count()));
    }

    #[test]
    fn a_command_reads_as_one_line_without_the_body_it_feeds_itself() {
        assert_eq!(
            command_preview(
                "Bash",
                "python3 - <<'EOF'\np = 'build.gradle'\nprint(p)\nEOF"
            ),
            "python3 - <<'EOF' …"
        );
        assert_eq!(
            command_preview(
                "Bash",
                "cat > notes.txt <<-EOF\n\thello\n\tEOF\n\ncargo test"
            ),
            "cat > notes.txt <<-EOF …; cargo test"
        );
        assert_eq!(
            command_preview(
                "Bash",
                "$text = @'\nline one\n'@ | Set-Content notes.txt\nGet-Item notes.txt"
            ),
            "$text = @' … | Set-Content notes.txt; Get-Item notes.txt"
        );
        assert_eq!(
            command_preview(
                "Bash",
                "cd /home/dev/project &&\n  cargo build \\\n    --release"
            ),
            "cd /home/dev/project && cargo build --release"
        );
        assert_eq!(
            command_preview("Bash", "for file in a b; do\n  echo $file\ndone"),
            "for file in a b; do echo $file; done"
        );
        assert_eq!(
            command_preview("Bash", "python -c \"print(1<<2)\" <<< input"),
            "python -c \"print(1<<2)\" <<< input"
        );
        assert_eq!(
            command_preview(
                "Bash",
                "git commit -m \"$(cat <<'EOF'\nfix: the build\nEOF\n)\"\ngit log"
            ),
            "git commit -m \"$(cat <<'EOF' … )\"; git log"
        );
        assert_eq!(
            command_preview("Bash", "cat > a.sh <<'EOF'\necho a \\\nEOF\nls"),
            "cat > a.sh <<'EOF' …; ls"
        );
        assert_eq!(
            command_preview("Bash", "paste /dev/fd/3 <<A 3<<'B'\na\nA\nb\nB\nls"),
            "paste /dev/fd/3 <<A 3<<'B' …; ls"
        );
        assert_eq!(
            command_preview("Bash", "cat <<END-OF-FILE > notes.md\n# Notes\nEND-OF-FILE"),
            "cat <<END-OF-FILE > notes.md …"
        );
        assert_eq!(
            command_preview("Bash", "cat <<\\EOF\n$HOME\nEOF"),
            "cat <<\\EOF …"
        );
        assert_eq!(
            command_preview("Bash", "cat <<'---'\nbody\n---\nls"),
            "cat <<'---' …; ls"
        );
        assert_eq!(
            command_preview("Bash", "cat <<EOF\n  EOF\nEOF\nls"),
            "cat <<EOF …; ls"
        );
        assert_eq!(
            command_preview("Bash", "cat <<EOF \"first\nsecond\"\nbody\nEOF\nls"),
            "cat <<EOF \"first second\" …; ls"
        );
        assert_eq!(command_preview("Bash", "ec\\\nho hi"), "echo hi");
        assert_eq!(command_preview("", "dir C:\\"), "dir C:\\");
    }

    #[test]
    fn a_double_less_than_that_opens_no_body_reads_as_a_command() {
        assert_eq!(
            command_preview("Bash", "grep -n \"<<EOF\" notes.md\nls"),
            "grep -n \"<<EOF\" notes.md; ls"
        );
        assert_eq!(
            command_preview("Bash", "echo $((1<<2))\nawk 'BEGIN { print 1<<2 }'\nls"),
            "echo $((1<<2)); awk 'BEGIN { print 1<<2 }'; ls"
        );
        assert_eq!(
            command_preview("Bash", "cat <<EOF\necho hi"),
            "cat <<EOF; echo hi"
        );
    }

    #[test]
    fn a_continuation_joins_lines_only_in_its_own_shell() {
        assert_eq!(
            command_preview("PowerShell", "dotnet build `\n  --no-restore\nls"),
            "dotnet build --no-restore; ls"
        );
        assert_eq!(command_preview("Bash", "echo 'a\\\nb'"), "echo 'a\\ b'");
        let long = format!("echo {}", "word ".repeat(200));
        let preview = command_preview("Bash", &long);
        assert_eq!(preview.chars().count(), 301);
        assert!(preview.ends_with('…'));
        assert_eq!(
            command_syntax("Bash", "cat <<EOF\necho hi"),
            [(0..2, "sh".to_owned())]
        );
    }

    #[test]
    fn a_heredoc_body_takes_the_language_of_its_file_or_program() {
        let parts = |command: &str| command_syntax("Bash", command);
        assert_eq!(
            parts("cat >> crates/shop/tests.rs <<'EOF'\nfn a() {}\nEOF\ncargo test"),
            [(0..4, "sh".to_owned()), (1..2, "rs".to_owned())]
        );
        assert_eq!(
            parts("cat <<EOF > config.json\n{}\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, "json".to_owned())]
        );
        assert_eq!(
            parts("cd /home/dev/project && python3 - <<'EOF'\nprint(1)\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, "py".to_owned())]
        );
        assert_eq!(
            parts("git commit -m \"$(cat <<'EOF'\nfix: the build\nEOF\n)\""),
            [(0..4, "sh".to_owned()), (1..2, String::new())]
        );
        assert_eq!(parts("ls -la"), [(0..1, "sh".to_owned())]);
        assert_eq!(
            parts("python3 - <<'EOF' > report.md\nprint(1)\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, "py".to_owned())]
        );
        assert_eq!(
            parts("cat <<'EOF' || echo failed > error.json\nfn a() {}\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, String::new())]
        );
        assert_eq!(
            parts("python3 \\\n  - <<EOF\nprint(1)\nEOF"),
            [(0..4, "sh".to_owned()), (2..3, "py".to_owned())]
        );
        assert_eq!(
            parts("python3.12 - <<EOF\nprint(1)\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, "py".to_owned())]
        );
        assert_eq!(
            parts("cat <<'EOF' >notes.md;\n# Notes\nEOF"),
            [(0..3, "sh".to_owned()), (1..2, "md".to_owned())]
        );
        assert_eq!(
            parts("cat > a.json <<A && cat > b.toml <<B\n{}\nA\nx = 1\nB"),
            [
                (0..5, "sh".to_owned()),
                (1..2, "json".to_owned()),
                (3..4, "toml".to_owned())
            ]
        );
    }

    #[test]
    fn powershell_reads_whole_as_powershell() {
        let language = |name: &str, command: &str| {
            let parts = command_syntax(name, command);
            assert_eq!(parts.len(), 1, "{parts:?}");
            parts[0].1.clone()
        };
        assert_eq!(language("PowerShell", "ls"), "ps1");
        assert_eq!(language("Bash", "Get-ChildItem -Recurse"), "ps1");
        assert_eq!(language("Bash", "$text = 'hi'\nWrite-Output $text"), "ps1");
        assert_eq!(language("Bash", "$env:PATH"), "ps1");
        assert_eq!(
            command_syntax("Bash", "$text = @'\nline\n'@ | Set-Content a.txt"),
            [(0..3, "ps1".to_owned())]
        );
        assert_eq!(language("Bash", "echo $HOME"), "sh");
        assert_eq!(language("Bash", "git log --format=%H -n 1"), "sh");
        assert_eq!(language("Bash", "Sign-In now"), "sh");
        assert_eq!(language("Bash", "echo log @'\nmore\n'@"), "ps1");
        assert_eq!(language("Bash", "echo log @'\nmore\n  '@"), "sh");
    }

    #[test]
    fn what_a_body_or_a_quote_holds_does_not_make_a_command_powershell() {
        let languages = |command: &str| {
            command_syntax("Bash", command)
                .into_iter()
                .map(|(_, language)| language)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            languages("cat > run.sh <<'EOF'\n#!/bin/sh\nexec tool \"$@\"\nEOF\nchmod +x run.sh"),
            ["sh", "sh"]
        );
        assert_eq!(
            command_preview(
                "Bash",
                "cat > run.sh <<'EOF'\nexec tool \"$@\"\nEOF\nchmod +x run.sh"
            ),
            "cat > run.sh <<'EOF' …; chmod +x run.sh"
        );
        assert_eq!(languages("echo \"user@'\"\nls"), ["sh"]);
        assert_eq!(languages("printf \"log @'\npayload\n'@\""), ["sh"]);
        assert_eq!(
            command_preview("Bash", "printf \"log @'\npayload\n'@\""),
            "printf \"log @' payload '@\""
        );
        assert_eq!(
            languages("cat > a.php <<'EOF'\n<?php $name = 'x';\nEOF"),
            ["sh", "php"]
        );
        assert_eq!(
            languages("git commit -F - <<'EOF'\nfix: login\n\nSign-In now works\nEOF"),
            ["sh", ""]
        );
        assert_eq!(
            languages("git commit -m \"fix: login\n\nRemove-Item no longer runs\""),
            ["sh"]
        );
    }

    #[test]
    fn a_task_reads_as_its_description_else_as_its_command() {
        let described =
            r#"{"command":"cat > a.txt <<'EOF'\nhi\nEOF","description":"Write\n a.txt"}"#;
        assert_eq!(
            task_title("Bash", described, None),
            ("Write a.txt".into(), false)
        );
        let bare = r#"{"command":"cat > a.txt <<'EOF'\nhi\nEOF"}"#;
        assert_eq!(
            task_title("Bash", bare, None),
            ("cat > a.txt <<'EOF' …".into(), true)
        );
        let blank = r#"{"command":"ls","description":"  "}"#;
        assert_eq!(task_title("Bash", blank, None), ("ls".into(), true));
        assert_eq!(
            task_title("Agent", r#"{"prompt":"Look around"}"#, None),
            ("Agent".into(), false)
        );
    }

    #[test]
    fn hoshi_tools_read_as_what_they_did() {
        assert_eq!(
            hoshi_label("mcp__hoshi__html_preview", false).as_deref(),
            Some("Previewed an HTML page")
        );
        assert_eq!(
            hoshi_label("mcp__hoshi__preview_open", true).as_deref(),
            Some("Opening a page in the preview browser")
        );
        let delete = "mcp__hoshi__jira_delete_issue";
        let label = |is_error, interrupted| {
            hoshi_label(named_by_outcome(delete, is_error, interrupted), false).unwrap()
        };
        assert_eq!(label(false, false), "Deleted an issue");
        assert_eq!(label(true, false), "Tried to delete an issue");
        assert_eq!(label(false, true), "Tried to delete an issue");
        assert_eq!(
            summary_text(&summarize([(named_by_outcome(delete, true, false), "{}")])),
            "Tried to delete 1 issue"
        );
        assert_eq!(
            summary_text(&summarize([(
                named_in_summary(delete, false, false, false),
                "{}"
            )])),
            "Asked to delete 1 issue"
        );
        assert_eq!(named_in_summary(delete, true, false, false), delete);
        assert_eq!(hoshi_label("mcp__hoshi__unknown", false), None);
        assert_eq!(hoshi_label("mcp__other__html_preview", false), None);
        assert_eq!(
            tool_action("mcp__hoshi__preview_snapshot"),
            ToolAction::Hoshi(HoshiTool::Browser)
        );
    }

    #[test]
    fn a_run_names_hoshi_tools_before_the_rest() {
        let calls = [
            (
                "ToolSearch",
                r#"{"query":"select:mcp__hoshi__html_preview"}"#,
            ),
            ("Write", r#"{"file_path":"/tmp/page.html"}"#),
            ("mcp__hoshi__html_preview", r#"{"path":"/tmp/page.html"}"#),
        ];
        assert_eq!(
            summary_text(&summarize(calls)),
            "Changed 1 file, previewed 1 HTML page, and performed 1 other action"
        );
        assert_eq!(tool_target("ToolSearch", calls[0].1, None), "");
    }

    #[test]
    fn an_opened_call_lists_its_arguments() {
        assert_eq!(
            input_lines(r#"{"query":"select:a,b","max_results":2}"#),
            "query        select:a,b\nmax_results  2"
        );
        assert_eq!(input_lines("not json"), "not json");
    }

    #[test]
    fn names_a_call_by_its_verb_and_target() {
        let cwd = Some("C:\\work\\hoshi");
        let read = r#"{"file_path":"C:\\work\\hoshi\\src\\foo.ts"}"#;
        assert_eq!(tool_target("Read", read, cwd), "src/foo.ts");
        assert_eq!(verb(ToolAction::Read, false).as_deref(), Some("Read"));
        let bash = r#"{"command":"cargo test","description":"Run the tests"}"#;
        assert_eq!(tool_target("Bash", bash, cwd), "cargo test");
        assert_eq!(verb(ToolAction::Command, false).as_deref(), Some("Ran"));
        assert_eq!(verb(ToolAction::Command, true).as_deref(), Some("Running"));
        assert_eq!(
            tool_target("Grep", r#"{"pattern":"fn main"}"#, cwd),
            "fn main"
        );
        assert_eq!(verb(ToolAction::Other, false), None);
    }

    #[test]
    fn a_tool_without_a_known_argument_has_no_target() {
        assert_eq!(tool_target("mcp__x__y", r#"{"limit":3}"#, None), "");
        assert_eq!(
            tool_target("Read", r#"{"limit":3}"#, None),
            r#"{"limit":3}"#
        );
        assert_eq!(tool_target("Bash", "not json", None), "not json");
        assert_eq!(tool_target("Read", "{}", None), "");
        assert_eq!(tool_target("Read", "{ }", None), "");
        assert_eq!(tool_target("mcp__x__y", "null", None), "");
    }

    #[test]
    fn input_without_fields_is_empty() {
        assert!(is_empty_input(""));
        assert!(is_empty_input("{}"));
        assert!(is_empty_input(" { \n } "));
        assert!(is_empty_input("null"));
        assert!(!is_empty_input(r#"{"limit":3}"#));
        assert!(!is_empty_input("not json"));
    }

    #[test]
    fn keeps_paths_outside_the_working_directory_whole() {
        assert_eq!(
            relative_path("/etc/hosts", Some("/home/me/repo")),
            "/etc/hosts"
        );
        assert_eq!(relative_path("/home/me/repo/", Some("/home/me/repo")), ".");
        assert_eq!(relative_path("C:/Work/a.rs", Some("c:\\work")), "a.rs");
        assert_eq!(relative_path("/Home/a.rs", Some("/home")), "/Home/a.rs");
    }

    #[test]
    fn names_an_mcp_tool_and_its_server() {
        assert_eq!(
            tool_name("mcp__claude_ai_Gmail__send_email"),
            ToolName {
                label: "send email".into(),
                source: Some("Gmail".into()),
            }
        );
        assert_eq!(tool_name("Bash").source, None);
    }

    #[test]
    fn tells_the_status_of_a_call() {
        assert_eq!(call_status(false, false, false), CallStatus::Running);
        assert_eq!(call_status(true, true, false), CallStatus::Failed);
        assert_eq!(call_status(false, false, true), CallStatus::Stopped);
        assert_eq!(call_status(true, false, false), CallStatus::Done);
    }

    #[test]
    fn sums_up_a_run_of_calls() {
        let calls = [
            ("Grep", r#"{"pattern":"a"}"#),
            ("Read", r#"{"file_path":"a"}"#),
            ("Grep", r#"{"pattern":"b"}"#),
            ("Read", r#"{"file_path":"b"}"#),
            ("Read", r#"{"file_path":"c"}"#),
        ];
        let parts = summarize(calls);
        assert_eq!(
            summary_text(&parts),
            "Searched code 2 times and read 3 files"
        );
    }

    #[test]
    fn names_the_two_most_telling_actions_and_counts_the_rest() {
        let calls = [
            ("Read", "{}"),
            ("Edit", r#"{"file_path":"a.rs"}"#),
            ("Edit", r#"{"file_path":"a.rs"}"#),
            ("WebFetch", "{}"),
            ("Bash", r#"{"command":"ls"}"#),
        ];
        let parts = summarize(calls);
        assert_eq!(
            parts,
            [
                SummaryPart {
                    action: Some(ToolAction::Edit),
                    count: 1,
                },
                SummaryPart {
                    action: Some(ToolAction::Command),
                    count: 1,
                },
                SummaryPart {
                    action: None,
                    count: 2,
                },
            ]
        );
        assert_eq!(
            summary_text(&parts),
            "Changed 1 file, ran 1 command, and performed 2 other actions"
        );
    }

    #[test]
    fn previews_reasoning_without_markdown() {
        let text = "**Planning**\n\nI'll read `main.rs` first.\n";
        assert_eq!(reasoning_preview(text, false), "Planning");
        assert_eq!(reasoning_preview(text, true), "I'll read main.rs first.");
        assert_eq!(
            reasoning_preview("Calling html_preview on file_name.rs", false),
            "Calling html_preview on file_name.rs"
        );
    }

    #[test]
    fn a_thought_shows_its_heading_or_first_sentence() {
        assert_eq!(
            thought_line("**Checking html_preview**\n\nMore here."),
            "Checking html_preview"
        );
        assert_eq!(
            thought_line("I'll call `html_render` now. Then *check* it."),
            "I'll call html_render now."
        );
        assert_eq!(thought_line("No end yet"), "No end yet");
    }
}
