use super::*;
use hoshi_core::{BackgroundTask, Effort, SubagentEffort};

fn request() -> TurnRequest {
    TurnRequest {
        cwd: "C:\\work".into(),
        prompt: "hi".into(),
        attachments: Vec::new(),
        earlier_media: Vec::new(),
        resume_session_id: None,
        resume_session_at: None,
        fork_session: false,
        handoff: None,
        model: None,
        effort: Some(Effort::High),
        fast_mode: false,
        ultracode: false,
        access_mode: AccessMode::AcceptEdits,
        plan_mode: false,
        mcp: Some(McpServer {
            url: "http://127.0.0.1:4100/mcp".into(),
            authorization: "Bearer thread-1".into(),
        }),
        instructions: None,
        subagent_effort: SubagentEffort::default(),
        environment: vec![("HOSHI_THREAD_ID".into(), "thread-1".into())],
        prompt_suggestions: Default::default(),
    }
}

#[test]
fn a_thread_reaches_hoshis_mcp_server_and_its_environment() {
    let config = thread_config(&request());

    assert_eq!(
        config["mcp_servers.hoshi"],
        json!({
            "url": "http://127.0.0.1:4100/mcp",
            "http_headers": { "Authorization": "Bearer thread-1" },
            "default_tools_approval_mode": "approve",
            "tool_timeout_sec": MCP_TOOL_TIMEOUT_SECS,
        })
    );
    assert_eq!(
        config["shell_environment_policy.set.HOSHI_THREAD_ID"],
        "thread-1"
    );
}

#[test]
fn a_turn_carries_its_model_effort_and_mode() {
    let settings = TurnSettings {
        model: "gpt-6-luna".into(),
        effort: Some("high".into()),
        fast_tier: Some("priority".into()),
        access: AccessMode::FullAccess,
        cwd: "C:\\work".into(),
    };

    let params = settings.turn_params("t1", &[text_input("hi")], true);

    assert_eq!(params["threadId"], "t1");
    assert_eq!(params["model"], "gpt-6-luna");
    assert_eq!(params["effort"], "high");
    assert_eq!(params["serviceTier"], "priority");
    assert_eq!(params["approvalPolicy"], "never");
    assert_eq!(
        params["collaborationMode"],
        json!({
            "mode": "plan",
            "settings": { "model": "gpt-6-luna", "reasoning_effort": "high", "developer_instructions": null },
        })
    );
    assert_eq!(
        params["input"],
        json!([{ "type": "text", "text": "hi", "text_elements": [] }])
    );
}

