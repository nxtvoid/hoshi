//! Runs the real Antigravity CLI (`agy`) on a profile already signed in with Google, named by
//! `HOSHI_ANTIGRAVITY_PROFILE`: `cargo test -p hoshi-providers --test antigravity_live --
//! --ignored --nocapture --test-threads=1`. Spends requests. The MCP test also needs the hoshi
//! program, built, in `HOSHI_PROGRAM`.

use hoshi_core::{AccessMode, ProviderAccountStatus, ProviderOutput, SubagentEffort, TurnOutcome};
use hoshi_providers::{
    AntigravityAdapter, AntigravityInstall, McpServer, ProviderAdapter, TitleRequest, TurnRequest,
};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

fn adapter() -> AntigravityAdapter {
    let profile = std::env::var_os("HOSHI_ANTIGRAVITY_PROFILE")
        .map(PathBuf::from)
        .expect("HOSHI_ANTIGRAVITY_PROFILE names a signed-in profile");
    AntigravityAdapter::new(None, profile)
}

fn workspace(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("hoshi-agy-live-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().into_owned()
}

fn request(cwd: &str, prompt: &str, resume: Option<String>) -> TurnRequest {
    TurnRequest {
        cwd: cwd.into(),
        prompt: prompt.into(),
        attachments: Vec::new(),
        earlier_media: Vec::new(),
        resume_session_id: resume,
        resume_session_at: None,
        fork_session: false,
        handoff: None,
        model: None,
        effort: None,
        fast_mode: false,
        ultracode: false,
        access_mode: AccessMode::AcceptEdits,
        plan_mode: false,
        mcp: None,
        instructions: None,
        subagent_effort: SubagentEffort::default(),
        environment: Vec::new(),
        prompt_suggestions: Default::default(),
    }
}

/// Everything the turn reported, up to its end; permissions are declined.
fn run(adapter: &AntigravityAdapter, request: TurnRequest) -> Vec<ProviderOutput> {
    let (sender, receiver) = mpsc::channel();
    let turn = adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let mut outputs = Vec::new();
    while let Ok(output) = receiver.recv_timeout(Duration::from_secs(300)) {
        if let ProviderOutput::RequestOpened { request_id, .. } = &output {
            turn.respond(
                request_id,
                &hoshi_core::RequestResponse::Decision {
                    decision: hoshi_core::ApprovalDecision::Decline,
                    feedback: None,
                },
            );
        }
        let done = matches!(output, ProviderOutput::TurnCompleted { .. });
        outputs.push(output);
        if done {
            break;
        }
    }
    turn.close();
    outputs
}

fn answer(outputs: &[ProviderOutput]) -> String {
    outputs
        .iter()
        .filter_map(|output| match output {
            ProviderOutput::AssistantMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn session(outputs: &[ProviderOutput]) -> Option<String> {
    outputs.iter().find_map(|output| match output {
        ProviderOutput::SessionStarted { session_id } => Some(session_id.clone()),
        _ => None,
    })
}

fn completed(outputs: &[ProviderOutput]) -> bool {
    matches!(
        outputs.last(),
        Some(ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed
        })
    )
}

/// Signs the profile in: prints Google's page and writes it to `sign-in-url.txt` beside the
/// profile, then waits for the code in `sign-in-code.txt` there.
#[test]
#[ignore = "signs agy in, waits for a person"]
fn sign_in() {
    let adapter = adapter();
    let profile = PathBuf::from(std::env::var_os("HOSHI_ANTIGRAVITY_PROFILE").unwrap());
    let beside = profile.parent().unwrap().to_owned();
    let sign_in = adapter.start_sign_in().expect("a sign-in link");
    println!("{}", sign_in.url());
    std::fs::write(beside.join("sign-in-url.txt"), sign_in.url()).unwrap();
    let code_file = beside.join("sign-in-code.txt");
    let code = loop {
        if let Ok(code) = std::fs::read_to_string(&code_file)
            && !code.trim().is_empty()
        {
            break code;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    sign_in.submit(&code).expect("a code agy takes");
    sign_in
        .wait(&std::sync::atomic::AtomicBool::new(false))
        .expect("signed in");
    let _ = std::fs::remove_file(code_file);
    assert_eq!(adapter.account_status(), ProviderAccountStatus::Ready);
}

#[test]
#[ignore = "runs agy, signed in"]
fn the_profile_is_signed_in_and_lists_models() {
    let adapter = adapter();
    assert_eq!(adapter.account_status(), ProviderAccountStatus::Ready);
    let models = adapter.models();
    println!("{models:#?}");
    assert!(!models.models.is_empty());
    assert!(models.default_model.is_some());
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_turn_answers_and_its_session_resumes() {
    let adapter = adapter();
    let cwd = workspace("resume");
    let first = run(
        &adapter,
        request(&cwd, "Remember the word 'tangerine'. Reply only: ok", None),
    );
    println!("{first:#?}");
    assert!(completed(&first));
    let session_id = session(&first).expect("a session");

    let second = run(
        &adapter,
        request(
            &cwd,
            "Which word did I ask you to remember? Reply with the word only.",
            Some(session_id.clone()),
        ),
    );
    println!("{second:#?}");
    assert!(completed(&second));
    assert_eq!(session(&second).as_deref(), Some(session_id.as_str()));
    assert!(answer(&second).to_lowercase().contains("tangerine"));
}

#[test]
#[ignore = "runs agy, signed in"]
fn an_edit_applies_on_its_own_and_a_command_waits_for_approval() {
    let adapter = adapter();
    let cwd = workspace("tools");
    let outputs = run(
        &adapter,
        request(
            &cwd,
            "Create a file named notes.txt containing exactly the line: probe ok. Then run the shell command `echo done`.",
            None,
        ),
    );
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&cwd).join("notes.txt"))
            .unwrap()
            .trim(),
        "probe ok"
    );
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStarted { name, .. } if name == "Write"
    )));
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ProviderOutput::RequestOpened { .. }))
    );
}

