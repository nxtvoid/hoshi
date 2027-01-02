//! Antigravity turns and sign-ins against a stand-in for `agy`: this program, run as
//! `<program> acp`, plays the scenario its profile names and writes down what hoshi sent it.
//! Run as `<program> --sign-in-link`, it is the browser hoshi gives `agy`.

use hoshi_core::{
    AccessMode, AntigravitySignInMethod, ApprovalDecision, ItemContent, ProviderOutput,
    RequestResponse, StartupPhase, SubagentEffort, TurnFailure, TurnOutcome,
};
use hoshi_core::{ProviderAccountStatus, ProviderSignInFailure};
use hoshi_providers::{AntigravityAdapter, ProviderAdapter, RunningTurn, TurnRequest};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const SESSION: &str = "fake-session";
const WAIT: Duration = Duration::from_secs(30);

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    match arguments.get(1).map(String::as_str) {
        Some("--version") => println!("1.5.21"),
        Some("--sign-in-link") => {
            std::process::exit(hoshi_providers::sign_in_link::serve().unwrap_or(1));
        }
        Some("acp") if arguments.iter().any(|argument| argument == "--login") => login(&arguments),
        Some("acp") => agent(&arguments),
        _ => {
            for (name, test) in TESTS {
                test();
                println!("test {name} ... ok");
            }
        }
    }
}

const TESTS: [(&str, fn()); 35] = [
    (
        "models_asked_for_before_a_sign_in_changed_are_still_read_after_it",
        models_asked_for_before_a_sign_in_changed_are_still_read_after_it,
    ),
    (
        "an_agy_that_answered_once_stays_ready_when_it_fails_to_answer_again",
        an_agy_that_answered_once_stays_ready_when_it_fails_to_answer_again,
    ),
    (
        "an_agy_that_doesnt_answer_couldnt_be_checked_and_is_asked_again",
        an_agy_that_doesnt_answer_couldnt_be_checked_and_is_asked_again,
    ),
    (
        "a_health_check_keeps_the_models_and_opens_no_session",
        a_health_check_keeps_the_models_and_opens_no_session,
    ),
    (
        "models_that_cant_be_read_again_stay_until_signing_out",
        models_that_cant_be_read_again_stay_until_signing_out,
    ),
    (
        "a_personal_account_signs_in_with_the_code_its_page_shows",
        a_personal_account_signs_in_with_the_code_its_page_shows,
    ),
    (
        "gemini_enterprise_signs_in_through_acp_on_a_page_of_this_machine",
        gemini_enterprise_signs_in_through_acp_on_a_page_of_this_machine,
    ),
    (
        "gemini_enterprise_takes_the_link_agy_prints_and_needs_no_paste",
        gemini_enterprise_takes_the_link_agy_prints_and_needs_no_paste,
    ),
    (
        "a_cancelled_enterprise_sign_in_ends_its_agy",
        a_cancelled_enterprise_sign_in_ends_its_agy,
    ),
    (
        "an_enterprise_profile_signed_in_already_needs_no_page",
        an_enterprise_profile_signed_in_already_needs_no_page,
    ),
    (
        "a_turn_authenticates_with_the_profiles_method_before_its_session",
        a_turn_authenticates_with_the_profiles_method_before_its_session,
    ),
    (
        "a_refused_sign_in_fails_the_turn_as_authentication",
        a_refused_sign_in_fails_the_turn_as_authentication,
    ),
    (
        "hoshis_own_sessions_authenticate_too",
        hoshis_own_sessions_authenticate_too,
    ),
    (
        "agy_ending_mid_turn_fails_it_with_what_it_printed",
        agy_ending_mid_turn_fails_it_with_what_it_printed,
    ),
    (
        "a_prompt_agy_refuses_tells_why",
        a_prompt_agy_refuses_tells_why,
    ),
    (
        "a_session_that_cant_resume_starts_anew",
        a_session_that_cant_resume_starts_anew,
    ),
    (
        "a_cancelled_approval_and_a_stop_with_one_waiting_answer_cancelled",
        a_cancelled_approval_and_a_stop_with_one_waiting_answer_cancelled,
    ),
    (
        "a_daemons_end_that_asks_first_opens_its_request_in_a_woken_turn",
        a_daemons_end_that_asks_first_opens_its_request_in_a_woken_turn,
    ),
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
    (
        "compact_waits_for_advertised_commands_clears_usage_and_finishes_compaction",
        compact_waits_for_advertised_commands_clears_usage_and_finishes_compaction,
    ),
    (
        "compact_with_protocol_compaction_update_reports_compaction_once",
        compact_with_protocol_compaction_update_reports_compaction_once,
    ),
    (
        "compact_fails_without_prompting_when_the_session_does_not_advertise_it",
        compact_fails_without_prompting_when_the_session_does_not_advertise_it,
    ),
    (
        "compact_on_resumed_session_rejects_steer_and_wakes_on_cancel_or_exit",
        compact_on_resumed_session_rejects_steer_and_wakes_on_cancel_or_exit,
    ),
    (
        "compact_preserves_instructions_across_restart_handles_late_updates_and_blocks_steer",
        compact_preserves_instructions_across_restart_handles_late_updates_and_blocks_steer,
    ),
];

fn profile_of(arguments: &[String]) -> PathBuf {
    arguments
        .iter()
        .position(|argument| argument == "--gemini-dir")
        .and_then(|at| arguments.get(at + 1))
        .map(PathBuf::from)
        .expect("a profile")
}

/// Writes down how the stand-in was started for a sign-in.
fn note_start(profile: &Path, kind: &str) {
    let seen = json!({
        "kind": kind,
        "ssh": std::env::var_os("SSH_CONNECTION").is_some(),
        "browser": std::env::var_os("BROWSER").is_some(),
    });
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.join("sign-ins.ndjson"))
        .unwrap();
    writeln!(log, "{seen}").unwrap();
}