#[test]
fn images_go_by_path_and_files_by_a_line_of_the_text() {
    let dir = std::env::temp_dir().join(format!("hoshi-codex-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("shot.png");
    std::fs::write(&image, b"png").unwrap();
    let attachments = [
        TurnAttachment {
            attachment: MessageAttachment::Image {
                id: "i1".into(),
                name: "shot.png".into(),
                mime_type: "image/png".into(),
                size: 3,
            },
            path: Some(image.clone()),
            extracted_text: None,
        },
        TurnAttachment {
            attachment: MessageAttachment::File {
                id: "f1".into(),
                name: "notes.txt".into(),
                mime_type: "text/plain".into(),
                size: 3,
            },
            path: Some(dir.join("notes.txt")),
            extracted_text: None,
        },
        TurnAttachment {
            attachment: MessageAttachment::Skill {
                name: "review".into(),
            },
            path: None,
            extracted_text: None,
        },
    ];
    let skills = HashMap::from([(
        "review".to_owned(),
        "C:\\skills\\review\\SKILL.md".to_owned(),
    )]);

    let input = user_input("look at $review", &attachments, &skills);

    let text = input[0]["text"].as_str().unwrap();
    assert!(text.starts_with("look at $review\n\n[Image #1 \"shot.png\" is saved at: "));
    assert!(text.contains("[File #1 \"notes.txt\" is saved at: "));
    assert_eq!(input[1], json!({ "type": "localImage", "path": image }));
    assert_eq!(
        input[2],
        json!({ "type": "skill", "name": "review", "path": "C:\\skills\\review\\SKILL.md" })
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn codex_finds_hoshis_tools_without_a_search() {
    let instructions = format!("Use mcp__hoshi__delegate_task{}.", crate::DEFERRED_TOOLS);
    assert_eq!(
        codex_instructions(&instructions),
        "Use mcp__hoshi__delegate_task."
    );
}

#[test]
fn one_shot_answers_are_read_from_their_json() {
    assert_eq!(
        parse_title("{\"title\":\"Mobile Safari Login Issue\",\"needsRefinement\":false}\n"),
        Some(GeneratedTitle {
            title: "Mobile Safari Login Issue".into(),
            needs_refinement: false,
        })
    );
    assert_eq!(parse_title("error: not signed in"), None);
    let commit =
        titles::structured("```json\n{\"subject\":\"fix: keep the login\",\"body\":\"\"}\n```")
            .and_then(|output| writing::parse_commit(&output));
    assert_eq!(
        commit.map(|commit| commit.subject),
        Some("fix: keep the login".into())
    );
}

fn rpc_error(code: i64, message: &str) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        data: Value::Null,
    }
}

type Opened = Result<(String, Option<String>), TurnFailure>;

/// Opens the thread `t1` resumes against answers given in turn, and the calls made.
fn resume_with(answers: Vec<Result<Value, RpcError>>) -> (Opened, Vec<String>) {
    let answers = Mutex::new(answers.into_iter());
    let calls = Mutex::new(Vec::new());
    let call = |method: &str, _params: Value| {
        lock(&calls).push(method.to_owned());
        lock(&answers)
            .next()
            .unwrap_or_else(|| Err(RpcError::gone()))
    };
    let request = TurnRequest {
        resume_session_id: Some("t1".into()),
        ..request()
    };
    let opened = open_thread(&call, &request, Duration::ZERO);
    (opened, calls.into_inner().unwrap())
}

#[test]
fn a_fork_opens_a_copy_of_the_thread_through_its_turn_unarchiving_it_first() {
    let answers = Mutex::new(
        vec![
            Err(rpc_error(-32600, "session t1 is archived")),
            Ok(json!({})),
            Ok(json!({ "thread": { "id": "t2" } })),
        ]
        .into_iter(),
    );
    let calls = Mutex::new(Vec::new());
    let call = |method: &str, params: Value| {
        lock(&calls).push((method.to_owned(), params));
        lock(&answers)
            .next()
            .unwrap_or_else(|| Err(RpcError::gone()))
    };
    let request = TurnRequest {
        resume_session_id: Some("t1".into()),
        resume_session_at: Some("turn-1".into()),
        fork_session: true,
        ..request()
    };

    let opened = open_thread(&call, &request, Duration::ZERO);

    assert_eq!(opened.unwrap().0, "t2");
    let calls = calls.into_inner().unwrap();
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(methods, ["thread/fork", "thread/unarchive", "thread/fork"]);
    let fork = &calls[2].1;
    assert_eq!(fork["threadId"], "t1");
    assert_eq!(fork["lastTurnId"], "turn-1");
    assert_eq!(fork["excludeTurns"], true);

    let whole = Mutex::new(Vec::new());
    let call = |method: &str, params: Value| {
        lock(&whole).push((method.to_owned(), params));
        Ok(json!({ "thread": { "id": "t3" } }))
    };
    let request = TurnRequest {
        resume_session_at: None,
        ..request
    };
    assert_eq!(
        open_thread(&call, &request, Duration::ZERO).unwrap().0,
        "t3"
    );
    let whole = whole.into_inner().unwrap();
    assert_eq!(whole[0].0, "thread/fork");
    assert!(whole[0].1.get("lastTurnId").is_none());
}

#[test]
fn a_handoff_goes_in_as_the_conversation_s_own_items() {
    let handoff = ContextHandoff {
        context: "Context handoff (full_thread_summary):".into(),
        messages: vec![hoshi_core::HistoricalMessage {
            role: hoshi_core::HistoricalRole::Assistant,
            kind: "assistant_message",
            text: "Done.".into(),
            thread_id: "t".into(),
            turn_id: Some("m1".into()),
            item_id: "a1".into(),
            status: "completed",
            turn_status: Some(hoshi_core::TurnStatus::Completed),
        }],
        omitted_items: 0,
    };

    let items = history_items(&handoff);

    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["content"][0]["type"], "input_text");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[1]["content"][0]["type"], "output_text");
    assert!(
        items[1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("item=a1; status=completed; turn-status=completed]\nDone.")
    );
}

#[test]
fn a_thread_that_cant_be_resumed_fails_the_turn_instead_of_starting_over() {
    let (opened, calls) = resume_with(vec![Err(rpc_error(
        -32600,
        "no rollout found for thread id t1",
    ))]);
    assert_eq!(
        opened,
        Err(TurnFailure::ResumeFailed {
            detail: "no rollout found for thread id t1".into()
        })
    );
    assert_eq!(calls, ["thread/resume"]);

    let (opened, calls) = resume_with(vec![Err(rpc_error(0, "no answer to thread/resume"))]);
    assert!(matches!(opened, Err(TurnFailure::ResumeFailed { .. })));
    assert_eq!(calls, ["thread/resume"]);
}

#[test]
fn an_archived_thread_is_unarchived_and_a_closing_one_waited_for() {
    let (opened, calls) = resume_with(vec![
        Err(rpc_error(
            -32600,
            "session t1 is archived; run `codex unarchive t1`",
        )),
        Ok(json!({})),
        Err(rpc_error(-32600, "thread t1 is closing")),
        Ok(json!({ "thread": { "id": "t1" }, "model": "gpt-6-luna" })),
    ]);

    assert_eq!(opened, Ok(("t1".into(), Some("gpt-6-luna".into()))));
    assert_eq!(
        calls,
        [
            "thread/resume",
            "thread/unarchive",
            "thread/resume",
            "thread/resume"
        ]
    );
}

#[test]
fn a_thread_another_client_writes_is_in_use() {
    let writer = || Err(rpc_error(-32600, "thread t1 already has an active writer"));
    let (opened, calls) = resume_with((0..=CLOSING_TRIES).map(|_| writer()).collect());
    assert_eq!(calls.len(), CLOSING_TRIES + 1);
    assert_eq!(
        opened,
        Err(TurnFailure::ResumeFailed {
            detail: "thread in use: thread t1 already has an active writer".into()
        })
    );
}

#[test]
fn turn_errors_become_the_failures_hoshi_knows() {
    let error = |info: Value| json!({ "message": "turn failed", "codexErrorInfo": info, "additionalDetails": "  upstream said no  " });
    let limits = UsageLimits {
            windows: catalog::usage_update(&json!({ "rateLimits": {
                "limitId": "codex",
                "primary": { "usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_795_561_547 },
                "secondary": { "usedPercent": 40, "windowDurationMins": 10_080, "resetsAt": 1_796_000_000 },
            } }))
            .unwrap()
            .windows,
            banked_resets: None,
            account: None,
            extra_usage: None,
        };
    let detail = || "upstream said no".to_owned();

    assert_eq!(
        turn_failure(&error(json!("usageLimitExceeded")), Some(&limits)),
        TurnFailure::UsageLimited {
            detail: detail(),
            resets_at: Some("2026-11-24T23:05:47Z".into()),
        }
    );
    assert_eq!(
        turn_failure(&error(json!("usageLimitExceeded")), None),
        TurnFailure::UsageLimited {
            detail: detail(),
            resets_at: None,
        }
    );
    assert_eq!(
        turn_failure(&error(json!("rateLimitExceeded")), None),
        TurnFailure::Overloaded { detail: detail() }
    );
    assert_eq!(
        turn_failure(
            &error(json!({ "responseTooManyFailedAttempts": { "httpStatusCode": 429 } })),
            None
        ),
        TurnFailure::Overloaded { detail: detail() }
    );
    assert_eq!(
        turn_failure(&error(json!("unauthorized")), None),
        TurnFailure::AuthenticationFailed { detail: detail() }
    );
    assert_eq!(
        turn_failure(&error(json!("contextWindowExceeded")), None),
        TurnFailure::ContextFull { detail: detail() }
    );
    assert_eq!(
        turn_failure(
            &json!({ "message": "boom", "codexErrorInfo": "other" }),
            None
        ),
        TurnFailure::ProviderError {
            detail: "boom".into()
        }
    );
    assert_eq!(
        latest_error(
            &json!({ "message": "turn failed", "codexErrorInfo": null }),
            Some(json!({ "message": "earlier", "codexErrorInfo": "contextWindowExceeded" })),
        ),
        json!({ "message": "turn failed", "codexErrorInfo": "contextWindowExceeded" })
    );
}

fn recorded() -> (OutputSink, Arc<Mutex<Vec<ProviderOutput>>>) {
    let outputs = Arc::new(Mutex::new(Vec::new()));
    let sink = outputs.clone();
    (Box::new(move |output| lock(&sink).push(output)), outputs)
}

#[test]
fn a_retry_shows_and_one_that_stalls_fails_the_turn() {
    let (sink, outputs) = recorded();
    let turn = Turn::new(sink, Arc::default());
    turn.opened("t".into());
    let retry = |message: &str| {
        json!({ "threadId": "t", "turnId": "u", "willRetry": true, "error": {
            "message": message,
            "codexErrorInfo": { "responseStreamDisconnected": { "httpStatusCode": 429 } },
            "additionalDetails": "stream disconnected before completion",
        } })
    };

    turn.notification("error", &retry("Reconnecting... 1/5"));
    turn.notification("error", &retry("Reconnecting..."));
    let now = Instant::now();
    let waiting = turn.stalled_retry(now + RETRY_STALL_TIMEOUT / 2);
    let stalled = turn.stalled_retry(now + RETRY_STALL_TIMEOUT);
    turn.notification(
        "item/agentMessage/delta",
        &json!({ "threadId": "t", "turnId": "u", "itemId": "m", "delta": "hi" }),
    );
    let answered = turn.stalled_retry(now + RETRY_STALL_TIMEOUT);

    let retrying = |attempt, max_attempts| ProviderOutput::Retrying {
        attempt,
        max_attempts,
        retry_in_ms: None,
        error: Some("stream disconnected before completion".into()),
    };
    assert_eq!(
        lock(&outputs)[..2],
        [retrying(1, Some(5)), retrying(2, None)]
    );
    assert_eq!(waiting, None);
    assert_eq!(
        stalled,
        Some(TurnFailure::Overloaded {
            detail: "stream disconnected before completion".into()
        })
    );
    assert_eq!(answered, None);
}

#[test]
fn approvals_for_the_session_end_with_the_access_mode_they_were_given_in() {
    let mut approvals = SessionApprovals::default();
    approvals.begin("t", AccessMode::AcceptEdits);
    approvals.grant("t", AccessMode::AcceptEdits, Kind::Command);

    let kept = approvals.allows("t", AccessMode::AcceptEdits, Kind::Command);
    let elsewhere = approvals.allows("t", AccessMode::Ask, Kind::Command);
    approvals.begin("t", AccessMode::Ask);
    approvals.begin("t", AccessMode::AcceptEdits);

    assert!(kept);
    assert!(!elsewhere);
    assert!(!approvals.allows("t", AccessMode::AcceptEdits, Kind::Command));
    assert!(!approvals.allows("t", AccessMode::AcceptEdits, Kind::FileChange));
}

#[test]
fn a_thread_s_servers_still_starting_are_a_step_of_starting_up() {
    let (sink, outputs) = recorded();
    let turn = Turn::new(sink, Arc::default());
    let status = |thread: Value, name: &str, status: &str| {
        turn.notification(
            "mcpServer/startupStatus/updated",
            &json!({ "threadId": thread, "name": name, "status": status }),
        );
    };

    status(Value::Null, "global", "starting");
    status(json!("t"), "docs", "starting");
    status(json!("t"), "tickets", "starting");
    status(json!("t"), "docs", "ready");
    status(json!("t"), "tickets", "failed");
    turn.opened("t".into());
    status(json!("another"), "docs", "starting");

    let steps: Vec<Option<StartupPhase>> = lock(&outputs)
        .iter()
        .filter_map(|output| match output {
            ProviderOutput::Startup { phase } => Some(*phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        steps,
        [
            Some(StartupPhase::StartingMcp),
            Some(StartupPhase::Starting)
        ]
    );
}

#[test]
fn a_completed_turn_keeps_its_server_for_the_next_one() {
    let (sink, outputs) = recorded();
    let turn = Turn::new(sink, Arc::default());
    turn.opened("t".into());

    turn.end(TurnOutcome::Completed);

    assert!(turn.lingering.load(Ordering::SeqCst));
    assert_eq!(
        lock(&outputs).last(),
        Some(&ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Completed
        })
    );
    turn.gone(String::new());
    assert_eq!(lock(&outputs).last(), Some(&ProviderOutput::ProcessEnded));
}

#[test]
fn a_turn_that_leaves_commands_running_tells_of_them_from_the_server_it_keeps() {
    let (sink, outputs) = recorded();
    let turn = Turn::new(sink, Arc::default());
    turn.opened("t".into());
    let command = json!({ "type": "commandExecution", "id": "exec-1", "command": "npm run dev", "processId": "pty-1", "status": "inProgress" });
    turn.notification(
        "item/started",
        &json!({ "threadId": "t", "turnId": "u", "startedAtMs": 1_000, "item": command }),
    );

    turn.end(TurnOutcome::Completed);
    let lingering = turn.lingering.load(Ordering::SeqCst);
    let mut done = command.clone();
    done["status"] = json!("completed");
    turn.notification(
        "item/completed",
        &json!({ "threadId": "t", "turnId": "u", "item": done }),
    );
    turn.gone(String::new());

    let task = BackgroundTask {
        task_id: "exec-1".into(),
        tool_call_id: Some("exec-1".into()),
        description: "npm run dev".into(),
        started_at: 1_000,
    };
    assert!(lingering);
    assert_eq!(
        lock(&outputs)[1..],
        [
            ProviderOutput::ToolCallCompleted {
                item_id: "exec-1".into(),
                output: String::new(),
                is_error: false,
                detail: None,
            },
            ProviderOutput::BackgroundTasks {
                tasks: vec![task],
                waiting: false,
            },
            ProviderOutput::TurnCompleted {
                outcome: TurnOutcome::Completed
            },
            ProviderOutput::BackgroundTasks {
                tasks: Vec::new(),
                waiting: false,
            },
            ProviderOutput::ProcessEnded,
        ]
    );
}

/// A completed turn of thread `t` whose server, which answers nothing, stays for the next.
fn kept_turn(sink: OutputSink) -> (Arc<Turn>, Arc<Server>) {
    let turn = Arc::new(Turn::new(sink, Arc::default()));
    turn.opened("t".into());
    let mut server = Server::spawn(Command::new("sort")).unwrap();
    *lock(&turn.connection) = Some(server.connect(|_| {}, || {}));
    let server = Arc::new(server);
    *lock(&turn.server) = Some(server.clone());
    (turn, server)
}

#[test]
fn changed_instructions_do_not_refuse_a_turn_while_commands_run() {
    let _noting = crate::agent_processes::tests::noting();
    let launch = Launch::of(&request());
    let changed = TurnRequest {
        instructions: Some("Jira is connected.".into()),
        resume_session_id: Some("t".into()),
        ..request()
    };
    assert_ne!(changed.instructions, launch.instructions);
    let (sink, _outputs) = recorded();
    let (turn, server) = kept_turn(sink);
    let command = |method: &str, status: &str| {
        let item = json!({ "type": "commandExecution", "id": "exec-1", "command": "npm run dev", "processId": "pty-1", "status": status });
        turn.notification(
            method,
            &json!({ "threadId": "t", "turnId": "u", "item": item }),
        );
    };
    let next = |request: &TurnRequest| turn.continue_with(request, &launch, None);
    command("item/started", "inProgress");
    assert_eq!(next(&changed), Err(ProcessMisfit::Busy));
    turn.end(TurnOutcome::Completed);

    let refused = [
        (
            TurnRequest {
                cwd: "C:\\other".into(),
                ..changed.clone()
            },
            ProcessMisfit::Folder,
        ),
        (
            TurnRequest {
                mcp: None,
                ..changed.clone()
            },
            ProcessMisfit::Mcp,
        ),
        (
            TurnRequest {
                environment: Vec::new(),
                ..changed.clone()
            },
            ProcessMisfit::Environment,
        ),
        (
            TurnRequest {
                fork_session: true,
                ..changed.clone()
            },
            ProcessMisfit::ConversationPoint,
        ),
        (
            TurnRequest {
                resume_session_id: Some("another".into()),
                ..changed.clone()
            },
            ProcessMisfit::Session,
        ),
    ];
    for (request, misfit) in refused {
        assert_eq!(next(&request), Err(misfit));
    }
    assert_eq!(next(&changed), Ok(()));

    turn.end(TurnOutcome::Completed);
    command("item/completed", "completed");
    assert_eq!(next(&changed), Err(ProcessMisfit::Instructions));
    server.kill();
}

#[test]
fn a_next_turn_starts_while_its_caller_holds_a_lock_the_sink_takes() {
    let _noting = crate::agent_processes::tests::noting();
    let state = Arc::new(Mutex::new(Vec::new()));
    let shared = state.clone();
    let (turn, server) = kept_turn(Box::new(move |output| lock(&shared).push(output)));
    turn.end(TurnOutcome::Completed);
    turn.notification(
        "mcpServer/startupStatus/updated",
        &json!({ "threadId": "t", "name": "docs", "status": "starting" }),
    );
    let next = TurnRequest {
        resume_session_id: Some("t".into()),
        ..request()
    };

    let (sender, started) = mpsc::channel();
    let caller = state.clone();
    thread::spawn(move || {
        let _held = lock(&caller);
        let _ = sender.send(turn.continue_with(&next, &Launch::of(&next), None));
    });
    let started = started.recv_timeout(Duration::from_secs(20));
    server.kill();

    assert_eq!(started, Ok(Ok(())));
}

#[test]
fn a_turn_that_ends_otherwise_keeps_nothing_running() {
    let (sink, outputs) = recorded();
    let turn = Turn::new(sink, Arc::default());
    turn.opened("t".into());
    turn.notification(
            "item/started",
            &json!({ "threadId": "t", "item": { "type": "commandExecution", "id": "exec-1", "command": "sleep 9", "status": "inProgress" } }),
        );

    turn.end(TurnOutcome::Interrupted);
    turn.gone(String::new());

    assert!(!turn.lingering.load(Ordering::SeqCst));
    assert_eq!(
        lock(&outputs)[1..],
        [ProviderOutput::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }]
    );
}

#[test]
fn a_new_thread_uses_the_catalog_default_while_explicit_and_resumed_threads_keep_theirs() {
    let catalog = Catalog {
        models: ProviderModels {
            provider: PROVIDER.into(),
            default_model: Some("gpt-6.3-astra".into()),
            ..ProviderModels::default()
        },
        fast_tiers: HashMap::new(),
    };

    let fresh = catalog.with_default_model(request());
    assert_eq!(fresh.model.as_deref(), Some("gpt-6.3-astra"));

    let mut explicit = request();
    explicit.model = Some("gpt-6-luna".into());
    assert_eq!(
        catalog.with_default_model(explicit).model.as_deref(),
        Some("gpt-6-luna")
    );

    let mut resumed = request();
    resumed.resume_session_id = Some("t1".into());
    assert_eq!(catalog.with_default_model(resumed).model, None);
}

#[test]
fn a_new_chat_before_discovery_completes_loads_models_to_apply_the_default() {
    let (sink, _) = recorded();
    let turn = Turn::new(sink, Arc::default());
    let empty = Catalog::default();
    let mut fresh = request();
    let loaded = turn.resolve_catalog(&mut fresh, &empty, || {
        Some(vec![
            json!({
                "model": "gpt-6-astra",
                "displayName": "GPT-6 Astra",
                "isDefault": true,
                "supportedReasoningEfforts": [{ "reasoningEffort": "high" }],
                "defaultReasoningEffort": "high",
            }),
            json!({
                "model": "gpt-6.3-astra",
                "displayName": "GPT-6.3 Astra",
                "isDefault": false,
                "serviceTiers": [{ "id": "priority", "name": "Fast" }],
            }),
        ])
    });
    assert_eq!(fresh.model.as_deref(), Some("gpt-6.3-astra"));
    fresh.fast_mode = true;
    assert_eq!(
        loaded.fast_tier("gpt-6.3-astra", &fresh).as_deref(),
        Some("priority")
    );
    let retained = lock(&turn.catalog).clone();
    assert_eq!(
        retained.fast_tier("gpt-6.3-astra", &fresh).as_deref(),
        Some("priority")
    );
    let mut unset = request();
    unset.effort = None;
    assert_eq!(retained.effective_effort("gpt-6-astra", &unset), None);

    let mut failed = request();
    assert!(resolve_turn_catalog(&mut failed, &empty, || None).is_none());
    assert_eq!(failed.model, None);

    let mut explicit = request();
    explicit.model = Some("gpt-6-luna".into());
    assert!(
        resolve_turn_catalog(&mut explicit, &empty, || {
            panic!("explicit model without fast_mode should not query model/list")
        })
        .is_none()
    );
    assert_eq!(explicit.model.as_deref(), Some("gpt-6-luna"));

    let mut explicit_fast = request();
    explicit_fast.model = Some("gpt-6.3-astra".into());
    explicit_fast.fast_mode = true;
    let loaded_fast = resolve_turn_catalog(&mut explicit_fast, &empty, || {
        Some(vec![json!({
            "id": "openai.gpt-6.3-astra",
            "displayName": "GPT-6.3 Astra",
            "serviceTiers": [{ "id": "priority", "name": "Fast" }],
        })])
    })
    .unwrap();
    assert_eq!(explicit_fast.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(
        loaded_fast
            .fast_tier("gpt-6.3-astra", &explicit_fast)
            .as_deref(),
        Some("priority")
    );
    assert_eq!(
        loaded_fast
            .fast_tier("openai.gpt-6.3-astra", &explicit_fast)
            .as_deref(),
        Some("priority")
    );

    let mut resumed = request();
    resumed.resume_session_id = Some("t1".into());
    assert!(
        resolve_turn_catalog(&mut resumed, &empty, || {
            panic!("resumed thread without fast_mode should not query model/list")
        })
        .is_none()
    );
    assert_eq!(resumed.model, None);

    let (sink, _) = recorded();
    let cold_turn = Turn::new(sink, Arc::default());
    let upgraded = cold_turn.retained_catalog(Some(loaded_fast.clone()));
    assert_eq!(
        upgraded
            .fast_tier("gpt-6.3-astra", &explicit_fast)
            .as_deref(),
        Some("priority")
    );
    assert!(!lock(&cold_turn.catalog).models.models.is_empty());
}

#[test]
fn gpt_6_astra_sends_medium_when_effort_is_unset_without_overriding_explicit_choices() {
    let catalog = Catalog {
        models: catalog::catalog(
            &[
                json!({
                    "model": "gpt-6-astra",
                    "displayName": "GPT-6 Astra",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "medium" },
                        { "reasoningEffort": "high" },
                    ],
                    "defaultReasoningEffort": "high",
                }),
                json!({
                    "model": "gpt-6.3-astra",
                    "displayName": "GPT-6.3 Astra",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "medium" },
                        { "reasoningEffort": "high" },
                    ],
                    "defaultReasoningEffort": "high",
                }),
            ],
            Some((0, 177, 3)),
            0,
        ),
        fast_tiers: HashMap::new(),
    };

    let mut unset = request();
    unset.effort = None;
    assert_eq!(
        catalog.effective_effort("gpt-6-astra", &unset).as_deref(),
        Some("medium")
    );
    assert_eq!(
        catalog
            .effective_effort("openai.gpt-6-astra", &unset)
            .as_deref(),
        Some("medium")
    );
    assert_eq!(catalog.effective_effort("gpt-6.3-astra", &unset), None);

    let high_only = Catalog {
        models: catalog::catalog(
            &[json!({
                "model": "gpt-6-astra",
                "displayName": "GPT-6 Astra",
                "supportedReasoningEfforts": [{ "reasoningEffort": "high" }],
                "defaultReasoningEffort": "high",
            })],
            Some((0, 177, 3)),
            0,
        ),
        fast_tiers: HashMap::new(),
    };
    assert_eq!(high_only.effective_effort("gpt-6-astra", &unset), None);
    assert_eq!(
        high_only.effective_effort("openai.gpt-6-astra", &unset),
        None
    );

    let explicit = request();
    assert_eq!(
        catalog
            .effective_effort("gpt-6-astra", &explicit)
            .as_deref(),
        Some("high")
    );

    let mut ultra = unset;
    ultra.ultracode = true;
    assert_eq!(
        catalog.effective_effort("gpt-6-astra", &ultra).as_deref(),
        Some(ULTRA_EFFORT)
    );
}

