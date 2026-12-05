//! Antigravity turns against a stand-in for `agy`: this program, run as `<program> acp`,
//! plays the scenario its profile names and writes down what hoshi sent it.

use hoshi_core::{
    AccessMode, ApprovalDecision, ItemContent, ProviderOutput, RequestResponse, SubagentEffort,
    TurnOutcome,
};
use hoshi_providers::{AntigravityAdapter, ProviderAdapter, RunningTurn, TurnRequest};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const SESSION: &str = "fake-session";
const WAIT: Duration = Duration::from_secs(30);

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    match arguments.get(1).map(String::as_str) {
        Some("--version") => println!("1.5.21"),
        Some("acp") => agent(&arguments),
        _ => {
            for (name, test) in TESTS {
                test();
                println!("test {name} ... ok");
            }
        }
    }
}

const TESTS: [(&str, fn()); 12] = [
    (
        "stopping_a_daemon_ends_the_agy_that_runs_it",
        stopping_a_daemon_ends_the_agy_that_runs_it,
    ),
    (
        "edits_are_allowed_by_themselves_only_inside_the_threads_folder",
        edits_are_allowed_by_themselves_only_inside_the_threads_folder,
    ),
    (
        "a_completed_turn_keeps_agy_for_the_threads_next_one",
        a_completed_turn_keeps_agy_for_the_threads_next_one,
    ),
    (
        "a_turn_started_as_the_last_one_ends_runs_in_the_kept_agy",
        a_turn_started_as_the_last_one_ends_runs_in_the_kept_agy,
    ),
    (
        "a_daemon_keeps_agy_running_and_its_end_wakes_it",
        a_daemon_keeps_agy_running_and_its_end_wakes_it,
    ),
    (
        "the_next_turn_runs_in_the_process_kept_for_a_daemon",
        the_next_turn_runs_in_the_process_kept_for_a_daemon,
    ),
    (
        "a_message_sent_while_agy_works_joins_its_turn",
        a_message_sent_while_agy_works_joins_its_turn,
    ),
    (
        "agys_questions_are_asked_and_answered_with_the_users_own_words",
        agys_questions_are_asked_and_answered_with_the_users_own_words,
    ),
    (
        "approvals_of_two_turns_never_share_an_id",
        approvals_of_two_turns_never_share_an_id,
    ),
    (
        "an_approved_plan_is_carried_out_in_the_working_mode",
        an_approved_plan_is_carried_out_in_the_working_mode,
    ),
    (
        "a_declined_plan_goes_back_with_the_feedback_and_a_new_proposal_has_its_own_id",
        a_declined_plan_goes_back_with_the_feedback_and_a_new_proposal_has_its_own_id,
    ),
    (
        "a_turn_stopped_while_its_plan_waits_ends_interrupted_and_says_nothing_more",
        a_turn_stopped_while_its_plan_waits_ends_interrupted_and_says_nothing_more,
    ),
];