/// The stand-in for `agy acp --login`: prints the link, then keeps the sign-in for the one
/// code its page would show.
fn login(arguments: &[String]) {
    let profile = profile_of(arguments);
    note_start(&profile, "login");
    println!("Open this link in a browser to log in with Google:");
    println!("{PERSONAL_LINK}");
    let mut code = String::new();
    std::io::stdin().read_line(&mut code).unwrap();
    if code.trim() != "4/0-code" {
        eprintln!("agy: that code is not valid");
        std::process::exit(1);
    }
    let data = profile.join("antigravity-acp");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("antigravity-oauth-token"), "token").unwrap();
}

const PERSONAL_LINK: &str = "https://accounts.google.com/o/oauth2/auth?client_id=app&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&scope=openid&state=p123";
const BUSINESS_STATE: &str = "b123";

/// What a POSIX shell makes of `line`, for the `BROWSER` hoshi sets: words, quotes joined.
fn shell_words(line: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for c in line.chars() {
        match (quote, c) {
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (Some(open), c) if c == open => quote = None,
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                }
                started = false;
            }
            (_, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// Authenticates the way `agy` does for Gemini Enterprise: Google's link goes to the browser,
/// or is printed without one, and the answer comes back to a page on this machine.
fn business_sign_in(profile: &Path, scenario: &str) -> Result<(), String> {
    note_start(profile, "business");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let link = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=app&redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2F&response_type=code&scope=openid&state={BUSINESS_STATE}"
    );
    match std::env::var("BROWSER") {
        Ok(browser) if scenario != "business printed" => {
            let words = shell_words(&browser);
            let status = std::process::Command::new(&words[0])
                .args(words[1..].iter().map(|word| word.replace("%s", &link)))
                .status()
                .unwrap();
            assert!(status.success());
        }
        _ => {
            println!("Open the following link to authenticate the ACP server: {link}");
            std::io::stdout().flush().unwrap();
        }
    }
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
            request.push(byte[0]);
        }
        let request = String::from_utf8_lossy(&request).into_owned();
        let target = request.split_whitespace().nth(1).unwrap_or_default();
        let answers = target.contains(&format!("state={BUSINESS_STATE}"));
        let status = if answers { "200 OK" } else { "404 Not Found" };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        if !answers {
            continue;
        }
        return if target.contains("code=") {
            Ok(())
        } else {
            Err(format!("no code in {target}"))
        };
    }
}