#[test]
fn forgetting_the_version_discards_an_in_flight_catalog_load() {
    let mut cache = Cache::default();
    let generation = cache.generation;
    assert_eq!(
        cache.store_version(generation, Some((0, 177, 2))),
        Ok(Some((0, 177, 2)))
    );
    assert_eq!(cache.store_version(generation, None), Ok(Some((0, 177, 2))));
    assert_eq!(cache.version, Some(Some((0, 177, 2))));

    cache.forget();

    let stale = Catalog {
        models: catalog::catalog(&[], Some((0, 177, 2)), 0),
        fast_tiers: HashMap::new(),
    };
    assert!(cache.store_catalog(generation, stale).is_err());
    assert!(cache.catalog.is_none());
    assert!(cache.store_version(generation, Some((0, 177, 2))).is_err());
    assert!(cache.version.is_none());

    let fresh_generation = cache.generation;
    let fresh = Catalog {
        models: catalog::catalog(&[], Some((0, 177, 3)), 0),
        fast_tiers: HashMap::new(),
    };
    assert!(cache.store_catalog(fresh_generation, fresh).is_ok());
    assert!(cache.catalog.is_some());
}

#[test]
fn an_invalidated_version_probe_retries_instead_of_reporting_missing() {
    let adapter = CodexAdapter::new(None, None);
    let mut probes = 0;
    let version = adapter.resolve_version(|| {
        probes += 1;
        if probes == 1 {
            adapter.forget_version();
            Some((0, 177, 2))
        } else {
            Some((0, 177, 3))
        }
    });
    assert_eq!(probes, 2);
    assert_eq!(version, Some((0, 177, 3)));
    assert_eq!(lock(&adapter.cache).version, Some(Some((0, 177, 3))));
}

