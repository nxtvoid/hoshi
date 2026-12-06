use super::*;
use std::io::Write;

const PARENT: &str = "parent-session";

struct Brain {
    dir: PathBuf,
}

impl Brain {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("hoshi-agy-children-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn children(&self) -> Children {
        Children::new(
            self.dir.clone(),
            PARENT.into(),
            SystemTime::now() - Duration::from_secs(60),
        )
    }

    /// A conversation `id` that `sender`'s call `call` started.
    fn started(&self, id: &str, sender: &str, call: &str) {
        self.started_by(id, sender, call, LAUNCH_TOOL);
    }

    fn started_by(&self, id: &str, sender: &str, call: &str, tool: &str) {
        let messages = self.dir.join(id).join(".system_generated").join("messages");
        fs::create_dir_all(&messages).unwrap();
        fs::write(messages.join("read.json"), "{}").unwrap();
        let message = json!({
            "sender": sender,
            "recipient": id,
            "content": "Read notes.txt",
            "sourceMetadata": { "tool": {
                "conversationId": sender,
                "toolCall": { "id": call, "name": tool },
            } },
        });
        fs::write(messages.join("m1.json"), message.to_string()).unwrap();
    }

    fn write(&self, id: &str, text: &str) {
        let logs = self.dir.join(id).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("transcript_full.jsonl"))
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    fn step(&self, id: &str, step: Value) {
        self.write(id, &format!("{step}\n"));
    }
}

impl Drop for Brain {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn launch(children: &mut Children, call: &str) {
    assert!(!children.held(&json!({
        "sessionUpdate": "tool_call", "toolCallId": call, "name": LAUNCH_TOOL, "status": "pending",
    })));
}

fn ended(outputs: &[ProviderOutput], call: &str) -> bool {
    outputs.iter().any(|output| {
        matches!(output, ProviderOutput::ToolCallCompleted { item_id, .. } if item_id == call)
    })
}

fn inner(outputs: &[ProviderOutput]) -> Vec<&ProviderOutput> {
    outputs
        .iter()
        .filter_map(|output| match output {
            ProviderOutput::Subagent {
                tool_use_id,
                output,
            } if tool_use_id == "call-1" => Some(output.as_ref()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_childs_steps_go_under_the_call_that_started_it_which_ends_with_its_report() {
    let brain = Brain::new("report");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    assert!(children.held(&json!({ "toolCallId": "call-1", "status": "completed" })));
    brain.started("child-1", PARENT, "call-1");
    brain.started("other", "another-session", "call-1");
    brain.step("child-1", json!({
        "step_index": 0, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "<SYSTEM_MESSAGE>…",
    }));
    brain.step(
        "child-1",
        json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE",
            "model": "gemini-4-neon-high",
            "tool_calls": [{ "name": "read_file", "args": { "Path": "C:\\work\\notes.txt" } }],
        }),
    );
    brain.write("child-1", "{\"step_index\": 2, \"type\": \"GENER");

    let first = children.poll();
    assert!(matches!(
        &first[0],
        ProviderOutput::ToolCallDetail { item_id, detail: ToolDetail::Subagent { model, .. } }
            if item_id == "call-1" && model == "gemini-4-neon-high"
    ));
    assert!(matches!(
        inner(&first)[..],
        [ProviderOutput::ToolCallStarted { name, .. }] if name == "Read"
    ));

    brain.write(
        "child-1",
        "IC\", \"status\": \"DONE\", \"content\": \"Created At: 2026-12-04T02:04:18-03:00\\nCompleted At: 2026-12-04T02:04:18-03:00\\n1: probe ok\"}\n",
    );
    brain.step(
        "child-1",
        json!({
            "step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{ "name": "send_message", "args": {
                "Message": "notes.txt says: probe ok", "Recipient": PARENT,
            } }],
        }),
    );
    brain.step(
        "child-1",
        json!({
            "step_index": 4, "type": "GENERIC", "status": "DONE", "content": "Message sent.",
        }),
    );
    brain.step(
        "child-1",
        json!({
            "step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE",
            "content": "Reported it to the caller.",
        }),
    );
    let second = children.poll();
    let steps = inner(&second);
    assert!(!steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStarted { item_id, .. } if item_id == "child-1-3-0"
    )));
    assert!(!steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { output, .. } if output == "Message sent."
    )));
    assert!(matches!(
        steps[0],
        ProviderOutput::ToolCallCompleted { output, is_error: false, .. } if output == "1: probe ok"
    ));
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::AssistantMessage { text, .. } if text == "Reported it to the caller."
    )));
    assert_eq!(
        second.last(),
        Some(&ProviderOutput::ToolCallCompleted {
            item_id: "call-1".into(),
            output: "notes.txt says: probe ok".into(),
            is_error: false,
            detail: None,
        })
    );
    assert!(children.is_idle());
}

