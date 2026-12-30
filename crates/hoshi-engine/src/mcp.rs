//! The MCP server hoshi gives its agents, so they can hand work to child threads. JSON-RPC
//! over HTTP on localhost; each thread's agent has a token of its own, which says who calls.

use crate::html_pages;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use tiny_http::{Header, Method, Request, Response, Server};

/// The name agents know the server by; its tools are `mcp__hoshi__<tool>`.
pub(crate) const SERVER_NAME: &str = "hoshi";
const PROTOCOL_VERSION: &str = "2025-06-18";

/// Answers a tool call made by the agent of a thread: its result, or why it failed.
pub(crate) type ToolHandler = dyn Fn(&str, &str, &Value) -> Result<Value, String> + Send + Sync;
/// Whether the agent of a thread is offered a tool, by its name. Only
/// [`conditional`] tools are asked about.
pub(crate) type ToolFilter = dyn Fn(&str, &str) -> bool + Send + Sync;

/// Tools only some threads' agents see: the pull request ones, the move to a worktree, which
/// a chat can't make, and the browser's, which the user can turn off.
fn conditional(tool: &str) -> bool {
    matches!(
        tool,
        "create_pull_request"
            | "link_pull_request"
            | "unlink_pull_request"
            | "adopt_task_branch"
            | "watch_pull_request"
            | "unwatch_pull_request"
            | crate::worktree_handoff::TOOL
    ) || tool.starts_with("preview_")
        || crate::bitbucket_tools::is_tool(tool)
        || crate::jira_tools::is_tool(tool)
}

pub(crate) struct McpServer {
    pub url: String,
    /// The thread each token speaks for.
    tokens: Arc<Mutex<HashMap<String, String>>>,
}

impl McpServer {
    pub fn start(handler: Arc<ToolHandler>, offered: Arc<ToolFilter>) -> std::io::Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|address| address.port())
            .ok_or_else(|| std::io::Error::other("the MCP server has no port"))?;
        let tokens = Arc::<Mutex<HashMap<String, String>>>::default();
        let known = tokens.clone();
        thread::spawn(move || {
            for request in server.incoming_requests() {
                let (handler, offered, known) = (handler.clone(), offered.clone(), known.clone());
                thread::spawn(move || answer(request, &known, handler.as_ref(), offered.as_ref()));
            }
        });
        Ok(Self {
            url: format!("http://127.0.0.1:{port}/mcp"),
            tokens,
        })
    }

    fn tokens(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The token the thread's agent calls with, the one it had if it had one.
    pub fn token_for(&self, thread_id: &str) -> Option<String> {
        let mut tokens = self.tokens();
        if let Some((token, _)) = tokens.iter().find(|(_, owner)| *owner == thread_id) {
            return Some(token.clone());
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).ok()?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        tokens.insert(token.clone(), thread_id.to_owned());
        Some(token)
    }

    /// A deleted thread's agent can no longer call.
    pub fn forget(&self, thread_id: &str) {
        self.tokens().retain(|_, owner| owner != thread_id);
    }
}

fn answer(
    mut request: Request,
    tokens: &Mutex<HashMap<String, String>>,
    handler: &ToolHandler,
    offered: &ToolFilter,
) {
    if *request.method() != Method::Post {
        let _ = request.respond(Response::empty(405));
        return;
    }
    let caller = request
        .headers()
        .iter()
        .find(|header| header.field.equiv("Authorization"))
        .and_then(|header| header.value.as_str().strip_prefix("Bearer "))
        .and_then(|token| {
            tokens
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(token)
                .cloned()
        });
    let Some(caller) = caller else {
        let _ = request.respond(Response::empty(401));
        return;
    };
    let mut body = String::new();
    if request.as_reader().read_to_string(&mut body).is_err() {
        let _ = request.respond(Response::empty(400));
        return;
    }
    let Ok(message) = serde_json::from_str::<Value>(&body) else {
        let _ = request.respond(json_response(&rpc_error(
            &Value::Null,
            -32700,
            "parse error",
        )));
        return;
    };
    match reply(&caller, &message, handler, offered) {
        Some(reply) => {
            let _ = request.respond(json_response(&reply));
        }
        // A notification gets no answer.
        None => {
            let _ = request.respond(Response::empty(202));
        }
    }
}