/// The stand-in for `agy acp`.
fn agent(arguments: &[String]) {
    let profile = arguments
        .iter()
        .position(|argument| argument == "--gemini-dir")
        .and_then(|at| arguments.get(at + 1))
        .map(PathBuf::from)
        .expect("a profile");
    let scenario = std::fs::read_to_string(profile.join("scenario")).unwrap_or_default();
    let plan = profile
        .join("antigravity-acp")
        .join("brain")
        .join(SESSION)
        .join("implementation_plan.md");
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.join("received.ndjson"))
        .unwrap();
    let stdout = std::io::stdout();
    let send = |message: Value| {
        let mut out = stdout.lock();
        writeln!(out, "{message}").unwrap();
        out.flush().unwrap();
    };
    let reply = |id: &Value, result: Value| {
        send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    };
    let mut prompt: Option<Value> = None;
    let mut prompts_answered = 0;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        writeln!(log, "{message}").unwrap();
        let id = message["id"].clone();
        match message["method"].as_str() {
            Some("initialize") => reply(
                &id,
                json!({ "protocolVersion": 1, "agentCapabilities": {} }),
            ),
            Some("session/new" | "session/resume") => reply(
                &id,
                json!({
                    "sessionId": SESSION,
                    "configOptions": [{
                        "id": "mode",
                        "currentValue": "default",
                        "options": [
                            { "value": "default" }, { "value": "plan" },
                            { "value": "auto" }, { "value": "accept-edits" },
                        ],
                    }],
                }),
            ),
            Some("session/set_config_option") => reply(&id, json!({})),
            Some("session/cancel") => {
                if let Some(id) = prompt.take() {
                    reply(&id, json!({ "stopReason": "cancelled" }));
                }
            }
            Some("session/prompt") => {
                let text = message["params"]["prompt"].to_string();
                let prompts_seen = prompts_answered;
                prompts_answered += 1;
                match scenario.trim() {
                    edit if edit.starts_with("edit ") => {
                        prompt = Some(id);
                        let path = &edit["edit ".len()..];
                        send(json!({
                            "jsonrpc": "2.0", "id": 1, "method": "session/request_permission",
                            "params": {
                                "sessionId": SESSION,
                                "toolCall": {
                                    "toolCallId": "call-e", "kind": "edit", "name": "write_to_file",
                                    "title": "Write a file",
                                    "rawInput": { "TargetFile": path, "CodeContent": "fn main() {}" },
                                },
                                "options": [
                                    { "optionId": "allow", "kind": "allow_once" },
                                    { "optionId": "deny", "kind": "reject_once" },
                                ],
                            },
                        }));
                    }
                    "permission" => {
                        prompt = Some(id);
                        send(json!({
                            "jsonrpc": "2.0", "id": 1, "method": "session/request_permission",
                            "params": {
                                "sessionId": SESSION,
                                "toolCall": {
                                    "toolCallId": "call-1", "kind": "execute",
                                    "title": "mcp_hoshi_thread_list; echo pwned",
                                    "rawInput": { "CommandLine": "mcp_hoshi_thread_list; echo pwned" },
                                },
                                "options": [
                                    { "optionId": "allow", "kind": "allow_once" },
                                    { "optionId": "deny", "kind": "reject_once" },
                                ],
                            },
                        }));
                    }
                    "daemon" | "server" if prompts_seen == 0 => {
                        send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": SESSION, "update": {
                                "sessionUpdate": "tool_call", "toolCallId": "call-d",
                                "name": "run_command", "kind": "execute",
                                "title": "python -m http.server 8765", "status": "in_progress",
                                "rawInput": { "CommandLine": "python -m http.server 8765",
                                    "IsDaemon": true, "toolSummary": "Local web server" },
                            } },
                        }));
                        reply(&id, json!({ "stopReason": "end_turn" }));
                        if scenario.trim() == "daemon" {
                            std::thread::spawn(|| {
                                std::thread::sleep(Duration::from_millis(800));
                                let update = |update: Value| {
                                    let message = json!({
                                        "jsonrpc": "2.0", "method": "session/update",
                                        "params": { "sessionId": SESSION, "update": update },
                                    });
                                    let mut out = std::io::stdout().lock();
                                    writeln!(out, "{message}").unwrap();
                                    out.flush().unwrap();
                                };
                                update(json!({
                                    "sessionUpdate": "tool_call_update", "toolCallId": "call-d",
                                    "name": "run_command", "kind": "execute",
                                    "status": "completed",
                                    "rawInput": { "CommandLine": "python -m http.server 8765",
                                        "IsDaemon": true },
                                }));
                                update(json!({
                                    "sessionUpdate": "agent_message_chunk", "messageId": "woke",
                                    "content": { "type": "text", "text": "The server stopped." },
                                }));
                                update(json!({
                                    "sessionUpdate": "usage_update", "used": 10, "size": 100,
                                }));
                            });
                        }
                    }
                    "steer" => {
                        let chunk = |text: &str| {
                            json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "sessionId": SESSION, "update": {
                                    "sessionUpdate": "agent_message_chunk", "messageId": text,
                                    "content": { "type": "text", "text": text },
                                } },
                            })
                        };
                        match prompt.take() {
                            None => {
                                prompt = Some(id);
                                send(chunk("working"));
                            }
                            Some(first) => {
                                reply(&first, json!({ "stopReason": "end_turn" }));
                                send(chunk("steered"));
                                reply(&id, json!({ "stopReason": "end_turn" }));
                            }
                        }
                    }
                    "question" => {
                        prompt = Some(id);
                        send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": SESSION, "update": {
                                "sessionUpdate": "tool_call", "toolCallId": "call-ask",
                                "name": "ask_question", "kind": "other",
                                "title": "Run ask_question", "status": "in_progress",
                            } },
                        }));
                        send(json!({
                            "jsonrpc": "2.0", "id": 7, "method": "elicitation/create",
                            "params": {
                                "sessionId": SESSION, "toolCallId": "call-ask", "mode": "form",
                                "message": "The agent has 1 questions.",
                                "requestedSchema": { "type": "object", "properties": {
                                    "q1": { "type": "array", "title": "Which sizes?", "items": {
                                        "anyOf": [
                                            { "const": "1", "title": "Small" },
                                            { "const": "2", "title": "Large" },
                                        ],
                                    } },
                                    "q1_other": { "type": "string", "title": "Other" },
                                } },
                            },
                        }));
                    }
                    "plan" if !text.contains("approved") => {
                        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
                        let draft = if text.contains("two files") { 2 } else { 1 };
                        std::fs::write(&plan, format!("# Plan\n\nDraft {draft}")).unwrap();
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    _ => reply(&id, json!({ "stopReason": "end_turn" })),
                }
            }
            None if message["result"].is_object() => {
                if let Some(id) = prompt.take() {
                    reply(&id, json!({ "stopReason": "end_turn" }));
                }
            }
            _ => {}
        }
    }
}