/// The stand-in for `agy acp`.
fn agent(arguments: &[String]) {
    let profile = profile_of(arguments);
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
    let mut client_supports_compaction = false;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        writeln!(log, "{message}").unwrap();
        let id = message["id"].clone();
        match message["method"].as_str() {
            Some("initialize") => {
                client_supports_compaction =
                    message["params"]["clientCapabilities"]["session"]["compaction"].is_object();
                reply(
                    &id,
                    json!({ "protocolVersion": 1, "agentCapabilities": { "auth": { "logout": {} } } }),
                );
            }
            Some("logout") => {
                let data = profile.join("antigravity-acp");
                let _ = std::fs::remove_file(data.join("antigravity-oauth-token"));
                reply(&id, json!({}));
            }
            Some("authenticate")
                if message["params"]["methodId"] == "oauth-business"
                    && scenario.trim().starts_with("business")
                    && scenario.trim() != "business signed in" =>
            {
                match business_sign_in(&profile, scenario.trim()) {
                    Ok(()) => reply(&id, json!({})),
                    Err(error) => send(json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32000, "message": error },
                    })),
                }
            }
            Some("authenticate") if scenario.trim() == "unauthenticated" => send(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32000, "message": "Authentication required" },
            })),
            Some("authenticate") => reply(&id, json!({})),
            Some("session/resume") if scenario.trim() == "no resume" => send(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32603, "message": "no such session" },
            })),
            Some("session/new" | "session/resume") => {
                let name = scenario.trim();
                while name == "models" && profile.join("hold").exists() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let commands_during_resume = name == "compact resume";
                if commands_during_resume {
                    send(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": { "sessionId": SESSION, "update": {
                            "sessionUpdate": "available_commands_update",
                            "availableCommands": [{ "name": "compact", "description": "compact" }],
                        } },
                    }));
                }
                let modes = if name == "compact no plan" {
                    json!([{ "value": "default" }, { "value": "accept-edits" }])
                } else {
                    json!([
                        { "value": "default" }, { "value": "plan" },
                        { "value": "auto" }, { "value": "accept-edits" },
                    ])
                };
                reply(
                    &id,
                    json!({
                        "sessionId": SESSION,
                        "configOptions": [{
                            "id": "mode",
                            "currentValue": "default",
                            "options": modes,
                        }],
                        "models": if name == "models" {
                            json!({
                                "availableModels": [{ "modelId": "gemini-test", "name": "Test" }],
                                "currentModelId": "gemini-test",
                            })
                        } else {
                            Value::Null
                        },
                    }),
                );
                if name == "compact crash wait" {
                    std::thread::sleep(Duration::from_millis(50));
                    eprintln!("agy: died while advertising commands");
                    std::process::exit(3);
                }
                let advertised: Option<&[&str]> = match name {
                    "compact"
                    | "compact structured"
                    | "compact structured failed"
                    | "compact statusless"
                    | "compact in progress"
                    | "compact late"
                    | "compact other session"
                    | "compact slow normal"
                    | "compact fails"
                    | "compact no plan"
                    | "compact slow" => Some(&["compact", "plan"]),
                    "no compact" => Some(&["plan", "logout"]),
                    _ => None,
                };
                if let Some(commands) = advertised {
                    if name == "compact" {
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    let list: Vec<Value> = commands
                        .iter()
                        .map(|name| json!({ "name": name, "description": name }))
                        .collect();
                    send(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": { "sessionId": SESSION, "update": {
                            "sessionUpdate": "available_commands_update",
                            "availableCommands": list,
                        } },
                    }));
                }
            }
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
                    "crash" => {
                        eprintln!("agy: lost the connection to its server");
                        std::process::exit(3);
                    }
                    "busy" => send(json!({
                        "jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603,
                            "message": "Error 429, Message: RESOURCE_EXHAUSTED",
                        },
                    })),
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
                    "daemon" | "server" | "daemon asks" if prompts_seen == 0 => {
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
                        if scenario.trim() == "daemon asks" {
                            std::thread::spawn(|| {
                                std::thread::sleep(Duration::from_millis(800));
                                let message = json!({
                                    "jsonrpc": "2.0", "id": 5,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": SESSION,
                                        "toolCall": {
                                            "toolCallId": "call-r", "kind": "execute",
                                            "title": "python -m http.server 8765",
                                        },
                                        "options": [
                                            { "optionId": "allow", "kind": "allow_once" },
                                            { "optionId": "deny", "kind": "reject_once" },
                                        ],
                                    },
                                });
                                let mut out = std::io::stdout().lock();
                                writeln!(out, "{message}").unwrap();
                                out.flush().unwrap();
                            });
                        }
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
                    "compact" | "compact no plan" | "compact resume" => {
                        send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": SESSION, "update": {
                                "sessionUpdate": "usage_update", "used": 10_774, "size": 1_048_576,
                            } },
                        }));
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact slow" | "compact slow normal" => {
                        send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": SESSION, "update": {
                                "sessionUpdate": "usage_update", "used": 500, "size": 1_048_576,
                            } },
                        }));
                        std::thread::sleep(Duration::from_millis(250));
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact structured" => {
                        if client_supports_compaction {
                            for status in ["in_progress", "completed", "completed"] {
                                send(json!({
                                    "jsonrpc": "2.0", "method": "session/update",
                                    "params": { "sessionId": SESSION, "update": {
                                        "sessionUpdate": "compaction_update",
                                        "compactionId": "c1",
                                        "status": status,
                                    } },
                                }));
                            }
                        }
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact structured failed" => {
                        if client_supports_compaction {
                            send(json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "sessionId": SESSION, "update": {
                                    "sessionUpdate": "compaction_update",
                                    "compactionId": "c1",
                                    "status": "failed",
                                    "error": "nothing to compact",
                                } },
                            }));
                        }
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact statusless" => {
                        if client_supports_compaction {
                            send(json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "sessionId": SESSION, "update": {
                                    "sessionUpdate": "compaction_update",
                                    "compactionId": "c1",
                                } },
                            }));
                        }
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact in progress" => {
                        if client_supports_compaction {
                            send(json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "sessionId": SESSION, "update": {
                                    "sessionUpdate": "compaction_update",
                                    "compactionId": "c1",
                                    "status": "in_progress",
                                } },
                            }));
                        }
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact late" => {
                        if prompts_seen == 0 {
                            if client_supports_compaction {
                                send(json!({
                                    "jsonrpc": "2.0", "method": "session/update",
                                    "params": { "sessionId": SESSION, "update": {
                                        "sessionUpdate": "compaction_update",
                                        "compactionId": "c-late",
                                        "status": "in_progress",
                                    } },
                                }));
                            }
                            reply(&id, json!({ "stopReason": "end_turn" }));
                            if client_supports_compaction {
                                std::thread::sleep(Duration::from_millis(40));
                                send(json!({
                                    "jsonrpc": "2.0", "method": "session/update",
                                    "params": { "sessionId": SESSION, "update": {
                                        "sessionUpdate": "compaction_update",
                                        "compactionId": "c-late",
                                        "status": "completed",
                                    } },
                                }));
                                send(json!({
                                    "jsonrpc": "2.0", "method": "session/update",
                                    "params": { "sessionId": SESSION, "update": {
                                        "sessionUpdate": "compaction_update",
                                        "compactionId": "c-idle",
                                        "status": "completed",
                                    } },
                                }));
                            }
                        } else {
                            reply(&id, json!({ "stopReason": "end_turn" }));
                        }
                    }
                    "compact other session" => {
                        send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": "other-session", "update": {
                                "sessionUpdate": "usage_update", "used": 999, "size": 1_000,
                            } },
                        }));
                        if client_supports_compaction {
                            send(json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "sessionId": "other-session", "update": {
                                    "sessionUpdate": "compaction_update",
                                    "compactionId": "c-other",
                                    "status": "completed",
                                } },
                            }));
                        }
                        reply(&id, json!({ "stopReason": "end_turn" }));
                    }
                    "compact fails" => send(json!({
                        "jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603,
                            "message": "Error 500, Message: compaction failed",
                        },
                    })),
                    _ => reply(&id, json!({ "stopReason": "end_turn" })),
                }
            }
            None if message["result"].is_object() && message["id"] == 5 => {
                send(json!({
                    "jsonrpc": "2.0", "method": "session/update",
                    "params": { "sessionId": SESSION, "update": {
                        "sessionUpdate": "usage_update", "used": 10, "size": 100,
                    } },
                }));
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

    /// An adapter on the same stand-in and profile that signs in with `method`.
    fn adapter_for(&self, method: AntigravitySignInMethod) -> AntigravityAdapter {
        let program = std::env::current_exe().unwrap();
        AntigravityAdapter::new(
            Some(program.to_string_lossy().into_owned()),
            self.profile.clone(),
        )
        .with_sign_in(
            method,
            Some("acme-project".into()),
            Some("us-central1".into()),
        )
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
            prompt_suggestions: Default::default(),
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
        turn.continue_with(&run.request(AccessMode::Auto, false))
            .is_err(),
        "a turn without agy's session, as after a switch of provider, needs its own process"
    );

    assert!(turn.continue_with(&run.next(AccessMode::Auto)).is_ok());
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
                                break turn.continue_with(&next).is_ok();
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
        turn.continue_with(&next).is_err(),
        "another folder needs a process of its own"
    );
    assert!(
        turn.continue_with(&run.next(AccessMode::FullAccess))
            .is_ok()
    );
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