#[test]
fn an_invalidated_catalog_load_retries_instead_of_returning_empty() {
    let adapter = CodexAdapter::new(None, None);
    let mut version_probes = 0;
    let mut model_loads = 0;
    let catalog = adapter
        .resolve_catalog(
            || {
                version_probes += 1;
                if version_probes == 1 {
                    Some((0, 177, 2))
                } else {
                    Some((0, 177, 3))
                }
            },
            || {
                model_loads += 1;
                if model_loads == 1 {
                    adapter.forget_version();
                    Some(vec![json!({
                        "model": "gpt-6-astra",
                        "displayName": "GPT-6 Astra",
                        "isDefault": true,
                    })])
                } else {
                    Some(vec![json!({
                        "model": "gpt-6.3-astra",
                        "displayName": "GPT-6.3 Astra",
                        "isDefault": true,
                    })])
                }
            },
        )
        .unwrap();
    assert_eq!(version_probes, 2);
    assert_eq!(model_loads, 2);
    assert_eq!(
        catalog.models.default_model.as_deref(),
        Some("gpt-6.3-astra")
    );
    assert!(
        !catalog
            .models
            .models
            .iter()
            .any(|model| model.update_required)
    );
    assert_eq!(
        lock(&adapter.cache)
            .catalog
            .as_ref()
            .and_then(|cached| cached.models.default_model.as_deref()),
        Some("gpt-6.3-astra")
    );
}