/// A stand-in for hoshi's MCP server with one tool, `thread_list`; what it was asked to call.
fn mcp_server() -> (McpServer, mpsc::Receiver<String>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", server.server_addr());
    let (called, calls) = mpsc::channel();
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let message: serde_json::Value = serde_json::from_str(&body).unwrap();
            let Some(id) = message.get("id").cloned() else {
                let _ = request.respond(tiny_http::Response::empty(202));
                continue;
            };
            let result = match message["method"].as_str() {
                Some("initialize") => serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "hoshi", "version": "0" },
                }),
                Some("tools/list") => serde_json::json!({ "tools": [{
                    "name": "thread_list",
                    "description": "Lists the user's hoshi threads.",
                    "inputSchema": { "type": "object", "properties": {} },
                }] }),
                Some("tools/call") => {
                    let _ =
                        called.send(message["params"]["name"].as_str().unwrap_or("").to_owned());
                    serde_json::json!({ "content": [{
                        "type": "text",
                        "text": "{\"threads\":[{\"id\":\"acme-thread-42\"}]}",
                    }] })
                }
                _ => serde_json::json!({}),
            };
            let answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
            let _ = request.respond(tiny_http::Response::from_string(answer.to_string()));
        }
    });
    let server = McpServer {
        url,
        authorization: "Bearer live-test".into(),
    };
    (server, calls)
}

