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
        let messages = self.dir.join(id).join(".system_generated").join("messages");
        fs::create_dir_all(&messages).unwrap();
        fs::write(messages.join("read.json"), "{}").unwrap();
        let message = json!({
            "sender": sender,
            "recipient": id,
            "content": "Read notes.txt",
            "sourceMetadata": { "tool": {
                "conversationId": sender,
                "toolCall": { "id": call, "name": LAUNCH_TOOL },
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
    children.launched("call-1");
    assert!(children.holds("call-1"));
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
    assert!(!children.holds("call-1"));
}

#[test]
fn a_child_still_at_work_stops_with_the_turn() {
    let brain = Brain::new("stopped");
    let mut children = brain.children();
    children.launched("call-1");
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
    children.launched("call-1");
    children.failed("call-1");
    assert!(!children.holds("call-1"));
    assert!(children.finish().is_empty());
}

#[test]
fn a_child_whose_last_answer_failed_is_done() {
    let brain = Brain::new("errored");
    let mut children = brain.children();
    children.launched("call-1");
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
            is_error: false,
            detail: None,
        })
    );
    assert!(children.is_idle());
}

#[test]
fn a_swarm_worker_is_done_once_it_reported_on_the_board_and_waits() {
    let brain = Brain::new("worker");
    let mut children = brain.children();
    children.launched("call-1");
    brain.started("worker-1", PARENT, "call-1");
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