/// What the turn reports up to its `TurnCompleted`, and how it ended.
fn ended(outputs: &mpsc::Receiver<ProviderOutput>) -> (Vec<ProviderOutput>, TurnOutcome) {
    let mut seen = until_completed(outputs);
    match seen.pop() {
        Some(ProviderOutput::TurnCompleted { outcome }) => (seen, outcome),
        other => panic!("the turn ends: {other:?}"),
    }
}

fn methods(received: &[Value]) -> Vec<&str> {
    received
        .iter()
        .filter_map(|message| message["method"].as_str())
        .collect()
}

fn a_turn_authenticates_with_the_profiles_method_before_its_session() {
    let mut run = Run::new("authenticate", "plain");
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    turn.close();
    let received = run.received();
    assert_eq!(
        methods(&received)[..3],
        ["initialize", "authenticate", "session/new"]
    );
    assert_eq!(
        received[1]["params"],
        json!({ "methodId": "oauth-personal" })
    );

    run.adapter = run
        .adapter_for(AntigravitySignInMethod::GeminiApiKey)
        .with_api_key(Arc::new(|| Some("test-key".into())));
    let _ = std::fs::remove_file(run.profile.join("received.ndjson"));
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    turn.close();
    let received = run.received();
    assert_eq!(
        received[1]["params"],
        json!({ "methodId": "gemini-api-key" })
    );
}

fn a_refused_sign_in_fails_the_turn_as_authentication() {
    let run = Run::new("unauthenticated", "unauthenticated");
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    assert!(matches!(
        ended(&outputs).1,
        TurnOutcome::Failed {
            reason: TurnFailure::AuthenticationFailed { .. }
        }
    ));
    turn.close();
    assert!(!methods(&run.received()).contains(&"session/new"));
}

fn hoshis_own_sessions_authenticate_too() {
    let run = Run::new("scratch", "plain");
    let adapter = run
        .adapter_for(AntigravitySignInMethod::AgentPlatform)
        .with_api_key(Arc::new(|| Some("test-key".into())));
    adapter.models();
    let received = run.received();
    assert_eq!(
        methods(&received)[..3],
        ["initialize", "authenticate", "session/new"]
    );
    assert_eq!(
        received[1]["params"],
        json!({ "methodId": "agent-platform" })
    );
}