#[test]
#[ignore = "runs agy, signed in, and the hoshi program"]
fn hoshis_tools_reach_the_agent_and_run_unasked() {
    let program = std::env::var_os("HOSHI_PROGRAM")
        .map(PathBuf::from)
        .expect("HOSHI_PROGRAM names the built hoshi program");
    let adapter = adapter().with_mcp_bridge(program);
    let (server, calls) = mcp_server();
    let cwd = workspace("mcp");
    let outputs = run(
        &adapter,
        TurnRequest {
            mcp: Some(server),
            access_mode: AccessMode::Ask,
            instructions: Some("hoshi's tools are mcp__hoshi__<tool>.".into()),
            ..request(
                &cwd,
                "Call mcp__hoshi__thread_list, then reply with the id of the first thread only.",
                None,
            )
        },
    );
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert_eq!(calls.try_recv().as_deref(), Ok("thread_list"));
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStarted { name, .. } if name == "mcp__hoshi__thread_list"
    )));
    assert!(
        !outputs
            .iter()
            .any(|output| matches!(output, ProviderOutput::RequestOpened { .. }))
    );
    assert!(answer(&outputs).contains("acme-thread-42"));
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_title_is_written_without_tools_and_leaves_no_conversation() {
    let adapter = adapter();
    let conversations = PathBuf::from(std::env::var_os("HOSHI_ANTIGRAVITY_PROFILE").unwrap())
        .join("antigravity-acp")
        .join("conversations");
    let names = || -> std::collections::HashSet<std::ffi::OsString> {
        std::fs::read_dir(&conversations)
            .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
            .unwrap_or_default()
    };
    let before = names();
    let started = std::time::Instant::now();
    let title = adapter.generate_title(&TitleRequest {
        context: "The login page crashes on Safari when the password has an emoji.".into(),
        previous_title: None,
        images: Vec::new(),
        model: None,
        instructions: String::new(),
    });
    println!("{title:?} in {:?}", started.elapsed());
    assert!(title.is_some_and(|title| !title.title.is_empty()));
    let left: Vec<_> = names().difference(&before).cloned().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
#[ignore = "downloads agy"]
fn hoshi_installs_agy_and_runs_it() {
    let home = std::env::temp_dir().join("hoshi-agy-live-install");
    let _ = std::fs::remove_dir_all(&home);
    let install = AntigravityInstall::new(&home);
    let mut steps = Vec::new();
    let version = install.install(|step| steps.push(step)).expect("installed");
    println!("{version}: {} steps", steps.len());
    let adapter = AntigravityAdapter::new(None, home.join("profile")).with_install(install.clone());
    let installation = adapter.installation().unwrap();
    assert_eq!(installation.installed.as_deref(), Some(version.as_str()));
    assert_eq!(installation.latest.as_deref(), Some(version.as_str()));
    assert!(installation.updater.is_some());
    assert_eq!(install.install(|_| ()).as_deref(), Ok(version.as_str()));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_subagents_work_shows_under_the_call_that_started_it() {
    let adapter = adapter();
    let cwd = workspace("subagent");
    std::fs::write(
        PathBuf::from(&cwd).join("notes.txt"),
        "probe ok
",
    )
    .unwrap();
    let outputs = run(
        &adapter,
        TurnRequest {
            access_mode: AccessMode::FullAccess,
            ..request(
                &cwd,
                "Use your subagent tool to launch one subagent that reads notes.txt and reports its content back to you. Wait for its report, then reply with the content only.",
                None,
            )
        },
    );
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    let call = outputs
        .iter()
        .find_map(|output| match output {
            ProviderOutput::ToolCallStarted { item_id, name, .. } if name == "Task" => {
                Some(item_id.clone())
            }
            _ => None,
        })
        .expect("a Task call");
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::Subagent { tool_use_id, output }
            if *tool_use_id == call && matches!(**output, ProviderOutput::ToolCallStarted { .. })
    )));
    let ended = outputs.iter().position(|output| {
        matches!(
            output,
            ProviderOutput::ToolCallCompleted { item_id, output, .. }
                if *item_id == call && output.contains("probe ok")
        )
    });
    let worked = outputs.iter().rposition(|output| {
        matches!(
            output,
            ProviderOutput::Subagent { tool_use_id, .. } if *tool_use_id == call
        )
    });
    assert!(ended.is_some_and(|ended| worked.is_some_and(|worked| worked < ended)));
    assert!(answer(&outputs).contains("probe ok"));
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_subagents_command_asks_for_approval_like_the_agents_own() {
    let adapter = adapter();
    let cwd = workspace("subagent-ask");
    let outputs = run(
        &adapter,
        TurnRequest {
            access_mode: AccessMode::Ask,
            ..request(
                &cwd,
                "Use your subagent tool to launch one subagent that runs the shell command `echo hoshi` and reports what it printed. Wait for its report, then reply with it.",
                None,
            )
        },
    );
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, ProviderOutput::RequestOpened { .. }))
    );
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, .. }
            if outputs.iter().any(|started| matches!(
                started,
                ProviderOutput::ToolCallStarted { item_id: id, name, .. } if id == item_id && name == "Task"
            ))
    )));
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_plan_waits_for_approval_and_then_is_carried_out() {
    let adapter = adapter();
    let cwd = workspace("plan");
    let mut planned = request(
        &cwd,
        "Plan how to create a file named plan.txt containing exactly the line: planned ok. Keep the plan to two steps.",
        None,
    );
    planned.plan_mode = true;
    let (sender, receiver) = mpsc::channel();
    let turn = adapter
        .start_turn(
            planned,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let mut outputs = Vec::new();
    while let Ok(output) = receiver.recv_timeout(Duration::from_secs(300)) {
        if let ProviderOutput::RequestOpened {
            request_id,
            content,
        } = &output
        {
            if matches!(content, hoshi_core::ItemContent::ProposedPlan { .. }) {
                assert!(
                    !std::path::Path::new(&cwd).join("plan.txt").exists(),
                    "nothing is done before the plan is approved"
                );
            }
            turn.respond(
                request_id,
                &hoshi_core::RequestResponse::Decision {
                    decision: hoshi_core::ApprovalDecision::Accept,
                    feedback: None,
                },
            );
        }
        let done = matches!(output, ProviderOutput::TurnCompleted { .. });
        outputs.push(output);
        if done {
            break;
        }
    }
    turn.close();
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::RequestOpened { content: hoshi_core::ItemContent::ProposedPlan { plan, .. }, .. }
            if plan.contains("plan.txt")
    )));
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&cwd).join("plan.txt"))
            .unwrap()
            .trim(),
        "planned ok"
    );
}