#[test]
fn a_child_still_at_work_stops_with_the_turn() {
    let brain = Brain::new("stopped");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step(
        "child-1",
        json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "cargo test" } }],
        }),
    );
    let outputs = children.finish();
    assert!(inner(&outputs).iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStopped { item_id } if item_id == "child-1-1-0"
    )));
    assert_eq!(
        &outputs[outputs.len() - 2..],
        [
            ProviderOutput::ToolCallCompleted {
                item_id: "call-1".into(),
                output: String::new(),
                is_error: false,
                detail: None,
            },
            ProviderOutput::ToolCallStopped {
                item_id: "call-1".into()
            },
        ]
    );
    assert!(children.finish().is_empty());
}

#[test]
fn a_launch_that_failed_waits_for_no_child() {
    let brain = Brain::new("failed");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    assert!(!children.held(&json!({ "toolCallId": "call-1", "status": "failed" })));
    assert!(children.is_idle());
    assert!(children.finish().is_empty());
}

#[test]
fn a_child_whose_last_answer_failed_is_done() {
    let brain = Brain::new("errored");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step(
        "child-1",
        json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "ERROR",
            "content": "The model is overloaded.",
        }),
    );
    let outputs = children.poll();
    assert_eq!(
        outputs.last(),
        Some(&ProviderOutput::ToolCallCompleted {
            item_id: "call-1".into(),
            output: "The model is overloaded.".into(),
            is_error: true,
            detail: None,
        })
    );
    assert!(children.is_idle());
}

#[test]
fn a_swarm_worker_is_done_once_it_reported_on_the_board_and_waits() {
    let brain = Brain::new("worker");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started_by("worker-1", PARENT, "call-1", "swarm");
    brain.step(
        "worker-1",
        json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{ "name": "swarm_wait", "args": { "since": 0 } }],
        }),
    );
    brain.step(
        "worker-1",
        json!({ "step_index": 2, "type": "GENERIC", "status": "DONE", "content": "No news." }),
    );
    assert!(!children.poll().iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, .. } if item_id == "call-1"
    )));
    brain.step(
        "worker-1",
        json!({
            "step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [
                { "name": "post_message", "args": { "text": "@coordinator [done] Wrote b.txt" } },
                { "name": "swarm_wait", "args": { "since": 2 } },
            ],
        }),
    );
    let outputs = children.poll();
    assert!(
        !inner(&outputs)
            .iter()
            .any(|output| matches!(output, ProviderOutput::ToolCallStarted { .. })),
        "the board's report and wait are no steps of their own: {outputs:?}"
    );
    assert_eq!(
        outputs.last(),
        Some(&ProviderOutput::ToolCallCompleted {
            item_id: "call-1".into(),
            output: "@coordinator [done] Wrote b.txt".into(),
            is_error: false,
            detail: None,
        })
    );
    assert!(children.is_idle());
}

impl Brain {
    fn message(&self, id: &str, file: &str, message: Value) {
        let messages = self.dir.join(id).join(".system_generated").join("messages");
        fs::create_dir_all(&messages).unwrap();
        fs::write(messages.join(file), message.to_string()).unwrap();
    }

    fn parent_record(&self, segments: &[&str], record: Value) {
        let file = segments.iter().fold(
            self.dir.join(PARENT).join(".system_generated"),
            |path, segment| path.join(segment),
        );
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, record.to_string()).unwrap();
    }
}

fn planner(index: i64, tools: &[&str]) -> Value {
    json!({
        "step_index": index, "type": "PLANNER_RESPONSE", "status": "DONE",
        "tool_calls": tools.iter().map(|name| json!({ "name": name, "args": {} })).collect::<Vec<_>>(),
    })
}

fn last_words(index: i64, text: &str) -> Value {
    json!({ "step_index": index, "type": "PLANNER_RESPONSE", "status": "DONE", "content": text })
}