/// How the stand-in was started for each sign-in.
fn sign_in_starts(run: &Run) -> Vec<Value> {
    std::fs::read_to_string(run.profile.join("sign-ins.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Where Google sends the browser back to, and the state it carries, as the link says.
fn redirect_of(link: &str) -> (String, String) {
    let query = |key: &str| {
        link.split(['?', '&'])
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .unwrap()
            .replace("%3A", ":")
            .replace("%2F", "/")
    };
    (query("redirect_uri"), query("state"))
}

/// Does what the browser does once Google sent it back: asks the page at `url` for itself.
fn visit(url: &str) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_at(rest.find('/').unwrap());
    let mut stream = TcpStream::connect(host).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

fn a_personal_account_signs_in_with_the_code_its_page_shows() {
    let run = Run::new("personal-sign-in", "plain");
    let sign_in = run.adapter.start_sign_in().unwrap();
    assert_eq!(sign_in.url(), PERSONAL_LINK);
    assert!(sign_in.asks_for_code());

    sign_in.submit("4/0-code").unwrap();
    sign_in.wait(&AtomicBool::new(false)).unwrap();

    let starts = sign_in_starts(&run);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["kind"], "login");
    assert_eq!(
        starts[0]["ssh"], true,
        "a personal account keeps its sign-in in files"
    );
    assert_eq!(run.adapter.account_status(), ProviderAccountStatus::Ready);
    run.adapter.sign_out().unwrap();
    assert_eq!(
        run.adapter.account_status(),
        ProviderAccountStatus::SignedOut
    );
}

fn enterprise(run: &Run) -> AntigravityAdapter {
    run.adapter_for(AntigravitySignInMethod::GeminiEnterprise)
        .with_browser(std::env::current_exe().unwrap())
}

fn gemini_enterprise_signs_in_through_acp_on_a_page_of_this_machine() {
    let run = Run::new("enterprise-sign-in", "business");
    let adapter = enterprise(&run);
    assert_eq!(adapter.account_status(), ProviderAccountStatus::SignedOut);
    let sign_in = adapter.start_sign_in().unwrap();
    assert!(!sign_in.asks_for_code());
    assert!(
        sign_in
            .url()
            .starts_with("https://accounts.google.com/o/oauth2/v2/auth?")
    );
    let (redirect, state) = redirect_of(sign_in.url());
    assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
    assert_eq!(state, BUSINESS_STATE);

    let forged = format!("{redirect}?state=other&code=4/0Ab");
    assert!(matches!(
        sign_in.submit(&forged),
        Err(ProviderSignInFailure::Rejected { .. })
    ));
    sign_in
        .submit(&format!("{redirect}?state={state}&code=4/0Ab"))
        .unwrap();
    sign_in.wait(&AtomicBool::new(false)).unwrap();

    let received = run.received();
    assert_eq!(methods(&received)[..2], ["initialize", "authenticate"]);
    assert_eq!(
        received[1]["params"],
        json!({ "methodId": "oauth-business" })
    );
    let starts = sign_in_starts(&run);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["kind"], "business", "no `--login`");
    assert_eq!(starts[0]["browser"], true);
    if std::env::var_os("SSH_CONNECTION").is_none() {
        assert_eq!(starts[0]["ssh"], false);
    }
    assert_eq!(adapter.account_status(), ProviderAccountStatus::Ready);

    adapter.sign_out().unwrap();
    assert_eq!(adapter.account_status(), ProviderAccountStatus::SignedOut);
}

fn gemini_enterprise_takes_the_link_agy_prints_and_needs_no_paste() {
    let run = Run::new("enterprise-printed", "business printed");
    let adapter = run.adapter_for(AntigravitySignInMethod::GeminiEnterprise);
    let sign_in = adapter.start_sign_in().unwrap();
    assert!(!sign_in.asks_for_code());
    let (redirect, state) = redirect_of(sign_in.url());

    visit(&format!("{redirect}?state={state}&code=4/0Ab"));
    sign_in.wait(&AtomicBool::new(false)).unwrap();
    assert_eq!(sign_in_starts(&run)[0]["browser"], false);
    assert_eq!(adapter.account_status(), ProviderAccountStatus::Ready);
}

fn a_cancelled_enterprise_sign_in_ends_its_agy() {
    let run = Run::new("enterprise-cancel", "business");
    let adapter = enterprise(&run);
    let sign_in = adapter.start_sign_in().unwrap();
    let (redirect, _) = redirect_of(sign_in.url());
    let page = redirect
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();

    assert_eq!(
        sign_in.wait(&AtomicBool::new(true)),
        Err(ProviderSignInFailure::Cancelled)
    );
    let deadline = std::time::Instant::now() + WAIT;
    while TcpStream::connect(&page).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "agy still serves its page"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(adapter.account_status(), ProviderAccountStatus::SignedOut);
}

fn an_enterprise_profile_signed_in_already_needs_no_page() {
    let run = Run::new("enterprise-signed-in", "business signed in");
    let adapter = enterprise(&run);
    let sign_in = adapter.start_sign_in().unwrap();
    assert_eq!(sign_in.url(), "");
    sign_in.wait(&AtomicBool::new(false)).unwrap();
    assert_eq!(adapter.account_status(), ProviderAccountStatus::Ready);
}

fn agy_ending_mid_turn_fails_it_with_what_it_printed() {
    let run = Run::new("crash", "crash");
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    let outcome = ended(&outputs).1;
    assert!(
        matches!(
            &outcome,
            TurnOutcome::Failed {
                reason: TurnFailure::ProcessExited { detail }
            } if detail.contains("lost the connection to its server")
        ),
        "{outcome:?}"
    );
    assert!(!turn.lingers());
    assert!(turn.continue_with(&run.next(AccessMode::Auto)).is_err());
}

fn a_prompt_agy_refuses_tells_why() {
    let run = Run::new("busy", "busy");
    let (turn, outputs) = run.start(AccessMode::Auto, false);
    assert!(matches!(
        ended(&outputs).1,
        TurnOutcome::Failed {
            reason: TurnFailure::UsageLimited { .. }
        }
    ));
    assert!(!turn.lingers(), "a failed turn ends its process");
    turn.close();
}

fn a_session_that_cant_resume_starts_anew() {
    let run = Run::new("no-resume", "no resume");
    let (sender, outputs) = mpsc::channel();
    let turn = run
        .adapter
        .start_turn(
            run.next(AccessMode::Auto),
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    let phases: Vec<&Option<StartupPhase>> = seen
        .iter()
        .filter_map(|output| match output {
            ProviderOutput::Startup { phase } => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        [
            &Some(StartupPhase::Resuming),
            &Some(StartupPhase::Starting),
            &None
        ]
    );
    turn.close();
    let received = run.received();
    let opened: Vec<&str> = methods(&received)
        .into_iter()
        .filter(|method| matches!(*method, "session/resume" | "session/new"))
        .collect();
    assert_eq!(opened, ["session/resume", "session/new"]);
}

fn a_cancelled_approval_and_a_stop_with_one_waiting_answer_cancelled() {
    let run = Run::new("cancelled", "permission");
    let (turn, outputs) = run.start(AccessMode::Ask, false);
    let (request_id, _) = next_request(&outputs);
    turn.respond(&request_id, &decide(ApprovalDecision::Cancel, None));
    assert_eq!(ended(&outputs).1, TurnOutcome::Interrupted);
    turn.close();

    let (turn, outputs) = run.start(AccessMode::Ask, false);
    next_request(&outputs);
    turn.interrupt();
    assert_eq!(ended(&outputs).1, TurnOutcome::Interrupted);
    turn.close();
    let answers: Vec<Value> = run
        .received()
        .into_iter()
        .filter(|message| message["method"].is_null() && message["result"].is_object())
        .map(|message| message["result"]["outcome"].clone())
        .collect();
    assert_eq!(
        answers,
        [
            json!({ "outcome": "cancelled" }),
            json!({ "outcome": "cancelled" })
        ]
    );
}

fn a_daemons_end_that_asks_first_opens_its_request_in_a_woken_turn() {
    let run = Run::new("woken-asks", "daemon asks");
    let (turn, outputs) = run.start(AccessMode::Ask, false);
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    assert!(turn.lingers());
    let mut seen = Vec::new();
    let request_id = loop {
        match outputs.recv_timeout(WAIT).expect("agy asks") {
            ProviderOutput::RequestOpened { request_id, .. } => break request_id,
            output => seen.push(output),
        }
    };
    assert!(seen.contains(&ProviderOutput::Woke), "{seen:?}");
    turn.respond(&request_id, &decide(ApprovalDecision::Accept, None));
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.iter()
            .any(|output| matches!(output, ProviderOutput::ContextUsage(_))),
        "{seen:?}"
    );
    assert!(turn.lingers());
    turn.close();
}

fn compact_waits_for_advertised_commands_clears_usage_and_finishes_compaction() {
    let run = Run::new("compact", "compact");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "  /COMPACT keep plan  ".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(
        prompts(&run.received()),
        [json!([{ "type": "text", "text": "/compact keep plan" }]).to_string()]
    );
    assert!(
        seen.contains(&ProviderOutput::ContextUsageCleared),
        "{seen:?}"
    );
    let finished: Vec<_> = seen
        .iter()
        .filter(|output| {
            matches!(
                output,
                ProviderOutput::CompactionFinished {
                    id: None,
                    before_tokens: None,
                    after_tokens: None,
                }
            )
        })
        .collect();
    assert_eq!(finished.len(), 1, "{seen:?}");

    let follow_up = TurnRequest {
        instructions: Some("hoshi instructions".into()),
        ..run.next(AccessMode::FullAccess)
    };
    assert!(turn.continue_with(&follow_up).is_ok());
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert!(sent[1].contains("hoshi instructions"), "{sent:?}");

    let compact_again = TurnRequest {
        prompt: "/compact".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.next(AccessMode::FullAccess)
    };
    assert!(turn.continue_with(&compact_again).is_ok());
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::ContextUsageCleared),
        "{seen:?}"
    );
    assert!(turn.continue_with(&follow_up).is_ok());
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert!(sent[3].contains("hoshi instructions"), "{sent:?}");
    turn.close();

    let run = Run::new("compact-fails", "compact fails");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert!(matches!(outcome, TurnOutcome::Failed { .. }), "{outcome:?}");
    assert!(
        !seen.iter().any(|output| matches!(
            output,
            ProviderOutput::CompactionFinished { .. } | ProviderOutput::ContextUsageCleared
        )),
        "{seen:?}"
    );
    turn.close();
}