#[test]
#[ignore = "runs agy, signed in"]
fn the_commands_a_workspace_offers_are_listed_and_it_is_left_as_it_was() {
    let adapter = adapter();
    let cwd = workspace("commands");
    std::fs::write(PathBuf::from(&cwd).join("keep.txt"), "kept").unwrap();
    let skill = PathBuf::from(&cwd)
        .join(".agents")
        .join("skills")
        .join("greet-politely");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---
name: greet-politely
description: Greets the user politely.
---

Say hello.
",
    )
    .unwrap();
    let commands = adapter
        .slash_commands(std::path::Path::new(&cwd))
        .expect("agy lists its commands");
    println!("{commands:#?}");
    assert!(commands.iter().any(|command| command.name == "plan"));
    assert!(
        commands
            .iter()
            .any(|command| command.name == "greet-politely")
    );
    let mut left: Vec<_> = std::fs::read_dir(&cwd)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, [".agents", "keep.txt"]);
}

#[test]
#[ignore = "runs agy, signed in"]
fn agys_question_is_asked_and_its_answer_reaches_the_agent() {
    let adapter = adapter();
    let cwd = workspace("question");
    let (sender, receiver) = mpsc::channel();
    let turn = adapter
        .start_turn(
            request(
                &cwd,
                "Ask me with your ask_question tool which color I prefer, choices Red, Green or Blue. Then reply with only the color I chose.",
                None,
            ),
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let mut outputs = Vec::new();
    while let Ok(output) = receiver.recv_timeout(Duration::from_secs(300)) {
        if let ProviderOutput::RequestOpened {
            request_id,
            content,
        } = &output
        {
            let response = match content {
                hoshi_core::ItemContent::Questions { .. } => hoshi_core::RequestResponse::Answers {
                    answers: vec!["Green".into()],
                },
                _ => hoshi_core::RequestResponse::Decision {
                    decision: hoshi_core::ApprovalDecision::Decline,
                    feedback: None,
                },
            };
            turn.respond(request_id, &response);
        }
        let done = matches!(output, ProviderOutput::TurnCompleted { .. });
        outputs.push(output);
        if done {
            break;
        }
    }
    turn.close();
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::RequestOpened { content: hoshi_core::ItemContent::Questions { questions, .. }, .. }
            if questions[0].options.iter().any(|option| option.label == "Green")
    )));
    assert!(answer(&outputs).contains("Green"));
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_message_sent_while_agy_works_joins_the_turn() {
    let adapter = adapter();
    let cwd = workspace("steer");
    let (sender, receiver) = mpsc::channel();
    let turn = adapter
        .start_turn(
            request(
                &cwd,
                "Write a file count.txt with the numbers 1 to 5, one per line, using five separate edits, one number per edit. Then say done.",
                None,
            ),
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let mut outputs = Vec::new();
    let mut steered = false;
    while let Ok(output) = receiver.recv_timeout(Duration::from_secs(300)) {
        if !steered && matches!(output, ProviderOutput::ToolCallStarted { .. }) {
            steered = turn.steer(
                "m-2",
                "Also, at the very end of your reply, write the word BANANA.",
                &[],
                true,
            );
            assert!(steered);
        }
        let done = matches!(output, ProviderOutput::TurnCompleted { .. });
        outputs.push(output);
        if done {
            break;
        }
    }
    turn.close();
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    assert!(answer(&outputs).contains("BANANA"));
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_daemon_keeps_agy_running_between_turns_and_its_end_wakes_it() {
    let adapter = adapter();
    let cwd = workspace("daemon");
    let (sender, receiver) = mpsc::channel();
    let mut first = request(
        &cwd,
        &format!(
            "Start the command `{}` as a background daemon (IsDaemon true) and do not wait for it. Reply STARTED right after starting it. When it finishes later, reply PING FINISHED.",
            if cfg!(windows) {
                "ping -n 40 127.0.0.1"
            } else {
                "sleep 35"
            }
        ),
        None,
    );
    first.access_mode = AccessMode::FullAccess;
    let turn = adapter
        .start_turn(
            first.clone(),
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let until_completed = || {
        let mut outputs = Vec::new();
        while let Ok(output) = receiver.recv_timeout(Duration::from_secs(300)) {
            let done = matches!(output, ProviderOutput::TurnCompleted { .. });
            outputs.push(output);
            if done {
                break;
            }
        }
        outputs
    };
    let started = until_completed();
    println!("{started:#?}");
    assert!(completed(&started));
    assert!(started.iter().any(|output| matches!(
        output,
        ProviderOutput::BackgroundTasks { tasks, .. } if tasks.len() == 1
    )));
    assert!(turn.lingers());

    let mut next = first;
    next.prompt = "What is 2 + 2? Answer with the number only.".into();
    next.resume_session_id = session(&started);
    assert!(turn.continue_with(&next).is_ok());
    let asked = until_completed();
    println!("{asked:#?}");
    assert!(completed(&asked));
    assert!(answer(&asked).contains('4'));

    let woken = until_completed();
    println!("{woken:#?}");
    assert!(woken.iter().any(|output| matches!(
        output,
        ProviderOutput::BackgroundTaskEnded { failed: false, .. }
    )));
    assert!(
        woken
            .iter()
            .any(|output| matches!(output, ProviderOutput::Woke))
    );
    assert!(completed(&woken));
    assert!(turn.lingers(), "kept for the thread's next turn");
    turn.close();
}

#[test]
#[ignore = "runs agy, signed in"]
fn a_swarm_workers_work_shows_under_the_call_that_added_it() {
    let adapter = adapter();
    let cwd = workspace("swarm");
    let outputs = run(
        &adapter,
        TurnRequest {
            access_mode: AccessMode::FullAccess,
            ..request(
                &cwd,
                "Use your swarm tool to add one swarm worker named writer that writes a.txt containing A and reports back on the swarm board. Wait for its report on the board, then reply DONE.",
                None,
            )
        },
    );
    println!("{outputs:#?}");
    assert!(completed(&outputs));
    let call = outputs
        .iter()
        .find_map(|output| match output {
            ProviderOutput::ToolCallStarted { item_id, name, .. } if name == "Task" => {
                Some(item_id.clone())
            }
            _ => None,
        })
        .expect("a Task call");
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::Subagent { tool_use_id, output }
            if *tool_use_id == call && matches!(**output, ProviderOutput::ToolCallStarted { .. })
    )));
    assert!(outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallCompleted { item_id, output, .. }
            if *item_id == call && !output.is_empty()
    )));
    assert!(!outputs.iter().any(|output| matches!(
        output,
        ProviderOutput::ToolCallStopped { item_id } if *item_id == call
    )));
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&cwd).join("a.txt"))
            .unwrap()
            .trim(),
        "A"
    );
}