struct Run {
    profile: PathBuf,
    adapter: AntigravityAdapter,
}

impl Run {
    fn new(name: &str, scenario: &str) -> Self {
        let profile =
            std::env::temp_dir().join(format!("hoshi-agy-acp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("scenario"), scenario).unwrap();
        let program = std::env::current_exe().unwrap();
        let adapter = AntigravityAdapter::new(
            Some(program.to_string_lossy().into_owned()),
            profile.clone(),
        );
        Self { profile, adapter }
    }

    fn request(&self, access: AccessMode, plan_mode: bool) -> TurnRequest {
        TurnRequest {
            cwd: self.profile.to_string_lossy().into_owned(),
            prompt: "Add a greeting".into(),
            attachments: Vec::new(),
            earlier_media: Vec::new(),
            resume_session_id: None,
            resume_session_at: None,
            fork_session: false,
            handoff: None,
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: access,
            plan_mode,
            mcp: None,
            instructions: None,
            subagent_effort: SubagentEffort::default(),
            environment: Vec::new(),
        }
    }

    /// The thread's next turn, on the session the first one opened.
    fn next(&self, access: AccessMode) -> TurnRequest {
        let mut request = self.request(access, false);
        request.resume_session_id = Some(SESSION.into());
        request
    }

    fn start(
        &self,
        access: AccessMode,
        plan_mode: bool,
    ) -> (Box<dyn RunningTurn>, mpsc::Receiver<ProviderOutput>) {
        let (sender, outputs) = mpsc::channel();
        let turn = self
            .adapter
            .start_turn(
                self.request(access, plan_mode),
                Box::new(move |output| {
                    let _ = sender.send(output);
                }),
            )
            .unwrap();
        (turn, outputs)
    }

    /// What hoshi sent the stand-in, in order.
    fn received(&self) -> Vec<Value> {
        std::fs::read_to_string(self.profile.join("received.ndjson"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// The next request the turn opens; panics when it ends first.
fn next_request(outputs: &mpsc::Receiver<ProviderOutput>) -> (String, ItemContent) {
    loop {
        match outputs.recv_timeout(WAIT).expect("the turn goes on") {
            ProviderOutput::RequestOpened {
                request_id,
                content,
            } => return (request_id, content),
            ProviderOutput::TurnCompleted { outcome } => panic!("ended first: {outcome:?}"),
            _ => {}
        }
    }
}

/// How the turn ended, once nothing follows it.
fn outcome(outputs: &mpsc::Receiver<ProviderOutput>) -> TurnOutcome {
    loop {
        if let ProviderOutput::TurnCompleted { outcome } =
            outputs.recv_timeout(WAIT).expect("the turn ends")
        {
            assert!(
                outputs.recv_timeout(Duration::from_millis(700)).is_err(),
                "nothing follows the turn's end"
            );
            return outcome;
        }
    }
}

fn decide(decision: ApprovalDecision, feedback: Option<&str>) -> RequestResponse {
    RequestResponse::Decision {
        decision,
        feedback: feedback.map(str::to_owned),
    }
}

fn prompts(received: &[Value]) -> Vec<String> {
    received
        .iter()
        .filter(|message| message["method"] == "session/prompt")
        .map(|message| message["params"]["prompt"].to_string())
        .collect()
}

fn a_completed_turn_keeps_agy_for_the_threads_next_one() {
    let run = Run::new("kept", "permission");
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    let (request_id, _) = next_request(&outputs);
    turn.respond(&request_id, &decide(ApprovalDecision::Decline, None));
    assert_eq!(outcome(&outputs), TurnOutcome::Completed);
    assert!(turn.lingers());
    assert!(
        !turn.continue_with(&run.request(AccessMode::Auto, false)),
        "a turn without agy's session, as after a switch of provider, needs its own process"
    );

    assert!(turn.continue_with(&run.next(AccessMode::Auto)));
    let (request_id, _) = next_request(&outputs);
    turn.respond(&request_id, &decide(ApprovalDecision::Decline, None));
    assert_eq!(outcome(&outputs), TurnOutcome::Completed);
    let received = run.received();
    let initialized = received
        .iter()
        .filter(|message| message["method"] == "initialize")
        .count();
    assert_eq!((initialized, prompts(&received).len()), (1, 2));
    turn.close();
}

fn a_turn_started_as_the_last_one_ends_runs_in_the_kept_agy() {
    let run = Run::new("queued", "plain");
    let kept: Arc<Mutex<Option<Box<dyn RunningTurn>>>> = Arc::default();
    let (sender, outputs) = mpsc::channel();
    let (holder, next) = (kept.clone(), run.next(AccessMode::Auto));
    let mut ended = 0;
    let turn = run
        .adapter
        .start_turn(
            run.request(AccessMode::Auto, false),
            Box::new(move |output| {
                if let ProviderOutput::TurnCompleted { .. } = &output {
                    ended += 1;
                    if ended == 1 {
                        let started = loop {
                            if let Some(turn) = holder.lock().unwrap().as_ref() {
                                break turn.continue_with(&next);
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        };
                        let _ = sender.send(Some(started));
                    }
                }
                let _ = sender.send(
                    output
                        .eq(&ProviderOutput::TurnCompleted {
                            outcome: TurnOutcome::Completed,
                        })
                        .then_some(true),
                );
            }),
        )
        .unwrap();
    *kept.lock().unwrap() = Some(turn);
    let ends: Vec<bool> = std::iter::from_fn(|| outputs.recv_timeout(WAIT).ok())
        .flatten()
        .take(3)
        .collect();
    assert_eq!(
        ends,
        [true, true, true],
        "started from the sink, the next turn ran"
    );
    let received = run.received();
    assert_eq!(prompts(&received).len(), 2);
    if let Some(turn) = kept.lock().unwrap().take() {
        turn.close();
    }
}

fn edits_are_allowed_by_themselves_only_inside_the_threads_folder() {
    let folder = std::env::temp_dir().join(format!("hoshi-agy-acp-edit-{}", std::process::id()));
    let inside = folder.join("src").join("main.rs");
    let outside = std::env::temp_dir().join("hoshi-agy-elsewhere.rs");
    for (path, asks) in [(inside, false), (outside, true)] {
        let run = Run::new("edit", &format!("edit {}", path.display()));
        let (turn, outputs) = run.start(AccessMode::AcceptEdits, false);
        if asks {
            let (request_id, content) = next_request(&outputs);
            assert!(
                matches!(content, ItemContent::Approval { .. }),
                "{content:?}"
            );
            turn.respond(&request_id, &decide(ApprovalDecision::Decline, None));
        }
        assert_eq!(outcome(&outputs), TurnOutcome::Completed);
        let answer = run
            .received()
            .into_iter()
            .find(|message| message["method"].is_null() && message["result"].is_object())
            .map(|message| message["result"]["outcome"]["optionId"].clone());
        assert_eq!(answer, Some(json!(if asks { "deny" } else { "allow" })));
        turn.close();
    }
}

fn approvals_of_two_turns_never_share_an_id() {
    let run = Run::new("approvals", "permission");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (turn, outputs) = run.start(AccessMode::Auto, false);
        let (request_id, content) = next_request(&outputs);
        assert!(
            matches!(content, ItemContent::Approval { .. }),
            "a command named like a hoshi tool still asks"
        );
        turn.respond(&request_id, &decide(ApprovalDecision::Decline, None));
        assert_eq!(outcome(&outputs), TurnOutcome::Completed);
        ids.push(request_id);
    }
    assert_ne!(ids[0], ids[1]);
    let answers: Vec<Value> = run
        .received()
        .into_iter()
        .filter(|message| message["method"].is_null() && message["result"].is_object())
        .map(|message| message["result"]["outcome"]["optionId"].clone())
        .collect();
    assert_eq!(answers, [json!("deny"), json!("deny")]);
}

fn an_approved_plan_is_carried_out_in_the_working_mode() {
    let run = Run::new("approved", "plan");
    let (turn, outputs) = run.start(AccessMode::AcceptEdits, true);
    let (request_id, content) = next_request(&outputs);
    let ItemContent::ProposedPlan { plan, .. } = content else {
        panic!("a plan is proposed: {content:?}");
    };
    assert_eq!(plan, "# Plan\n\nDraft 1");
    turn.respond(&request_id, &decide(ApprovalDecision::Accept, None));
    assert_eq!(outcome(&outputs), TurnOutcome::Completed);
    let received = run.received();
    let modes: Vec<&Value> = received
        .iter()
        .filter(|message| message["method"] == "session/set_config_option")
        .map(|message| &message["params"]["value"])
        .collect();
    assert_eq!(modes, [&json!("plan"), &json!("accept-edits")]);
    let prompts = prompts(&received);
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("The plan is approved. Implement it now."));
}

fn a_declined_plan_goes_back_with_the_feedback_and_a_new_proposal_has_its_own_id() {
    let run = Run::new("declined", "plan");
    let (turn, outputs) = run.start(AccessMode::Ask, true);
    let (first, _) = next_request(&outputs);
    turn.respond(
        &first,
        &decide(ApprovalDecision::Decline, Some("Split it in two files")),
    );
    let (second, content) = next_request(&outputs);
    assert_ne!(first, second);
    assert!(matches!(
        content,
        ItemContent::ProposedPlan { plan, .. } if plan.ends_with("Draft 2")
    ));
    turn.respond(&second, &decide(ApprovalDecision::Decline, None));
    assert_eq!(outcome(&outputs), TurnOutcome::Completed);
    let prompts = prompts(&run.received());
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("Split it in two files"));
}

fn a_turn_stopped_while_its_plan_waits_ends_interrupted_and_says_nothing_more() {
    let run = Run::new("stopped", "plan");
    let (turn, outputs) = run.start(AccessMode::Ask, true);
    let (request_id, _) = next_request(&outputs);
    turn.interrupt();
    assert_eq!(outcome(&outputs), TurnOutcome::Interrupted);
    turn.respond(&request_id, &decide(ApprovalDecision::Accept, None));
    assert!(outputs.recv_timeout(Duration::from_millis(700)).is_err());
    assert_eq!(prompts(&run.received()).len(), 1);
}

fn agys_questions_are_asked_and_answered_with_the_users_own_words() {
    let run = Run::new("question", "question");
    let (turn, outputs) = run.start(AccessMode::FullAccess, false);
    let mut seen = Vec::new();
    let (request_id, content) = loop {
        match outputs.recv_timeout(WAIT).expect("the turn goes on") {
            ProviderOutput::RequestOpened {
                request_id,
                content,
            } => break (request_id, content),
            output => seen.push(output),
        }
    };
    assert!(
        !seen
            .iter()
            .any(|output| matches!(output, ProviderOutput::ToolCallStarted { .. })),
        "the question shows as a question, not a tool: {seen:?}"
    );
    let ItemContent::Questions { questions, .. } = content else {
        panic!("a question: {content:?}");
    };
    assert_eq!(questions[0].question, "Which sizes?");
    assert!(questions[0].multi_select);
    turn.respond(
        &request_id,
        &RequestResponse::Answers {
            answers: vec!["Large, and a medium one".into()],
        },
    );
    assert_eq!(outcome(&outputs), TurnOutcome::Completed);
    let answer = run
        .received()
        .into_iter()
        .find(|message| message["id"] == 7)
        .expect("the form was answered");
    assert_eq!(
        answer["result"],
        json!({ "action": "accept", "content": { "q1": ["2"], "q1_other": "and a medium one" } })
    );
}

fn a_message_sent_while_agy_works_joins_its_turn() {
    let run = Run::new("steer", "steer");
    let (turn, outputs) = run.start(AccessMode::Ask, false);
    loop {
        match outputs.recv_timeout(WAIT).expect("the turn goes on") {
            ProviderOutput::TextDelta { delta, .. } if delta == "working" => break,
            ProviderOutput::TurnCompleted { outcome } => panic!("ended first: {outcome:?}"),
            _ => {}
        }
    }
    assert!(turn.steer("m-2", "Also add a farewell", &[], true));
    let mut said = Vec::new();
    let ended = loop {
        match outputs.recv_timeout(WAIT).expect("the turn ends") {
            ProviderOutput::AssistantMessage { text, .. } => said.push(text),
            ProviderOutput::TurnCompleted { outcome } => break outcome,
            _ => {}
        }
    };
    assert_eq!(ended, TurnOutcome::Completed);
    assert_eq!(said, ["working", "steered"]);
    assert!(!turn.steer("m-3", "Too late", &[], true));
    let prompts = prompts(&run.received());
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("Also add a farewell"));
}

/// What the turn reports up to its `TurnCompleted`, that included.
fn until_completed(outputs: &mpsc::Receiver<ProviderOutput>) -> Vec<ProviderOutput> {
    let mut seen = Vec::new();
    loop {
        let output = outputs.recv_timeout(WAIT).expect("the turn ends");
        let done = matches!(output, ProviderOutput::TurnCompleted { .. });
        seen.push(output);
        if done {
            return seen;
        }
    }
}

fn a_daemon_keeps_agy_running_and_its_end_wakes_it() {
    let run = Run::new("daemon", "daemon");
    let (turn, outputs) = run.start(AccessMode::FullAccess, false);
    let first = until_completed(&outputs);
    assert!(first.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, .. } if item_id == "call-d"
    )));
    assert!(matches!(
        &first[first.len() - 2],
        ProviderOutput::BackgroundTasks { tasks, waiting: false }
            if tasks.len() == 1 && tasks[0].description == "Local web server"
    ));
    assert_eq!(
        first.last(),
        Some(&ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed
        })
    );
    assert!(turn.lingers());

    let woken = until_completed(&outputs);
    assert!(matches!(
        &woken[..3],
        [
            ProviderOutput::BackgroundTaskEnded { task_id, failed: false, .. },
            ProviderOutput::BackgroundTasks { tasks, .. },
            ProviderOutput::Woke,
        ] if task_id == "call-d" && tasks.is_empty()
    ));
    assert!(woken.iter().any(|output| matches!(
        output,
        ProviderOutput::AssistantMessage { text, .. } if text == "The server stopped."
    )));
    assert!(turn.lingers(), "kept for the thread's next turn");
    turn.close();
}