fn compact_with_protocol_compaction_update_reports_compaction_once() {
    let run = Run::new("compact-structured", "compact structured");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionStarted { id: None }),
        "{seen:?}"
    );
    let cleared = seen
        .iter()
        .filter(|output| matches!(output, ProviderOutput::ContextUsageCleared))
        .count();
    assert_eq!(cleared, 1, "{seen:?}");
    let finished = seen
        .iter()
        .filter(|output| matches!(output, ProviderOutput::CompactionFinished { id: None, .. }))
        .count();
    assert_eq!(finished, 1, "{seen:?}");
    turn.close();

    let run = Run::new("compact-structured-failed", "compact structured failed");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionFailed {
            id: None,
            error: "nothing to compact".into(),
        }),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|output| matches!(output, ProviderOutput::CompactionFinished { .. })),
        "{seen:?}"
    );
    turn.close();

    let run = Run::new("compact-statusless", "compact statusless");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: None,
            before_tokens: None,
            after_tokens: None,
        }),
        "{seen:?}"
    );
    turn.close();
}

fn compact_fails_without_prompting_when_the_session_does_not_advertise_it() {
    let run = Run::new("no-compact", "no compact");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(prompts(&run.received()).is_empty());
    assert!(
        seen.contains(&ProviderOutput::CompactionUnsupported),
        "{seen:?}"
    );
    assert!(turn.lingers());
    let next = TurnRequest {
        instructions: Some("hoshi instructions".into()),
        ..run.next(AccessMode::FullAccess)
    };
    assert!(turn.continue_with(&next).is_ok());
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("hoshi instructions"), "{sent:?}");
    turn.close();

    let run = Run::new("compact-no-plan", "compact no plan");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, true)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: None,
            before_tokens: None,
            after_tokens: None,
        }),
        "{seen:?}"
    );
    turn.close();
}

fn compact_on_resumed_session_rejects_steer_and_wakes_on_cancel_or_exit() {
    let run = Run::new("compact-resume", "compact resume");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        resume_session_id: Some(SESSION.into()),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        run.received()
            .iter()
            .any(|message| message["method"] == "session/resume"),
        "expected session/resume"
    );
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: None,
            before_tokens: None,
            after_tokens: None,
        }),
        "{seen:?}"
    );
    turn.close();

    let run = Run::new("compact-slow", "compact slow");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    loop {
        match outputs.recv_timeout(WAIT).expect("usage update") {
            ProviderOutput::ContextUsage(_) => break,
            ProviderOutput::TurnCompleted { outcome } => panic!("ended too soon: {outcome:?}"),
            _ => {}
        }
    }
    assert!(!turn.steer("m1", "after compact", &[], true));
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: None,
            before_tokens: None,
            after_tokens: None,
        }),
        "{seen:?}"
    );
    turn.close();

    let run = Run::new("compact-cancel-wait", "normal");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    loop {
        match outputs.recv_timeout(WAIT).expect("session started") {
            ProviderOutput::SessionStarted { .. } => break,
            ProviderOutput::TurnCompleted { outcome } => panic!("ended too soon: {outcome:?}"),
            _ => {}
        }
    }
    let started = std::time::Instant::now();
    turn.interrupt();
    assert_eq!(ended(&outputs).1, TurnOutcome::Interrupted);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited {:?}",
        started.elapsed()
    );
    turn.close();

    let run = Run::new("compact-crash-wait", "compact crash wait");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (_, outcome) = ended(&outputs);
    assert!(
        matches!(
            outcome,
            TurnOutcome::Failed {
                reason: TurnFailure::ProcessExited { ref detail }
            } if detail.contains("died while advertising commands")
        ),
        "{outcome:?}"
    );
    turn.close();
}