fn json_response(body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json").expect("a valid header");
    Response::from_string(body.to_string()).with_header(header)
}

/// The answer to one JSON-RPC message; `None` for a notification.
pub(crate) fn reply(
    caller: &str,
    message: &Value,
    handler: &ToolHandler,
    offered: &ToolFilter,
) -> Option<Value> {
    let id = message.get("id")?.clone();
    let result = match message["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        }),
        Some("ping") => json!({}),
        Some("tools/list") => json!({ "tools": tools_for(caller, offered) }),
        Some("tools/call") => {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            let arguments = &message["params"]["arguments"];
            match handler(caller, name, arguments) {
                Ok(mut value) => {
                    let image = value
                        .as_object_mut()
                        .and_then(|fields| fields.remove("image"))
                        .and_then(|image| image.as_str().map(str::to_owned));
                    // Read as it is: quoted in JSON it would cost agents much more.
                    let outline = value
                        .as_object_mut()
                        .and_then(|fields| fields.remove("snapshot"))
                        .and_then(|outline| outline.as_str().map(str::to_owned));
                    let mut text = value.to_string();
                    if let Some(outline) = outline {
                        text = format!("{text}\n{outline}");
                    }
                    let mut content = vec![json!({ "type": "text", "text": text })];
                    if let Some(data) = image {
                        content.push(
                            json!({ "type": "image", "data": data, "mimeType": "image/png" }),
                        );
                    }
                    json!({ "content": content })
                }
                Err(error) => json!({
                    "content": [{ "type": "text", "text": error }],
                    "isError": true,
                }),
            }
        }
        _ => return Some(rpc_error(&id, -32601, "method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tools_for(caller: &str, offered: &ToolFilter) -> Vec<Value> {
    tools()
        .into_iter()
        .filter(|tool| {
            let name = tool["name"].as_str().unwrap_or_default();
            !conditional(name) || offered(caller, name)
        })
        .collect()
}

fn tools() -> Vec<Value> {
    let page_path = json!({ "type": "string", "description": "An absolute path to an .html file; threads with full access only." });
    let page_html = json!({ "type": "string", "description": format!("The page's HTML, up to {} bytes.", html_pages::MAX_HTML_BYTES) });
    let task_id = json!({
        "type": "object",
        "properties": { "taskId": { "type": "string", "description": "The taskId delegate_task returned." } },
        "required": ["taskId"],
    });
    let launch_threads = json!({
        "type": "object",
        "properties": {
            "threads": {
                "type": "array",
                "minItems": 1,
                "maxItems": crate::thread_launch::MAX_THREADS,
                "items": {
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "Its first message: everything its agent needs, as it doesn't see this conversation." },
                        "title": { "type": "string" },
                        "provider": { "type": "string", "enum": ["claudeCode", "codex", "copilot", "antigravity"], "description": "This thread's when omitted." },
                        "model": { "type": "string", "description": "By slug or name; this thread's when omitted." },
                        "effort": { "type": "string", "enum": ["low", "medium", "high", "xhigh", "max"] },
                        "plan": { "type": "boolean", "description": "Start in plan mode." },
                        "worktree": { "type": "boolean", "description": "Its own worktree on a new branch instead of the project root." },
                        "base": { "type": "string", "description": "With worktree, the branch it starts from, such as origin/main; the root's current branch by default." },
                    },
                    "required": ["prompt"],
                },
            },
        },
        "required": ["threads"],
    });
    let common = json!([
        {
            "name": "delegate_task",
            "description": "Start a child agent in a thread of its own, for background work; it sees only `task`. isolation \"worktree\" gives it its own checkout and branch. For help within this turn, use your Agent tool.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Everything the child needs to do the work: it sees nothing else." },
                    "title": { "type": "string", "description": "A short name for the child thread." },
                    "isolation": {
                        "type": "string",
                        "enum": ["shared", "worktree"],
                        "description": "shared (default) works in this thread's checkout; worktree in a new one from it.",
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["claudeCode", "codex", "copilot", "antigravity"],
                        "description": "The child's provider; this thread's when omitted. Set only when the user asks for one.",
                    },
                    "model": { "type": "string", "description": "The child's model among its provider's, by slug or name; this thread's when omitted, or that provider's default. Set only when the user or your instructions ask for one." },
                    "effort": {
                        "type": "string",
                        "enum": ["low", "medium", "high", "xhigh", "max"],
                        "description": "The child's reasoning effort; this thread's when omitted. Set only when the user or your instructions ask for one.",
                    },
                    "plan": { "type": "boolean", "description": "Start the child in plan mode: it proposes a plan for the user to approve before changing anything." },
                },
                "required": ["task"],
            },
        },
        {
            "name": "task_status",
            "description": "Read a delegated task you started. Don't call it while it runs: its answer arrives as a message. A finished answer read here won't arrive again.",
            "inputSchema": task_id,
        },
        {
            "name": "task_cancel",
            "description": "Stop a delegated task. Its answer won't arrive.",
            "inputSchema": task_id,
        },
        {
            "name": "request_secret",
            "description": "Ask the user for one secret (token, password, PIN, pairing code) in a card; one per call. Use it instead of a chat ask or searching files and env; not for access you have. Waits, then returns a file: read it only inside the command, e.g. `$(cat <file>)`; never print it. Already pasted here: pass `value`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string", "description": "Card title." },
                    "reason": { "type": "string", "description": "What for, where to get it." },
                    "placeholder": { "type": "string", "description": "Empty-field hint." },
                    "value": { "type": "string", "description": "A secret pasted here." },
                    "timeoutMs": { "type": "integer", "description": "Default 10 min, max 1 h." },
                },
                "required": ["label", "reason"],
            },
            "_meta": { "anthropic/alwaysLoad": true },
        },
        {
            "name": crate::send_to_user::TOOL,
            "description": "Show the user a Markdown message in this thread, exactly as written, before your turn ends: what they must read in full mid-turn, such as a draft, a code block, or what a question you are about to ask refers to. Don't repeat it in your reply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": format!("Markdown, shown verbatim; up to {} characters.", crate::send_to_user::MAX_CHARS) },
                },
                "required": ["message"],
            },
            "_meta": { "anthropic/alwaysLoad": true },
        },
        {
            "name": "thread_list",
            "description": "List the user's hoshi threads, newest first, as when the user mentions another thread: in this thread's project, or every project with allProjects. Each has its threadId, title, status, project and branch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search active threads, tasks aside: by title, branch, pull request or project, then message text, with a snippet." },
                    "allProjects": { "type": "boolean", "description": "Every project, not only this thread's." },
                    "limit": { "type": "integer", "description": "At most this many, 1 to 100; 20 by default." },
                },
            },
        },
        {
            "name": "thread_read",
            "description": "Read another hoshi thread: its status and latest messages from the user and its agent, oldest first. Read a thread before you answer about it. One item, as a cut message: itemId, then textOffset=nextTextOffset until null.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "limit": { "type": "integer", "description": "The latest messages to read, 1 to 100; 10 by default." },
                    "maxCharsPerItem": { "type": "integer", "description": "Longer messages are cut, 1 to 50000; 1500 by default." },
                    "itemId": { "type": "string", "description": "Read only this item." },
                    "textOffset": { "type": "integer" },
                },
                "required": ["threadId"],
            },
        },
        {
            "name": "thread_send",
            "description": "Send a message to another hoshi thread, as if the user wrote it there. Not to a thread with broader access than yours, or out of plan mode while you plan. Its answer stays in that thread; read it with thread_read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "message": { "type": "string", "description": "Everything that thread's agent needs: it doesn't see this conversation." },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "queue", "steer", "restart"],
                        "description": "auto (default): start an idle thread or join its running turn; queue: a turn of its own after it; steer: only join; restart: stop the running turn, start with this.",
                    },
                },
                "required": ["threadId", "message"],
            },
        },
        {
            "name": "thread_wait",
            "description": "Wait until another hoshi thread's turn ends, then get its status and latest answer. Only when you need its answer this turn. Returns at once when it is idle; on timedOut it still runs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "timeoutMs": { "type": "integer", "description": "How long to wait; 5 minutes by default, at most an hour." },
                },
                "required": ["threadId"],
            },
        },
        {
            "name": "thread_snooze",
            "description": "Snooze a hoshi thread until `until`, or wake it with `wake`. Omit `threadId` for this thread. It leaves its section until then, or until it needs the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "until": { "type": "string", "description": "RFC 3339, with its offset." },
                    "wake": { "type": "boolean", "description": "End its snooze now." },
                },
            },
        },
        {
            "name": "thread_queue",
            "description": "A hoshi thread's queued messages, waiting for its running turn to end. Omit threadId for this thread. list: in send order; read: one, textOffset=nextTextOffset until null; edit: its text; cancel; move: before beforeMessageId, or last; steer: into the running turn now.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "read", "edit", "cancel", "move", "steer"] },
                    "messageId": { "type": "string" },
                    "textOffset": { "type": "integer" },
                    "text": { "type": "string" },
                    "beforeMessageId": { "type": "string" },
                },
                "required": ["action"],
            },
        },
        {
            "name": "thread_questions",
            "description": "Questions a hoshi thread's agent waits on the user for, never approvals. Omit threadId for this thread. list; read: one with its options; answer: one string per question in order: an option's label, labels joined by \", \", or your own text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "action": { "type": "string", "enum": ["list", "read", "answer"] },
                    "requestId": { "type": "string" },
                    "answers": { "type": "array", "items": { "type": "string" } },
                },
                "required": ["action"],
            },
        },
        {
            "name": "thread_configure",
            "description": "Read what a hoshi thread runs on, or set its provider, model or effort from its next turn. Omit threadId for this thread. Its permissions never change.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "provider": { "type": "string", "enum": ["claudeCode", "codex", "copilot", "antigravity"] },
                    "model": { "type": "string", "description": "By slug or name." },
                    "effort": { "type": "string", "enum": ["low", "medium", "high", "xhigh", "max"] },
                },
            },
        },
        {
            "name": "thread_update",
            "description": "Rename (title), regenerate_title, pin, unpin, archive, unarchive or mark_unread a hoshi thread, or interrupt its running turn (a delegated task: task_cancel). Omit threadId for this thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "threadId": { "type": "string" },
                    "action": { "type": "string", "enum": ["rename", "regenerate_title", "pin", "unpin", "archive", "unarchive", "mark_unread", "interrupt"] },
                    "title": { "type": "string" },
                },
                "required": ["action"],
            },
        },
        {
            "name": crate::thread_launch::TOOL,
            "description": "Start new threads of the user's own in this project, as the user would: each shows in their sidebar and runs on its own, and nothing comes back here. For work whose answer you need, use delegate_task. Returns each threadId, for thread_read or thread_wait.",
            "inputSchema": launch_threads,
        },
        {
            "name": "create_pull_request",
            "description": "Open the pull request of this thread's branch on Bitbucket, signed in as the user through hoshi: never look for, ask for or use a Bitbucket token, nor call Bitbucket's API yourself. Commit first; it pushes the branch when origin lacks its commits, and the pull request then shows in the thread. Returns its number, url and state. If one is already open from the branch, the error gives its URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "description": { "type": "string", "description": "Markdown." },
                    "base": { "type": "string", "description": "The branch to merge into; by default the one this branch started from, else the repository's default branch." },
                    "draft": { "type": "boolean" },
                },
                "required": ["title"],
            },
        },
        {
            "name": "link_pull_request",
            "description": "Show this project's PR in this thread by URL, replacing its displayed PR until unlinked. Leaves the checkout and alerts alone.",
            "inputSchema": {"type":"object","properties":{"url":{"type":"string"}},"required":["url"]},
        },
        {
            "name": "unlink_pull_request",
            "description": "Remove the explicit PR link and resume showing the checked out branch's PR.",
            "inputSchema": {"type":"object","properties":{}},
        },
        {
            "name": "adopt_task_branch",
            "description": "When asked to work here on a finished delegated task's branch, switch this worktree to it and leave the task on a new branch at the same commit. Both worktrees must be clean. Pass the task's current branch.",
            "inputSchema": {"type":"object","properties":{"taskId":{"type":"string"},"branch":{"type":"string"}},"required":["taskId","branch"]},
        },
        {
            "name": "watch_pull_request",
            "description": "Watch this thread's open pull request, when asked to monitor or babysit it or when your work waits on its checks or reviews: hoshi wakes you with a message when checks fail, all checks pass, someone comments or reviews, or the branch conflicts. Handle what is already there first; only later news wakes you. After this call, end your turn. The watch stays on after each wake, so don't call this again on a wake. A wake is not a merge decision: check readiness yourself.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "unwatch_pull_request",
            "description": "Stop watching this thread's pull request. Call it before you hand the work back to the user.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": crate::worktree_handoff::TOOL,
            "description": "Move this thread from the project root to a new worktree on a new branch, and run the project's worktree setup there. Call it last in your turn: the next turn runs in the worktree, starting with `prompt` when given; otherwise the thread waits for the user. Uncommitted changes stay in the root. Fails if this thread already has a worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch": { "type": "string", "description": "The new branch's name; hoshi/<id> by default." },
                    "base": { "type": "string", "description": "What it starts from, such as origin/main; the root's current branch by default." },
                    "setup": { "type": "boolean", "description": "false skips the worktree setup." },
                    "prompt": { "type": "string", "description": "What to go on with there, next turn." },
                },
            },
        },
        {
            "name": "await_background_tasks",
            "description": "Keep this turn going until background Bash or Monitor commands you started finish, such as tests or a build: pass their ids right after starting them, then end your turn. Not a delegate_task taskId. Never for work left running, such as a dev server or a watcher. waiting false stops waiting; it doesn't stop a command.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "backgroundTaskIds": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "The ids the background Bash or Monitor commands reported.",
                    },
                    "waiting": { "type": "boolean", "description": "true (default) waits for them; false stops waiting." },
                },
                "required": ["backgroundTaskIds"],
            },
        },
        {
            "name": "preview_open",
            "description": "Open a page in this thread's own headless browser, which the user sees in hoshi, such as a dev server (`localhost:5173`) or a file by its absolute path. When the user asks for browser work, or to see, reproduce or check something on a page of a running app, and instead of a browser, Playwright or screenshot tool of your own; sign-ins stay between pages; then preview_snapshot reads the page and preview_act uses it. To show the user a page or chart you made, html_render it instead; never start a server for it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "width": { "type": "integer", "description": "Viewport width in CSS pixels; 1280 by default." },
                    "height": { "type": "integer", "description": "Viewport height in CSS pixels; 800 by default." },
                },
                "required": ["url"],
            },
        },
        {
            "name": "preview_navigate",
            "description": "Go to another address in this thread's page.",
            "inputSchema": {
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
            },
        },
        {
            "name": "preview_snapshot",
            "description": "Read the page as an outline: its elements, with refs for preview_act, as `button \"Save\" [e3]`, and its text after `-`. A ref stays with its element until the page goes elsewhere. includeImage adds a screenshot, to check how it looks; divide its x and y by imageScale when given.",
            "inputSchema": {
                "type": "object",
                "properties": { "includeImage": { "type": "boolean" } },
            },
        },
        {
            "name": "preview_act",
            "description": "Use the page as a person would, with real input: click, doubleClick, rightClick, hover, mouseDown, mouseMove or mouseUp (a ref or x and y, even on plain rows). To drag or select text, mouseDown at the start, mouseMove to the end and mouseUp (defaults to the last point). You can also type (text into a ref; clear empties it first), press (a key such as Tab to move focus, Enter, ArrowDown or Control+a; Enter or Escape answers a dialog), select (values of a <select> ref) or scroll (deltaX, deltaY, at a ref or the page). Snapshot again to see the result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["click", "doubleClick", "rightClick", "hover", "mouseDown", "mouseMove", "mouseUp", "type", "press", "select", "scroll"] },
                    "ref": { "type": "string" },
                    "text": { "type": "string" },
                    "clear": { "type": "boolean" },
                    "key": { "type": "string" },
                    "values": { "type": "array", "items": { "type": "string" } },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "deltaX": { "type": "number" },
                    "deltaY": { "type": "number" },
                },
                "required": ["action"],
            },
        },
        {
            "name": "preview_evaluate",
            "description": "Run JavaScript in the page and get its value, awaiting a promise.",
            "inputSchema": {
                "type": "object",
                "properties": { "expression": { "type": "string" } },
                "required": ["expression"],
            },
        },
        {
            "name": "preview_wait_for",
            "description": "Wait until the page shows `text`, has an element matching `selector`, or both.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "selector": { "type": "string" },
                    "timeoutMs": { "type": "integer", "description": "10 seconds by default, at most a minute." },
                },
            },
        },
        {
            "name": "preview_resize",
            "description": "Change the page's viewport, as for a phone (390x844) or a wide screen.",
            "inputSchema": {
                "type": "object",
                "properties": { "width": { "type": "integer" }, "height": { "type": "integer" } },
            },
        },
        {
            "name": "preview_set_appearance",
            "description": "Show the page in dark or light mode, through prefers-color-scheme; system follows the browser's own.",
            "inputSchema": {
                "type": "object",
                "properties": { "colorScheme": { "type": "string", "enum": ["dark", "light", "system"] } },
                "required": ["colorScheme"],
            },
        },
        {
            "name": "preview_status",
            "description": "Whether this thread has a page open, its address, title and size, and its latest console messages and errors.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "preview_close",
            "description": "Close this thread's page.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": html_pages::PREVIEW_TOOL,
            "description": format!("Check an HTML page before html_render: returns a PNG of it, its contentHeight and console output. It only checks the page: html_render then shows it to the user. {} Theme and layout rules are in html_render.", html_pages::PAGE_RULES),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": page_path,
                    "html": page_html,
                    "width": { "type": "integer", "description": format!("CSS pixels, {} to {}; {} by default. About 390 for phones.", html_pages::MIN_WIDTH, html_pages::MAX_WIDTH, html_pages::COLUMN_WIDTH) },
                    "appearance": { "type": "string", "enum": ["dark", "light"], "description": "Dark by default." },
                },
            },
        },
        {
            "name": html_pages::RENDER_TOOL,
            "description": format!("Show a finished HTML page (chart, diagram, mockup) in this thread, above your final reply, once html_preview checked it. Don't announce or restate it. {} {} {}", html_pages::PAGE_RULES, html_pages::LAYOUT_GUIDE, html_pages::THEME_GUIDE),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": page_path,
                    "html": page_html,
                    "title": { "type": "string" },
                    "height": { "type": "integer", "description": format!("Frame height in CSS pixels, {} to {}: the contentHeight html_preview gave.", html_pages::MIN_HEIGHT, html_pages::MAX_HEIGHT) },
                },
                "required": ["title", "height"],
            },
        },
    ]);
    let Value::Array(mut tools) = common else {
        return Vec::new();
    };
    tools.extend(crate::bitbucket_tools::definitions());
    tools.extend(crate::jira_tools::definitions());
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn echo(caller: &str, tool: &str, arguments: &Value) -> Result<Value, String> {
        if tool == "fail" {
            return Err("it failed".into());
        }
        Ok(json!({ "caller": caller, "tool": tool, "arguments": arguments }))
    }

    fn everything(_: &str, _: &str) -> bool {
        true
    }

    #[test]
    fn a_tool_call_reaches_the_handler_as_its_caller() {
        let call = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": "task_status", "arguments": { "taskId": "c1" } } });

        let reply = reply("t1", &call, &echo, &everything).unwrap();

        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"].get("structuredContent"), None);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["caller"], "t1");
        assert_eq!(result["arguments"]["taskId"], "c1");
        assert!(!text.contains(' '), "{text}");
    }

    /// What every agent reads, measured against `agent-context-budget.json` at the repo's
    /// root, so any change to it, up or down, shows in that file.
    #[test]
    fn the_agent_context_matches_its_budget() {
        let budget: Value =
            serde_json::from_str(include_str!("../../../agent-context-budget.json")).unwrap();
        let tools = tools();
        let always: Vec<&Value> = tools
            .iter()
            .filter(|tool| tool["_meta"]["anthropic/alwaysLoad"] == true)
            .collect();
        let names: Vec<&str> = always
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["request_secret", "send_to_user"]);
        let listed: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool["name"],
                    "description": tool["description"],
                    "inputSchema": tool["inputSchema"],
                })
            })
            .collect();
        let instructions = [true, false]
            .into_iter()
            .flat_map(|in_project| {
                (0..=crate::delegation::MAX_DEPTH).map(move |depth| {
                    crate::delegation::instructions(depth, in_project, true, true, true).len()
                })
            })
            .max()
            .unwrap();
        let measured = json!({
            "instructionsBytes": instructions,
            "subagentInstructionsBytes": budget["subagentInstructionsBytes"],
            "mcpToolListJsonBytes": Value::Array(listed).to_string().len(),
            "alwaysLoadedToolsBytes": Value::Array(always.into_iter().cloned().collect()).to_string().len(),
        });
        assert_eq!(
            measured, budget,
            "set agent-context-budget.json to the measured values"
        );
    }

    #[test]
    fn a_failed_call_is_a_tool_error_and_notifications_get_no_reply() {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "fail", "arguments": {} } });
        assert_eq!(
            reply("t1", &call, &echo, &everything).unwrap()["result"]["isError"],
            true
        );

        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(reply("t1", &note, &echo, &everything), None);
    }

    #[test]
    fn the_server_lists_its_tools_and_turns_away_unknown_tokens() {
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let names = |offered: &ToolFilter| -> Vec<String> {
            reply("t1", &list, &echo, offered).unwrap()["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect()
        };
        let on_github = names(&|_, tool| tool != "create_pull_request");
        assert!(!on_github.iter().any(|name| name == "create_pull_request"));
        assert_eq!(on_github.len() + 1, names(&everything).len());
        let nothing_conditional = names(&|_, _| false);
        assert_eq!(nothing_conditional.len() + 29, names(&everything).len());
        assert!(
            !nothing_conditional
                .iter()
                .any(|name| name.contains("watch") || name.starts_with("preview_"))
        );
        assert!(nothing_conditional.iter().any(|name| name == "html_render"));
        let names = names(&everything);
        assert_eq!(
            names,
            [
                "delegate_task",
                "task_status",
                "task_cancel",
                "request_secret",
                "send_to_user",
                "thread_list",
                "thread_read",
                "thread_send",
                "thread_wait",
                "thread_snooze",
                "thread_queue",
                "thread_questions",
                "thread_configure",
                "thread_update",
                "thread_launch",
                "create_pull_request",
                "link_pull_request",
                "unlink_pull_request",
                "adopt_task_branch",
                "watch_pull_request",
                "unwatch_pull_request",
                "move_to_worktree",
                "await_background_tasks",
                "preview_open",
                "preview_navigate",
                "preview_snapshot",
                "preview_act",
                "preview_evaluate",
                "preview_wait_for",
                "preview_resize",
                "preview_set_appearance",
                "preview_status",
                "preview_close",
                "html_preview",
                "html_render",
                "pull_request_read",
                "pull_request_act",
                "pipeline_logs",
                "pipeline_rerun",
                "pull_request_images",
                "jira_search",
                "jira_read",
                "jira_act",
                "jira_order_subtasks",
                "jira_delete_issue",
                "jira_watch",
                "jira_unwatch"
            ]
        );

        let server = McpServer::start(Arc::new(echo), Arc::new(everything)).unwrap();
        let token = server.token_for("t1").unwrap();
        assert_eq!(server.token_for("t1"), Some(token.clone()));
        let agent = ureq_like_post(&server.url, Some(&token), &list);
        assert!(agent.contains("delegate_task"), "{agent}");
        assert_eq!(ureq_like_post(&server.url, Some("nope"), &list), "401");
    }

    /// A bare HTTP POST, to keep an HTTP client out of the crate's dependencies.
    fn ureq_like_post(url: &str, token: Option<&str>, body: &Value) -> String {
        use std::io::Write;
        let address = url
            .trim_start_matches("http://")
            .trim_end_matches("/mcp")
            .to_owned();
        let mut stream = std::net::TcpStream::connect(&address).unwrap();
        let body = body.to_string();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        if response.starts_with("HTTP/1.1 401") {
            return "401".into();
        }
        response
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or_default()
            .to_owned()
    }
}