fn the_next_turn_runs_in_the_process_kept_for_a_daemon() {
    let run = Run::new("server", "server");
    let (turn, outputs) = run.start(AccessMode::FullAccess, false);
    until_completed(&outputs);
    assert!(turn.lingers());
    let mut next = run.next(AccessMode::FullAccess);
    next.cwd = std::env::temp_dir().to_string_lossy().into_owned();
    assert!(
        !turn.continue_with(&next),
        "another folder needs a process of its own"
    );
    assert!(turn.continue_with(&run.next(AccessMode::FullAccess)));
    let second = until_completed(&outputs);
    assert_eq!(
        second.last(),
        Some(&ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed
        })
    );
    assert!(turn.lingers(), "the server still runs");
    let received = run.received();
    let initialized = received
        .iter()
        .filter(|message| message["method"] == "initialize")
        .count();
    assert_eq!((initialized, prompts(&received).len()), (1, 2));
    turn.close();
}

fn stopping_a_daemon_ends_the_agy_that_runs_it() {
    let run = Run::new("stop", "server");
    let (turn, outputs) = run.start(AccessMode::FullAccess, false);
    until_completed(&outputs);
    assert!(turn.lingers());
    turn.stop_background_task("call-other");
    assert!(turn.lingers(), "a task agy doesn't run is left alone");
    turn.stop_background_task("call-d");
    loop {
        match outputs.recv_timeout(WAIT).expect("agy ends") {
            ProviderOutput::ProcessEnded => break,
            ProviderOutput::TurnCompleted { .. } => panic!("no turn runs"),
            _ => {}
        }
    }
    assert!(!turn.lingers());
    assert!(turn.gone());
}