#[test]
fn a_child_found_before_its_launch_is_read_once_the_launch_arrives() {
    let brain = Brain::new("early");
    let mut children = brain.children();
    launch(&mut children, "call-0");
    brain.started("child-1", PARENT, "call-1");
    brain.step("child-1", last_words(1, "Done early."));
    assert!(!ended(&children.poll(), "call-1"));
    launch(&mut children, "call-1");
    assert!(ended(&children.poll(), "call-1"));
}

#[test]
fn a_child_launched_without_the_parents_conversation_named_is_still_its_own() {
    let brain = Brain::new("unnamed");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.message(
        "child-1",
        "a.json",
        json!({
            "sender": PARENT,
            "sourceMetadata": { "tool": { "toolCall": { "id": "call-9", "name": "send_message" } } },
        }),
    );
    brain.message(
        "child-1",
        "b.json",
        json!({
            "sender": PARENT,
            "sourceMetadata": { "tool": { "toolCall": { "id": "call-1", "name": LAUNCH_TOOL } } },
        }),
    );
    brain.step("child-1", last_words(1, "Finished."));
    let outputs = children.poll();
    assert!(ended(&outputs, "call-1"), "{outputs:?}");
}

#[test]
fn a_swarm_call_waits_for_every_worker_it_adds() {
    let brain = Brain::new("swarm");
    let mut children = brain.children();
    assert!(!children.held(&json!({
        "toolCallId": "call-1", "name": "swarm", "status": "pending",
        "rawInput": { "action": "add", "n": 2 },
    })));
    brain.started_by("worker-1", PARENT, "call-1", "swarm");
    brain.step("worker-1", last_words(1, "First part done."));
    assert!(!ended(&children.poll(), "call-1"));
    brain.started_by("worker-2", PARENT, "call-1", "swarm");
    brain.step("worker-2", last_words(1, "Second part done."));
    let outputs = children.poll();
    assert!(ended(&outputs, "call-1"), "{outputs:?}");
}

#[test]
fn a_checkpoint_or_an_error_takes_no_tools_result() {
    let brain = Brain::new("checkpoint");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step("child-1", planner(1, &["read_file", "list_dir"]));
    brain.step(
        "child-1",
        json!({ "step_index": 2, "type": "CHECKPOINT", "status": "DONE", "content": "saved" }),
    );
    brain.step(
        "child-1",
        json!({ "step_index": 3, "type": "VIEW_FILE", "status": "DONE", "content": "notes" }),
    );
    brain.step(
        "child-1",
        json!({
            "step_index": 4, "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "The listing failed.",
        }),
    );
    brain.step("child-1", planner(5, &["run_command"]));
    let outputs = children.poll();
    let steps = inner(&outputs);
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, output, .. }
            if item_id == "child-1-1-0" && output == "notes"
    )));
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStopped { item_id } if item_id == "child-1-1-1"
    )));
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::AssistantMessage { text, .. } if text == "The listing failed."
    )));
    assert!(!steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, .. } if item_id == "child-1-5-0"
    )));
}

#[test]
fn the_end_of_a_launch_that_names_no_tool_waits_for_its_child() {
    let brain = Brain::new("minimal");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    assert!(children.held(&json!({ "toolCallId": "call-1", "status": "completed" })));
    assert!(!children.held(&json!({ "toolCallId": "call-1", "status": "failed" })));
    assert!(children.is_idle());
    assert!(!children.held(&json!({ "toolCallId": "call-2", "status": "completed" })));
}

#[test]
fn a_killed_child_ends_its_call() {
    let brain = Brain::new("killed");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step("child-1", planner(1, &["run_command"]));
    assert!(!ended(&children.poll(), "call-1"));
    brain.parent_record(
        &["subagents", "child-1.json"],
        json!({ "conversationId": "child-1", "state": "SUBAGENT_STATE_KILLED" }),
    );
    let outputs = children.poll();
    assert!(inner(&outputs).iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStopped { item_id } if item_id == "child-1-1-0"
    )));
    assert!(ended(&outputs, "call-1"));
    assert!(children.is_idle());
}