fn compact_preserves_instructions_across_restart_handles_late_updates_and_blocks_steer() {
    let run = Run::new("compact-restart", "compact");
    let (sender, outputs) = mpsc::channel();
    let request = TurnRequest {
        prompt: "/compact".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            request,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    turn.close();

    let (sender, outputs) = mpsc::channel();
    let slash_after = TurnRequest {
        prompt: "/review".into(),
        resume_session_id: Some(SESSION.into()),
        instructions: Some("hoshi instructions".into()),
        ..run.request(AccessMode::FullAccess, false)
    };
    let turn = run
        .adapter
        .start_turn(
            slash_after,
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert_eq!(
        sent.last().map(String::as_str),
        Some(
            json!([{ "type": "text", "text": "/review" }])
                .to_string()
                .as_str()
        ),
        "native slash commands must not receive inline instructions: {sent:?}"
    );
    let resumed = TurnRequest {
        prompt: "continue after restart".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.next(AccessMode::FullAccess)
    };
    assert!(turn.continue_with(&resumed).is_ok());
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert!(
        sent.last()
            .is_some_and(|prompt| prompt.contains("hoshi instructions")),
        "ordinary turn after a slash command still gets instructions: {sent:?}"
    );
    turn.close();

    let run = Run::new("compact-in-progress", "compact in progress");
    let (sender, outputs) = mpsc::channel();
    let turn = run
        .adapter
        .start_turn(
            TurnRequest {
                prompt: "/compact".into(),
                ..run.request(AccessMode::FullAccess, false)
            },
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionStarted { id: None }),
        "{seen:?}"
    );
    assert!(
        seen.contains(&ProviderOutput::ContextUsageCleared),
        "{seen:?}"
    );
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: None,
            before_tokens: None,
            after_tokens: None,
        }),
        "{seen:?}"
    );
    turn.close();

    let run = Run::new("compact-late", "compact late");
    let (sender, outputs) = mpsc::channel();
    let turn = run
        .adapter
        .start_turn(
            TurnRequest {
                prompt: "ordinary work".into(),
                instructions: Some("hoshi instructions".into()),
                ..run.request(AccessMode::FullAccess, false)
            },
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        seen.contains(&ProviderOutput::CompactionStarted {
            id: Some("c-late".into()),
        }),
        "{seen:?}"
    );
    assert!(
        seen.contains(&ProviderOutput::ContextUsageCleared),
        "open auto-compaction finalizes on end_turn: {seen:?}"
    );
    assert!(
        seen.contains(&ProviderOutput::CompactionFinished {
            id: Some("c-late".into()),
            before_tokens: None,
            after_tokens: None,
        }),
        "open auto-compaction finalizes on end_turn: {seen:?}"
    );
    let mut late = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match outputs.recv_timeout(Duration::from_millis(50)) {
            Ok(output) => {
                let done = matches!(
                    output,
                    ProviderOutput::CompactionFinished { ref id, .. } if id.as_deref() == Some("c-idle")
                );
                late.push(output);
                if done {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(!late.contains(&ProviderOutput::Woke), "{late:?}");
    assert!(
        !late.contains(&ProviderOutput::CompactionFinished {
            id: Some("c-late".into()),
            before_tokens: None,
            after_tokens: None,
        }),
        "late completed for already-finalized c-late is deduplicated: {late:?}"
    );
    assert!(
        late.contains(&ProviderOutput::ContextUsageCleared),
        "{late:?}"
    );
    assert!(
        late.contains(&ProviderOutput::CompactionFinished {
            id: Some("c-idle".into()),
            before_tokens: None,
            after_tokens: None,
        }),
        "distinct between-turn compaction c-idle is emitted: {late:?}"
    );
    let after_late = TurnRequest {
        prompt: "next turn".into(),
        instructions: Some("hoshi instructions".into()),
        ..run.next(AccessMode::FullAccess)
    };
    assert!(turn.continue_with(&after_late).is_ok());
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    let sent = prompts(&run.received());
    assert!(
        sent.last()
            .is_some_and(|prompt| prompt.contains("hoshi instructions")),
        "instructions resend after auto/between-turn compaction: {sent:?}"
    );
    turn.close();

    let run = Run::new("compact-steer-reject", "compact slow normal");
    let (sender, outputs) = mpsc::channel();
    let turn = run
        .adapter
        .start_turn(
            TurnRequest {
                prompt: "ordinary work".into(),
                ..run.request(AccessMode::FullAccess, false)
            },
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    loop {
        match outputs.recv_timeout(WAIT).expect("usage update") {
            ProviderOutput::ContextUsage(_) => break,
            ProviderOutput::TurnCompleted { outcome } => panic!("ended too soon: {outcome:?}"),
            _ => {}
        }
    }
    assert!(!turn.steer("c1", "/compact", &[], true));
    assert!(!turn.steer("c2", "  /COMPACT keep plan ", &[], true));
    assert_eq!(ended(&outputs).1, TurnOutcome::Completed);
    turn.close();

    let run = Run::new("compact-other-session", "compact other session");
    let (sender, outputs) = mpsc::channel();
    let turn = run
        .adapter
        .start_turn(
            TurnRequest {
                prompt: "ordinary work".into(),
                ..run.request(AccessMode::FullAccess, false)
            },
            Box::new(move |output| {
                let _ = sender.send(output);
            }),
        )
        .unwrap();
    let (seen, outcome) = ended(&outputs);
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(
        !seen.iter().any(|output| matches!(
            output,
            ProviderOutput::ContextUsage(_)
                | ProviderOutput::ContextUsageCleared
                | ProviderOutput::CompactionFinished { .. }
        )),
        "{seen:?}"
    );
    turn.close();
}

/// The stand-in behind a script that fails while a `broken` file is beside it, or only its
/// sessions while a `mute` one is, on a profile signed in with a personal account.
struct Flaky {
    run: Run,
    script: PathBuf,
    adapter: AntigravityAdapter,
}

impl Flaky {
    fn new(name: &str) -> Self {
        let run = Run::new(name, "models");
        let data = run.profile.join("antigravity-acp");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("antigravity-oauth-token"), "token").unwrap();
        let script = run
            .profile
            .join(if cfg!(windows) { "agy.cmd" } else { "agy" });
        let adapter = AntigravityAdapter::new(
            Some(script.to_string_lossy().into_owned()),
            run.profile.clone(),
        );
        let flaky = Self {
            run,
            script,
            adapter,
        };
        flaky.install("first");
        flaky
    }

    fn install(&self, build: &str) {
        let program = std::env::current_exe().unwrap();
        let program = program.display();
        #[cfg(windows)]
        std::fs::write(
            &self.script,
            format!(
                "@rem {build}\r\n@if exist \"%~dp0broken\" exit /b 1\r\n@if exist \"%~dp0mute\" if \"%1\"==\"acp\" exit /b 1\r\n@\"{program}\" %*\r\n"
            ),
        )
        .unwrap();
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let program = program.to_string().replace('\'', r"'\''");
            std::fs::write(
                &self.script,
                format!(
                    "#!/bin/sh\n# {build}\n[ -e \"$(dirname \"$0\")/broken\" ] && exit 1\n[ -e \"$(dirname \"$0\")/mute\" ] && [ \"$1\" = acp ] && exit 1\nexec '{program}' \"$@\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&self.script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn set_broken(&self, broken: bool) {
        let marker = self.run.profile.join("broken");
        if broken {
            std::fs::write(marker, "").unwrap();
        } else {
            std::fs::remove_file(marker).unwrap();
        }
    }

    fn models(&self) -> Vec<String> {
        let models = self.adapter.models().models;
        models.into_iter().map(|model| model.slug).collect()
    }

    fn sessions(&self) -> usize {
        methods(&self.run.received())
            .iter()
            .filter(|method| **method == "session/new")
            .count()
    }
}

fn an_agy_that_answered_once_stays_ready_when_it_fails_to_answer_again() {
    let flaky = Flaky::new("version-kept");
    assert_eq!(flaky.adapter.account_status(), ProviderAccountStatus::Ready);

    flaky.set_broken(true);
    flaky.adapter.forget_version();

    assert_eq!(flaky.adapter.account_status(), ProviderAccountStatus::Ready);
}

fn an_agy_that_doesnt_answer_couldnt_be_checked_and_is_asked_again() {
    let flaky = Flaky::new("version-silent");
    flaky.set_broken(true);
    assert_eq!(
        flaky.adapter.account_status(),
        ProviderAccountStatus::Unknown
    );
    assert!(matches!(
        flaky.adapter.start_sign_in().err(),
        Some(ProviderSignInFailure::SpawnFailed)
    ));
    assert!(flaky.models().is_empty());

    flaky.set_broken(false);
    std::thread::sleep(Duration::from_millis(5_100));
    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(flaky.adapter.account_status(), ProviderAccountStatus::Ready);

    std::fs::remove_file(&flaky.script).unwrap();
    assert_eq!(
        flaky.adapter.account_status(),
        ProviderAccountStatus::NotInstalled
    );
}

fn a_health_check_keeps_the_models_and_opens_no_session() {
    let flaky = Flaky::new("models-kept");
    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(flaky.sessions(), 1);

    flaky.adapter.forget_version();
    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(flaky.sessions(), 1);

    flaky.install("another build");
    flaky.adapter.forget_version();
    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(flaky.sessions(), 2, "another agy may offer others");
}

fn models_that_cant_be_read_again_stay_until_signing_out() {
    let flaky = Flaky::new("models-unread");
    assert_eq!(flaky.models(), ["gemini-test"]);

    flaky.set_broken(true);
    flaky.install("another build");
    flaky.adapter.forget_version();
    assert_eq!(flaky.models(), ["gemini-test"]);

    flaky.set_broken(false);
    let mute = flaky.run.profile.join("mute");
    std::fs::write(&mute, "").unwrap();
    flaky.install("one more, longer build");
    flaky.adapter.forget_version();
    assert_eq!(flaky.adapter.account_status(), ProviderAccountStatus::Ready);
    assert_eq!(flaky.models(), ["gemini-test"]);

    std::fs::remove_file(&mute).unwrap();
    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(
        flaky.sessions(),
        1,
        "a read that just failed isn't repeated"
    );
    flaky.adapter.sign_out().unwrap();
    assert!(flaky.models().is_empty());
}

fn models_asked_for_before_a_sign_in_changed_are_still_read_after_it() {
    let flaky = Flaky::new("models-queued");
    let hold = flaky.run.profile.join("hold");
    std::fs::write(&hold, "").unwrap();

    std::thread::scope(|scope| {
        let first = scope.spawn(|| flaky.models());
        let deadline = std::time::Instant::now() + WAIT;
        while flaky.sessions() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let queued = scope.spawn(|| flaky.models());
        std::thread::sleep(Duration::from_millis(500));
        flaky.adapter.invalidate_models();
        std::fs::remove_file(&hold).unwrap();
        first.join().unwrap();
        assert_eq!(queued.join().unwrap(), ["gemini-test"]);
    });

    assert_eq!(flaky.models(), ["gemini-test"]);
    assert_eq!(flaky.sessions(), 2);
}