#[test]
fn a_completed_turn_samples_what_the_user_may_write_next() {
    let asking = |prompt: &str, prompt_suggestions| TurnRequest {
        prompt: prompt.into(),
        prompt_suggestions,
        attachments: Vec::new(),
        ..request()
    };
    let ended = |outcome| {
        let (sink, outputs) = recorded();
        let turn = Turn::new(sink, Arc::default());
        turn.opened("t".into());
        *lock(&turn.completed) = Some("u1".into());
        turn.end(outcome);
        lock(&outputs).clear();
        (turn, outputs)
    };
    let after = PromptSuggestions::AfterTurn;

    let (turn, outputs) = ended(TurnOutcome::Completed);
    turn.suggest_prompt("u1", &asking("fix it", after), |method, params| {
        assert_eq!(method, "thread/sample");
        assert_eq!(params["threadId"], "t");
        assert_eq!(params["expectedTurnId"], "u1");
        assert_eq!(params["turnTrigger"], "automation");
        assert_eq!(params["effort"], "low");
        assert_eq!(params["prompt"], crate::prompt_suggestion::INSTRUCTION);
        Ok(json!({ "text": " now add tests " }))
    });
    assert_eq!(
        *lock(&outputs),
        [ProviderOutput::PromptSuggestion {
            text: "now add tests".into()
        }]
    );

    lock(&outputs).clear();
    turn.suggest_prompt("u1", &asking("fix it", after), |_, _| {
        *lock(&turn.completed) = Some("u2".into());
        Ok(json!({ "text": "now add tests" }))
    });
    assert!(
        lock(&outputs).is_empty(),
        "another turn completed meanwhile"
    );

    let never = |_: &str, _: Value| -> Result<Value, RpcError> { panic!("not worth a sample") };
    let (turn, _) = ended(TurnOutcome::Completed);
    turn.suggest_prompt("u1", &asking("fix it", PromptSuggestions::NotNow), never);
    turn.suggest_prompt("u1", &asking("fix it", PromptSuggestions::Off), never);
    turn.suggest_prompt("u1", &asking("/compact", after), never);
    let (stopped, _) = ended(TurnOutcome::Interrupted);
    stopped.suggest_prompt("u1", &asking("fix it", after), never);
}

#[test]
fn a_turn_overtaken_by_the_next_one_as_it_ends_samples_nothing() {
    let slot: Arc<Mutex<Option<Arc<Turn>>>> = Arc::default();
    let next = slot.clone();
    let turn = Arc::new(Turn::new(
        Box::new(move |output| {
            if matches!(output, ProviderOutput::TurnCompleted { .. })
                && let Some(turn) = lock(&next).as_ref()
            {
                *lock(&turn.completed) = Some("u2".into());
            }
        }),
        Arc::default(),
    ));
    turn.opened("t".into());
    *lock(&turn.completed) = Some("u1".into());
    *lock(&slot) = Some(turn.clone());
    let request = TurnRequest {
        prompt: "fix it".into(),
        prompt_suggestions: PromptSuggestions::AfterTurn,
        attachments: Vec::new(),
        ..request()
    };

    turn.end_and_suggest(TurnOutcome::Completed, &request, |_, _| {
        panic!("the next turn's own to sample")
    });
    lock(&slot).take();
}