#[test]
fn a_swarm_worker_killed_on_the_board_ends_its_call() {
    let brain = Brain::new("board-killed");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started_by("worker-1", PARENT, "call-1", "swarm");
    brain.step("worker-1", planner(1, &["run_command"]));
    assert!(!ended(&children.poll(), "call-1"));
    brain.parent_record(
        &["swarm", "members.json"],
        json!({ "members": { "writer": { "conversation_id": "worker-1", "phase": "KILLED" } } }),
    );
    assert!(ended(&children.poll(), "call-1"));
}

#[test]
fn a_child_at_a_tool_keeps_the_turn_from_going_silent() {
    let brain = Brain::new("heard");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step("child-1", planner(1, &["run_command"]));
    children.poll();
    let long_ago = Instant::now() - Duration::from_secs(3600);
    children.heard = long_ago;
    let before = Instant::now();
    assert!(children.heard() >= before);
    brain.step(
        "child-1",
        json!({ "step_index": 2, "type": "RUN_COMMAND", "status": "DONE", "content": "ok" }),
    );
    children.poll();
    children.heard = long_ago;
    assert_eq!(children.heard(), long_ago);
    assert!(children.launches("call-1"));
    assert!(!children.launches("call-2"));
}

#[test]
fn a_transcript_is_read_a_bounded_piece_at_a_time_past_bad_bytes_and_long_lines() {
    let brain = Brain::new("bounded");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.write("child-1", "\u{1F600} broken \u{FFFD}\n");
    let logs = brain
        .dir
        .join("child-1")
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(&logs).unwrap();
    file.write_all(&[0xF0, 0x9F, b'\n']).unwrap();
    let long = "x".repeat(TRANSCRIPT_READ_MAX_BYTES as usize + 10);
    file.write_all(long.as_bytes()).unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    brain.step("child-1", planner(1, &["read_file"]));
    let mut outputs = Vec::new();
    for _ in 0..4 {
        outputs.extend(children.poll());
    }
    assert!(inner(&outputs).iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStarted { item_id, .. } if item_id == "child-1-1-0"
    )));
}

#[test]
fn a_transcript_that_shrank_is_read_again_from_its_start() {
    let brain = Brain::new("shrank");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step("child-1", json!({ "step_index": 0, "type": "USER_INPUT", "status": "DONE", "content": "x".repeat(400) }));
    children.poll();
    let logs = brain
        .dir
        .join("child-1")
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");
    fs::write(&logs, "").unwrap();
    brain.step("child-1", last_words(1, "Rewritten."));
    assert!(ended(&children.poll(), "call-1"));
}

#[test]
fn a_child_shows_its_thinking_and_a_failed_tool_tells_its_error() {
    let brain = Brain::new("thinking");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step(
        "child-1",
        json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE",
            "thinking": "Edit the file first.",
            "tool_calls": [{ "name": "edit_file", "args": {} }],
        }),
    );
    brain.step(
        "child-1",
        json!({ "step_index": 2, "type": "EDIT", "status": "ERROR", "error": "No such file." }),
    );
    let steps_outputs = children.poll();
    let steps = inner(&steps_outputs);
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::Reasoning { text, .. } if text == "Edit the file first."
    )));
    assert!(steps.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { output, is_error: true, .. } if output == "No such file."
    )));
    assert_eq!(kind_of("edit_file"), "edit");
}

#[test]
fn a_canceled_response_keeps_the_error_before_it() {
    let brain = Brain::new("canceled");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    brain.started("child-1", PARENT, "call-1");
    brain.step(
        "child-1",
        json!({
            "step_index": 1, "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "The listing failed.",
        }),
    );
    brain.step(
        "child-1",
        json!({ "step_index": 2, "type": "PLANNER_RESPONSE", "status": "CANCELLED" }),
    );
    let outputs = children.poll();
    assert!(
        matches!(
            outputs.last(),
            Some(ProviderOutput::ToolCallCompleted { is_error: true, .. })
        ),
        "{outputs:?}"
    );
}

#[test]
fn discovery_admits_no_more_children_than_there_is_room_for() {
    let brain = Brain::new("room");
    let mut children = brain.children();
    launch(&mut children, "call-1");
    for n in 0..MAX_CHILDREN - 1 {
        brain.started(&format!("child-{n}"), PARENT, "call-1");
    }
    children.poll();
    assert_eq!(children.children.len(), MAX_CHILDREN - 1);
    brain.started("extra-1", PARENT, "call-1");
    brain.started("extra-2", PARENT, "call-1");
    children.poll();
    assert_eq!(children.children.len(), MAX_CHILDREN);
}
