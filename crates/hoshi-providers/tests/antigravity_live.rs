//! Runs the real Antigravity CLI (`agy`) on a profile already signed in with Google, named by
//! `HOSHI_ANTIGRAVITY_PROFILE`: `cargo test -p hoshi-providers --test antigravity_live --
//! --ignored --nocapture --test-threads=1`. Spends requests.

use hoshi_core::{AccessMode, ProviderAccountStatus, ProviderOutput, SubagentEffort, TurnOutcome};
use hoshi_providers::{AntigravityAdapter, ProviderAdapter, TurnRequest};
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
    }
}

/// Everything the turn reported, up to its end; permissions are declined.
fn run(adapter: &AntigravityAdapter, request: TurnRequest) -> Vec<ProviderOutput> {
    let (sender, receiver) = mpsc::channel();
    let turn = adapter
        .start_turn(
            request,
            Box::new(move |output| sender.send(output).unwrap()),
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
