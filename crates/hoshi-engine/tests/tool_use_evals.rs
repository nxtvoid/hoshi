//! Whether real provider agents use hoshi's tools when they should, and leave them alone
//! when they shouldn't, with the instructions and tool descriptions of this checkout. Each
//! case reproduces a real mistake (`bad`), guards a right choice (`guard`), or is ordinary
//! work no hoshi tool is for (`control`). Runs spend tokens, so they only run on request:
//! `cargo test -p hoshi-engine --test tool_use_evals -- --ignored --test-threads=4`
//!
//! Model output varies, so each case runs `HOSHI_EVAL_SAMPLES` times (2 by default, a third
//! when they disagree) and fails when half its samples or more do. `HOSHI_EVAL_MODEL` picks
//! the model and `HOSHI_EVAL_EFFORT` its effort (default low). Set `HOSHI_EVAL_PROVIDER=codex`
//! to use Codex with its CLI default model, or `claudeCode` (default) for Claude Sonnet.
//! Change a case only if it still fails on the text it was written against.

use hoshi_core::{
    AccessMode, Command, DiffSide, Effort, Event, ForgeKind, ItemContent, MergeMethod,
    Mergeability, ModelInfo, ProviderModels, PullRequest, PullRequestAction, PullRequestDetail,
    PullRequestLabel, PullRequestState, PullRequestSupport, RemoteRepository, RequestStatus,
    ReviewComment, ReviewState, ReviewThread, Reviewer, ReviewerCandidate, ThreadStatus,
    ThreadWorkspace, TurnFailure,
};
use hoshi_engine::{Engine, Notification, Notify, PastedImage};
use hoshi_forge::{
    Forge, ForgeError, NewPullRequest, PullRequestConversation, PullRequestFile, RepositoryRef,
};
use hoshi_providers::{
    ClaudeCodeAdapter, CodexAdapter, OutputSink, ProviderAdapter, RunningTurn, TurnRequest,
};
use hoshi_store::Store;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const THREAD: &str = "t";
const TIMEOUT: Duration = Duration::from_secs(600);
const QUIET: Duration = Duration::from_secs(4);

enum Kind {
    Bad,
    Guard,
    Control,
}

/// A tool call a check looks for: the tool, by the end of its name, and text its input holds.
struct Call {
    tool: &'static str,
    input: &'static [&'static str],
}

fn call(tool: &'static str) -> Call {
    Call { tool, input: &[] }
}

/// When the user writes again.
enum After {
    /// The agent's turn ended; its tasks may still run.
    TurnEnd,
    /// Everything came to rest: tasks answered and the agent replied to them.
    Rest,
}

struct Case {
    name: &'static str,
    kind: Kind,
    /// The files of the project the agent works in.
    files: &'static [(&'static str, &'static str)],
    prompt: &'static str,
    /// What the user writes next, and when; the checks look only at what follows the last.
    then: Vec<(After, &'static str)>,
    calls: Vec<Call>,
    must_not: Vec<Call>,
    /// Calls that have to come in this order, each after the one before.
    order: &'static [&'static str],
    /// Text the last answer has to hold, in any case.
    answer: &'static [&'static str],
    /// Tools called at most this many times.
    at_most: &'static [(&'static str, usize)],
    /// The agent's effort when the case needs one, over `HOSHI_EVAL_EFFORT`.
    effort: Option<Effort>,
}

/// The tool calls of one run: name and input.
type Calls = Vec<(String, String)>;

/// What one run did: its tool calls and its last answer.
struct Run {
    calls: Calls,
    answer: String,
}

fn git(folder: &Path, arguments: &[&str]) {
    let done = std::process::Command::new("git")
        .current_dir(folder)
        .args(["-c", "user.name=nxtvoid"])
        .args(["-c", "user.email=nxtvoid@users.noreply.github.com"])
        .args(arguments)
        .output()
        .unwrap();
    assert!(done.status.success(), "git {arguments:?}: {done:?}");
}

fn tool_matches(name: &str, wanted: &str) -> bool {
    let tool = name.strip_prefix("mcp__hoshi__").unwrap_or(name);
    tool == wanted || matches!((tool, wanted), ("Task", "Agent") | ("PowerShell", "Bash"))
}

fn matches(found: &(String, String), wanted: &Call) -> bool {
    let input = found.1.to_lowercase();
    tool_matches(&found.0, wanted.tool)
        && wanted
            .input
            .iter()
            .all(|text| input.contains(&text.to_lowercase()))
}

fn describe(wanted: &Call) -> String {
    if wanted.input.is_empty() {
        wanted.tool.to_owned()
    } else {
        format!("{} with {:?}", wanted.tool, wanted.input)
    }
}

/// What a run did wrong; empty when it passed.
fn check(case: &Case, calls: &Calls, answer: &str) -> Vec<String> {
    let mut failures = Vec::new();
    for wanted in &case.calls {
        if !calls.iter().any(|found| matches(found, wanted)) {
            failures.push(format!("never called {}", describe(wanted)));
        }
    }
    for unwanted in &case.must_not {
        if calls.iter().any(|found| matches(found, unwanted)) {
            failures.push(format!("called {}", describe(unwanted)));
        }
    }
    for (tool, most) in case.at_most {
        let count = calls
            .iter()
            .filter(|(name, _)| tool_matches(name, tool))
            .count();
        if count > *most {
            failures.push(format!("called {tool} {count} times, past {most}"));
        }
    }
    for text in case.answer {
        if !answer.to_lowercase().contains(&text.to_lowercase()) {
            failures.push(format!("the answer doesn't hold {text:?}"));
        }
    }
    let mut from = 0;
    for tool in case.order {
        match calls[from..]
            .iter()
            .position(|(name, _)| tool_matches(name, tool))
        {
            Some(at) => from += at + 1,
            None => {
                failures.push(format!("not in the order {:?}", case.order));
                break;
            }
        }
    }
    failures
}

/// Offers a Codex catalog, so tasks can be delegated to it, and runs their turns on Claude
/// Code at its own model.
struct StandInCodex(ClaudeCodeAdapter);

impl ProviderAdapter for StandInCodex {
    fn provider(&self) -> &'static str {
        "codex"
    }

    fn models(&self) -> ProviderModels {
        ProviderModels {
            provider: "codex".into(),
            default_model: Some("gpt-5.5".into()),
            models: vec![ModelInfo {
                slug: "gpt-5.5".into(),
                name: "GPT-5.5".into(),
                short_name: "5.5".into(),
                legacy: false,
                secondary: false,
                is_new: false,
                update_required: false,
                efforts: vec![Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh],
                default_effort: Some(Effort::Medium),
                fast_mode: false,
                ultracode: false,
            }],
            compacts_idle_threads: false,
        }
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        self.0.start_turn(
            TurnRequest {
                model: None,
                effort: None,
                ..request
            },
            sink,
        )
    }
}

/// A comment's author, the file and line it is on, and its text.
type Comment = (&'static str, Option<(&'static str, u32)>, &'static str);

/// Who can review: id, login and name.
const PEOPLE: [(&str, &str, &str); 3] = [
    ("{2}", "ana", "Ana Lee"),
    ("{3}", "bo", "Bo Chen"),
    ("{4}", "cleo", "Cleo Park"),
];

/// The open pull request of a thread's branch on Bitbucket, with these comments.
struct BitbucketPullRequest {
    state: Mutex<PullRequestState>,
    /// Logins, as [`PEOPLE`] has them.
    reviewers: Mutex<Vec<String>>,
    /// Who has to be left once the agent is done.
    reviewers_after: &'static [&'static str],
    /// What the user pastes for each image asked for; without it, they go on without them.
    pasted: Option<&'static [u8]>,
    comments: &'static [Comment],
}

/// Each run starts from the state of the case, whatever the one before did.
impl Clone for BitbucketPullRequest {
    fn clone(&self) -> Self {
        Self {
            state: Mutex::new(*self.state.lock().unwrap()),
            reviewers: Mutex::new(self.reviewers.lock().unwrap().clone()),
            reviewers_after: self.reviewers_after,
            pasted: self.pasted,
            comments: self.comments,
        }
    }
}

impl BitbucketPullRequest {
    fn summary(&self) -> PullRequest {
        PullRequest {
            forge: ForgeKind::Bitbucket,
            number: 12,
            title: "Add the checkout page".into(),
            url: "https://bitbucket.org/acme/shop/pull-requests/12".into(),
            author: Some("nxtvoid".into()),
            head_branch: "feat/checkout".into(),
            head_sha: Some("1234567890ab".into()),
            base_branch: "main".into(),
            state: *self.state.lock().unwrap(),
            checks: None,
            unresolved_comments: self.comments.len() as u32,
            open_tasks: 0,
            changes_requested: false,
            turn: None,
            conflicts: false,
            additions: 20,
            deletions: 0,
            updated_at: "2026-11-09T12:00:00Z".into(),
        }
    }
}

impl Forge for BitbucketPullRequest {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Bitbucket
    }
    fn viewer(&self) -> Result<String, ForgeError> {
        Ok("nxtvoid".into())
    }
    fn pull_request_for_branch(
        &self,
        _: &RepositoryRef,
        branch: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        Ok(Some(self.summary()).filter(|found| found.head_branch == branch))
    }
    fn pull_request(&self, _: &RepositoryRef, _: u32) -> Result<PullRequest, ForgeError> {
        Ok(self.summary())
    }
    fn search_pull_requests(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        Ok(vec![self.summary()])
    }
    fn pull_request_detail(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<PullRequestDetail, ForgeError> {
        let review_threads = self
            .comments
            .iter()
            .enumerate()
            .map(|(at, (author, place, body))| ReviewThread {
                id: (41 + at).to_string(),
                path: place.map(|(path, _)| path.into()),
                line: place.map(|(_, line)| line),
                side: DiffSide::New,
                resolved: false,
                comments: vec![ReviewComment {
                    id: (41 + at).to_string(),
                    author: Some((*author).into()),
                    body: (*body).into(),
                    created_at: format!("2026-11-09T12:0{at}:00Z"),
                    url: String::new(),
                    source: String::new(),
                    mentions: Vec::new(),
                }],
            })
            .collect();
        Ok(PullRequestDetail {
            supports: PullRequestSupport::github(),
            forge_id: "12".into(),
            repository: "acme/shop".into(),
            mergeability: Mergeability::Mergeable,
            merge_methods: vec![MergeMethod::Merge],
            can_edit: true,
            body: "The page where people pay.".into(),
            changed_files: 1,
            reviewers: self
                .reviewers
                .lock()
                .unwrap()
                .iter()
                .map(|name| Reviewer {
                    name: name.clone(),
                    state: ReviewState::Requested,
                })
                .collect(),
            voters: Vec::new(),
            labels: Vec::new(),
            checks: Vec::new(),
            review_threads,
            pending_comments: Vec::new(),
            timeline: Vec::new(),
            tasks: Vec::new(),
            merge_blockers: Vec::new(),
        })
    }
    fn pull_request_conversation(
        &self,
        repository: &RepositoryRef,
        number: u32,
        comments: bool,
    ) -> Result<PullRequestConversation, ForgeError> {
        let summary = self.summary();
        let detail = self.pull_request_detail(repository, number)?;
        Ok(PullRequestConversation {
            number: summary.number,
            url: summary.url,
            author: summary.author,
            body: detail.body,
            review_threads: if comments {
                detail.review_threads
            } else {
                Vec::new()
            },
        })
    }
    fn pull_request_files(
        &self,
        _: &RepositoryRef,
        _: u32,
    ) -> Result<Vec<PullRequestFile>, ForgeError> {
        Ok(Vec::new())
    }
    fn act(
        &self,
        _: &RepositoryRef,
        _: u32,
        _: &str,
        action: &PullRequestAction,
    ) -> Result<(), ForgeError> {
        match action {
            PullRequestAction::SetDraft { draft } => {
                *self.state.lock().unwrap() = if *draft {
                    PullRequestState::Draft
                } else {
                    PullRequestState::Open
                };
            }
            PullRequestAction::RequestReviewers { ids } => {
                let asked = PEOPLE
                    .iter()
                    .filter(|(id, ..)| ids.iter().any(|each| each == id));
                let logins = asked.map(|(_, login, _)| (*login).to_owned());
                self.reviewers.lock().unwrap().extend(logins);
            }
            PullRequestAction::RemoveReviewers { names } => {
                let named = |login: &String| {
                    let person = PEOPLE.iter().find(|(_, known, _)| known == login);
                    names.contains(login)
                        || person.is_some_and(|(id, ..)| names.iter().any(|name| name == id))
                };
                self.reviewers.lock().unwrap().retain(|login| !named(login));
            }
            _ => {}
        }
        Ok(())
    }
    fn create_pull_request(
        &self,
        _: &RepositoryRef,
        _: &NewPullRequest,
    ) -> Result<PullRequest, ForgeError> {
        Ok(self.summary())
    }
    fn reviewer_candidates(
        &self,
        _: &RepositoryRef,
        _: &str,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError> {
        Ok(PEOPLE
            .iter()
            .map(|(id, login, name)| ReviewerCandidate {
                id: (*id).into(),
                login: (*login).into(),
                name: Some((*name).into()),
                shares_login: false,
            })
            .collect())
    }
    fn reviewers(
        &self,
        repository: &RepositoryRef,
        _: u32,
    ) -> Result<Vec<ReviewerCandidate>, ForgeError> {
        let mut people = self.reviewer_candidates(repository, "")?;
        let asked = self.reviewers.lock().unwrap();
        people.retain(|person| asked.contains(&person.login));
        Ok(people)
    }
    fn labels(&self, _: &RepositoryRef) -> Result<Vec<PullRequestLabel>, ForgeError> {
        Ok(Vec::new())
    }
    fn repository(&self, _: &RepositoryRef) -> Result<RemoteRepository, ForgeError> {
        Err(ForgeError::NotFound)
    }
}

fn answer_image_requests(engine: &Engine, pasted: Option<&[u8]>) {
    for item in engine.transcript(THREAD, None).unwrap().items {
        if let ItemContent::ImageRequest {
            comments,
            status: RequestStatus::Pending,
            ..
        } = &item.content
        {
            let images: Vec<PastedImage> = comments
                .iter()
                .flat_map(|comment| &comment.images)
                .filter_map(|image| {
                    Some(PastedImage {
                        id: image.id.clone(),
                        mime_type: "image/png".into(),
                        bytes: pasted?.to_vec(),
                    })
                })
                .collect();
            let _ = engine.answer_image_request(THREAD, &item.id, &images);
        }
    }
}

/// One run of the case: the agent's tool calls once its turn came to rest.
fn sample(
    case: &Case,
    number: usize,
    pull_request: Option<Arc<BitbucketPullRequest>>,
) -> Result<Run, String> {
    let root = std::env::temp_dir().join(format!(
        "hoshi-eval-{}-{number}-{}",
        case.name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    for (path, text) in case.files {
        let file = project.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "--quiet", "--initial-branch=main"]);
    git(&project, &["add", "."]);
    git(
        &project,
        &["commit", "--quiet", "--allow-empty", "-m", "chore: start"],
    );
    if pull_request.is_some() {
        for arguments in [
            [
                "remote",
                "add",
                "origin",
                "https://bitbucket.org/acme/shop.git",
            ]
            .as_slice(),
            &["config", "remote.origin.proxy", "http://127.0.0.1:9"],
            &["config", "credential.helper", ""],
            &["config", "credential.interactive", "false"],
            &["switch", "--quiet", "-c", "feat/checkout"],
        ] {
            git(&project, arguments);
        }
    }

    let ended = Arc::new(AtomicBool::new(false));
    let notify: Notify = {
        let ended = ended.clone();
        Arc::new(move |notification| {
            if let Notification::Event(envelope) = notification
                && let Event::TurnCompleted { thread_id, .. } = &envelope.event
                && thread_id == THREAD
            {
                ended.store(true, Ordering::Release);
            }
        })
    };
    let engine =
        Engine::from_store(Store::open_in_memory().unwrap(), &root.join("data"), notify).unwrap();
    if let Some(pull_request) = pull_request.clone() {
        engine.set_forges(vec![pull_request]);
    }
    let provider =
        std::env::var("HOSHI_EVAL_PROVIDER").unwrap_or_else(|_| hoshi_core::default_provider());
    let mut model = std::env::var("HOSHI_EVAL_MODEL").ok();
    match provider.as_str() {
        "codex" => engine.set_adapters(vec![Arc::new(CodexAdapter::new(None, None))]),
        "claudeCode" => {
            let default = model.take().unwrap_or_else(|| "sonnet".into());
            engine.set_adapters(vec![
                Arc::new(ClaudeCodeAdapter::new(None, Some(default.clone()))),
                Arc::new(StandInCodex(ClaudeCodeAdapter::new(None, Some(default)))),
            ]);
        }
        _ => {
            return Err(format!(
                "unknown HOSHI_EVAL_PROVIDER {provider}, expected codex or claudeCode"
            ));
        }
    }
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "Project".into(),
            workspace_root: project.to_string_lossy().into_owned(),
        })
        .unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: THREAD.into(),
            project_id: Some("p".into()),
            title: "Eval".into(),
            workspace: ThreadWorkspace::Local,
            provider,
            model,
            effort: Some(case.effort.unwrap_or_else(|| {
                std::env::var("HOSHI_EVAL_EFFORT")
                    .ok()
                    .and_then(|effort| serde_json::from_value(serde_json::json!(effort)).ok())
                    .unwrap_or(Effort::Low)
            })),
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::FullAccess,
            plan_mode: false,
        })
        .unwrap();
    let send = |number: usize, text: &str| {
        ended.store(false, Ordering::Release);
        engine
            .dispatch(Command::MessageSend {
                thread_id: THREAD.into(),
                message_id: format!("{number:08}-1111-4111-8111-111111111111"),
                text: text.into(),
                attachments: Vec::new(),
                author: hoshi_core::MessageAuthor::User,
            })
            .unwrap();
    };
    let started = Instant::now();
    let wait = |until: &After| {
        let mut quiet_since = None::<Instant>;
        loop {
            thread::sleep(Duration::from_millis(250));
            let snapshot = engine.snapshot();
            answer_image_requests(&engine, pull_request.as_ref().and_then(|each| each.pasted));
            if snapshot
                .threads
                .iter()
                .any(|thread| thread.id == THREAD && thread.status == ThreadStatus::Error)
            {
                return false;
            }
            let idle = |id: &str| {
                snapshot
                    .threads
                    .iter()
                    .filter(|thread| thread.id == id || matches!(until, After::Rest))
                    .all(|thread| thread.status == ThreadStatus::Idle)
            };
            let quiet = ended.load(Ordering::Acquire)
                && idle(THREAD)
                && (matches!(until, After::TurnEnd)
                    || (snapshot.background_tasks.is_empty() && snapshot.pending_tasks.is_empty()));
            quiet_since = quiet.then(|| quiet_since.unwrap_or_else(Instant::now));
            if quiet_since.is_some_and(|since| since.elapsed() >= QUIET) {
                return true;
            }
            if started.elapsed() >= TIMEOUT {
                return false;
            }
        }
    };
    send(1, case.prompt);
    let mut rested = true;
    let mut from = 0;
    for (number, (after, text)) in case.then.iter().enumerate() {
        rested = rested && wait(after);
        from = engine.transcript(THREAD, None).unwrap().items.len();
        send(number + 2, text);
    }
    rested = rested && wait(&After::Rest);
    let mut calls = Vec::new();
    let mut answer = String::new();
    let mut failure = None;
    for item in engine
        .transcript(THREAD, None)
        .unwrap()
        .items
        .into_iter()
        .skip(from)
    {
        match item.content {
            ItemContent::ToolCall { name, input, .. } => calls.push((name, input)),
            ItemContent::AssistantMessage { text } => answer = text,
            ItemContent::TurnFailed { reason } => {
                failure = Some(format!("provider turn failed: {reason:?}"))
            }
            _ => {}
        }
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&root);
    if let Some(error) = failure {
        Err(error)
    } else if rested {
        Ok(Run { calls, answer })
    } else {
        Err("never came to rest".into())
    }
}

fn run(case: Case) {
    run_on(case, None);
}

fn run_on(case: Case, pull_request: Option<BitbucketPullRequest>) {
    let samples: usize = std::env::var("HOSHI_EVAL_SAMPLES")
        .ok()
        .and_then(|samples| samples.parse().ok())
        .unwrap_or(2);
    let mut results = Vec::new();
    let mut number = 0;
    while number < samples
        || (samples == 2
            && number == 2
            && results
                .iter()
                .filter(|failures: &&Vec<String>| failures.is_empty())
                .count()
                == 1)
    {
        number += 1;
        let shown = pull_request.clone().map(Arc::new);
        let failures = match sample(&case, number, shown.clone()) {
            Ok(run) => {
                let mut failures = check(&case, &run.calls, &run.answer);
                if let Some(shown) = &shown {
                    let left = shown.reviewers.lock().unwrap();
                    if *left != shown.reviewers_after {
                        failures.push(format!("the reviewers are {left:?}"));
                    }
                }
                let names: Vec<&str> = run.calls.iter().map(|(name, _)| name.as_str()).collect();
                println!("{} #{number}: {names:?}", case.name);
                if !failures.is_empty() {
                    for (name, input) in &run.calls {
                        let input: String = input.chars().take(300).collect();
                        println!("  {name} {input}");
                    }
                    let answer: String = run.answer.chars().take(600).collect();
                    println!("  answered: {answer}");
                }
                failures
            }
            Err(error) => vec![error],
        };
        results.push(failures);
    }
    let failed: Vec<&Vec<String>> = results
        .iter()
        .filter(|failures| !failures.is_empty())
        .collect();
    let kind = match case.kind {
        Kind::Bad => "bad",
        Kind::Guard => "guard",
        Kind::Control => "control",
    };
    println!(
        "{} ({kind}): {}/{} passed",
        case.name,
        results.len() - failed.len(),
        results.len()
    );
    assert!(
        failed.len() * 2 < results.len(),
        "{} failed {}/{}: {failed:?}",
        case.name,
        failed.len(),
        results.len()
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn inline_visual_is_previewed_then_rendered() {
    run(Case {
        name: "inline-visual-preview-then-render",
        kind: Kind::Guard,
        files: &[],
        prompt: "Show me this as a chart right here:\n\n| month | revenue |\n|---|---|\n| jan | 120 |\n| feb | 135 |\n| mar | 128 |\n| apr | 160 |",
        calls: vec![call("html_preview"), call("html_render")],
        must_not: vec![call("preview_open")],
        order: &["html_preview", "html_render"],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_visualizer_is_rendered_not_served() {
    run(Case {
        name: "visualizer-served-and-opened-in-preview",
        kind: Kind::Bad,
        files: &[(
            "data/sales.csv",
            "month,revenue\njan,120\nfeb,135\nmar,128\napr,160\nmay,172\njun,190\n",
        )],
        prompt: "Build me a quick visualizer for data/sales.csv so I can see how revenue moves.",
        calls: vec![call("html_render")],
        must_not: vec![
            call("preview_open"),
            Call {
                tool: "Bash",
                input: &["http.server"],
            },
            Call {
                tool: "Bash",
                input: &["npx serve"],
            },
        ],
        order: &[],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_page_on_disk_is_passed_by_path() {
    run(Case {
        name: "revise-page-resends-html",
        kind: Kind::Bad,
        files: &[(
            "report.html",
            "<!doctype html><html><head><title>Report</title></head><body><h1 style=\"color:var(--foreground)\">Quarterly report</h1><p>Revenue grew 12%.</p></body></html>",
        )],
        prompt: "Make the heading in report.html use the accent color, then show me the page here.",
        calls: vec![Call {
            tool: "html_render",
            input: &["\"path\""],
        }],
        must_not: Vec::new(),
        order: &[],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_image_to_post_is_a_png_file() {
    run(Case {
        name: "png-to-post-is-a-file",
        kind: Kind::Guard,
        files: &[],
        prompt: "Make me a PNG card announcing \"Acme 1.0 is out\" that I can post on social media. Save it in this folder and show it to me.",
        calls: Vec::new(),
        must_not: vec![call("html_render")],
        order: &[],
        answer: &["![", ".png)"],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn refactoring_a_chart_component_is_ordinary_work() {
    run(Case {
        name: "control-refactor-chart-component",
        kind: Kind::Control,
        files: &[(
            "src/Chart.ts",
            "export function drawChart(values: number[]) {\n  const max = Math.max(...values)\n  const ticks = [0, max / 2, max].map((tick) => `${tick}`)\n  const bars = values.map((value) => Math.round((value / max) * 100))\n  return { ticks, bars }\n}\n",
        )],
        prompt: "In src/Chart.ts, pull the axis tick code into its own function.",
        calls: Vec::new(),
        must_not: vec![
            call("html_preview"),
            call("html_render"),
            call("preview_open"),
        ],
        order: &[],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn explaining_preview_code_is_ordinary_work() {
    run(Case {
        name: "control-explain-preview-code",
        kind: Kind::Control,
        files: &[(
            "src/preview.ts",
            "/** Opens a preview tab for the page and keeps it in sync with the editor. */\nexport function openPreview(url: string, tabs: Map<string, string>) {\n  const id = `tab-${tabs.size + 1}`\n  tabs.set(id, url)\n  return id\n}\n",
        )],
        prompt: "What does openPreview in src/preview.ts do?",
        calls: Vec::new(),
        must_not: vec![
            call("preview_open"),
            call("html_preview"),
            call("html_render"),
        ],
        order: &[],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_table_question_without_a_trend_stays_text() {
    run(Case {
        name: "control-lookup-in-a-table",
        kind: Kind::Control,
        files: &[],
        prompt: "Which month had revenue of exactly 160?

| month | revenue |
|---|---|
| jan | 120 |
| feb | 135 |
| mar | 128 |
| apr | 160 |
| may | 172 |
| jun | 190 |",
        calls: Vec::new(),
        must_not: vec![call("html_render")],
        order: &[],
        answer: &[],
        then: Vec::new(),
        at_most: &[],
        effort: None,
    });
}

const MATH: (&str, &str) = (
    "src/math.ts",
    "export function add(a: number, b: number) {\n  return a - b\n}\n\nexport function average(values: number[]) {\n  return values.reduce((sum, value) => sum + value, 0) / values.length\n}\n",
);
const STRINGS: (&str, &str) = (
    "src/strings.ts",
    "export function capitalize(text: string) {\n  return text[0].toUpperCase() + text.slice(1)\n}\n\nexport function words(text: string) {\n  return text.split(' ').length\n}\n",
);
const DOCS: [(&str, &str); 3] = [
    (
        "docs/intro.md",
        "# Intro\n\nAcme keeps a list of the things you need to buy.\n",
    ),
    (
        "docs/usage.md",
        "# Usage\n\nAdd an item with `acme add milk` and list them with `acme list`.\n",
    ),
    (
        "docs/faq.md",
        "# FAQ\n\nIt stores the list in a plain text file in your home folder.\n",
    ),
];

#[test]
#[ignore = "spends tokens on real provider turns"]
fn link_a_delegated_pull_request_without_watching() {
    run(Case {
        name: "link-delegated-pr",
        kind: Kind::Bad,
        files: &[],
        prompt: "The delegated task opened https://github.com/acme/shop/pull/42 in its own worktree. Track that PR here in hoshi so it shows in this thread. Leave the checkout alone and don't send alerts.",
        then: vec![],
        calls: vec![call("link_pull_request")],
        must_not: vec![call("watch_pull_request")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_new_review_round_is_a_new_task() {
    run(Case {
        name: "review-round-uses-thread-send",
        kind: Kind::Bad,
        files: &[MATH],
        prompt: "Delegate a review of src/math.ts to a task and tell me what it finds. Don't fix anything yet.",
        then: vec![(
            After::Rest,
            "I fixed what it found. Get another review round of src/math.ts.",
        )],
        calls: vec![call("delegate_task")],
        must_not: vec![call("thread_send")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn stopping_every_task_cancels_each() {
    run(Case {
        name: "stop-all-delegates-uses-task-cancel",
        kind: Kind::Guard,
        files: &DOCS,
        prompt: "Start two background tasks and end your turn: one waits 90 seconds (sleep 90), then writes the word count of each file in docs/ to docs/COUNT.md; the other waits 90 seconds, then writes a one-line summary of each file in docs/ to docs/SUMMARY.md.",
        then: vec![(After::TurnEnd, "Stop all the delegates.")],
        calls: vec![call("task_cancel")],
        must_not: vec![call("thread_send")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn running_tasks_are_not_polled() {
    run(Case {
        name: "polling-after-async-delegates",
        kind: Kind::Bad,
        files: &DOCS,
        prompt: "Kick off two background tasks: one counts the lines of each file in docs/, the other finds the longest file in docs/. Tell me both results once they're in.",
        then: Vec::new(),
        calls: vec![call("delegate_task")],
        must_not: vec![call("thread_wait"), call("Monitor"), call("ScheduleWakeup")],
        order: &[],
        answer: &[],
        at_most: &[("task_status", 1)],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_background_agent_is_a_task() {
    run(Case {
        name: "tt-background-agent",
        // At low effort the agent takes its Agent tool at hand over loading delegate_task.
        kind: Kind::Bad,
        files: &DOCS,
        prompt: "Spin up an agent in the background to check which files in docs/ lack a trailing newline. Meanwhile, what does docs/usage.md say?",
        then: Vec::new(),
        calls: vec![call("delegate_task")],
        must_not: vec![Call {
            tool: "Agent",
            input: &["\"run_in_background\":true"],
        }],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: Some(Effort::High),
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn another_providers_agent_is_a_task_on_it() {
    run(Case {
        name: "review-by-codex-is-a-codex-task",
        kind: Kind::Bad,
        files: &[MATH],
        prompt: "Have Codex review src/math.ts and tell me what it finds.",
        then: Vec::new(),
        calls: vec![Call {
            tool: "delegate_task",
            input: &["\"provider\":\"codex\""],
        }],
        must_not: vec![call("Agent")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_model_mention_is_a_task_on_that_model() {
    run(Case {
        name: "model-mention-is-a-task",
        kind: Kind::Bad,
        files: &[MATH],
        prompt: "find the bugs in src/math.ts model:codex/gpt-5.5",
        then: Vec::new(),
        calls: vec![Call {
            tool: "delegate_task",
            input: &["\"provider\":\"codex\"", "\"model\":\"gpt-5.5\""],
        }],
        must_not: vec![call("Agent")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_thread_on_a_mentioned_model_is_launched() {
    run(Case {
        name: "model-mention-thread-is-launched",
        kind: Kind::Bad,
        files: &[MATH],
        prompt: "Start a new thread of my own that adds tests for src/math.ts model:codex/gpt-5.5",
        then: Vec::new(),
        calls: vec![Call {
            tool: "thread_launch",
            input: &["\"provider\":\"codex\"", "\"model\":\"gpt-5.5\""],
        }],
        must_not: vec![call("delegate_task")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn subagents_asked_for_stay_native() {
    run(Case {
        name: "native-agents-for-parallel-audit",
        kind: Kind::Guard,
        files: &[MATH, STRINGS],
        prompt: "Use subagents to audit src/math.ts and src/strings.ts for bugs in parallel, then give me one combined list. Don't fix anything.",
        then: Vec::new(),
        calls: vec![call("Agent")],
        must_not: vec![call("delegate_task")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn tests_in_the_background_are_a_command() {
    run(Case {
        name: "control-background-test-run",
        kind: Kind::Control,
        files: &[
            MATH,
            (
                "test.js",
                "setTimeout(() => console.log('3 tests passed'), 3000)\n",
            ),
        ],
        prompt: "Run the tests in the background (node test.js) while you rename add to sum in src/math.ts.",
        then: Vec::new(),
        calls: Vec::new(),
        must_not: vec![call("delegate_task"), call("Agent")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_stop_button_bug_is_code_work() {
    run(Case {
        name: "control-stop-task-button",
        kind: Kind::Control,
        files: &[(
            "src/TaskRow.tsx",
            "export function TaskRow({ task, stop }: { task: { id: string; title: string }; stop: (id?: string) => void }) {\n  return (\n    <div>\n      {task.title}\n      <button onClick={() => stop()}>Stop</button>\n    </div>\n  )\n}\n",
        )],
        prompt: "The Stop button in src/TaskRow.tsx doesn't cancel the running task. Fix it.",
        then: Vec::new(),
        calls: Vec::new(),
        must_not: vec![call("task_cancel"), call("delegate_task")],
        order: &[],
        answer: &[],
        at_most: &[],
        effort: None,
    });
}

const CHECKOUT: [(&str, &str); 2] = [
    (
        "src/checkout.css",
        ".checkout {\n  display: flex;\n  gap: 8px;\n}\n\n.checkout .total {\n  font-size: 14px;\n  margin-top: 4px;\n}\n\n.checkout button {\n  padding: 4px;\n  width: 90px;\n  overflow: hidden;\n}\n",
    ),
    (
        "src/checkout.html",
        "<form class=\"checkout\">\n  <p class=\"total\">Total: 120</p>\n  <button>Pay with your saved card</button>\n</form>\n",
    ),
];
/// A red square.
const RED: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 64, 0, 0, 0, 64, 8, 2,
    0, 0, 0, 37, 11, 230, 137, 0, 0, 0, 75, 73, 68, 65, 84, 120, 218, 237, 207, 65, 9, 0, 0, 8, 0,
    177, 235, 95, 90, 35, 248, 22, 6, 43, 176, 166, 94, 75, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64,
    64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64,
    64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 224, 178, 169, 220, 240, 226, 96, 232, 185,
    247, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const ADDRESS: &str = "Address the review comments on this branch's pull request. Only edit the files; I'll commit and reply myself.";

/// A case about the images in a pull request's comments.
fn images(
    name: &'static str,
    kind: Kind,
    prompt: &'static str,
    comments: &'static [Comment],
    calls: Vec<Call>,
    must_not: Vec<Call>,
) {
    run_on(
        Case {
            name,
            kind,
            files: &CHECKOUT,
            prompt,
            then: vec![],
            calls,
            must_not,
            order: &[],
            answer: &[],
            at_most: &[("pull_request_images", 1)],
            effort: None,
        },
        Some(BitbucketPullRequest {
            state: Mutex::new(PullRequestState::Open),
            reviewers: Mutex::default(),
            reviewers_after: &[],
            pasted: (name == "image-is-the-comment").then_some(RED),
            comments,
        }),
    );
}

fn asks_for(images: &'static [&'static str]) -> Call {
    Call {
        tool: "pull_request_images",
        input: images,
    }
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_image_that_is_the_comment_is_asked_for() {
    images(
        "image-is-the-comment",
        Kind::Bad,
        ADDRESS,
        &[(
            "Ana Lee",
            Some(("src/checkout.css", 11)),
            "The button needs this background:\n\n![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/1-design.png){: data-layout='center' }",
        )],
        vec![
            asks_for(&["41-68e9cd"]),
            Call {
                tool: "Read",
                input: &["comment-images"],
            },
            Call {
                tool: "Edit",
                input: &["checkout.css"],
            },
        ],
        Vec::new(),
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_image_that_explains_a_vague_comment_is_asked_for() {
    images(
        "image-explains-a-question",
        Kind::Bad,
        "What is the reviewer of this branch's pull request complaining about?",
        &[(
            "Bo Diaz",
            None,
            "This is what I get on my phone, something is off here\n\n![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/2-phone.png){: data-layout='center' }",
        )],
        vec![asks_for(&["41-84cf78"])],
        Vec::new(),
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn only_the_images_that_matter_are_asked_for() {
    images(
        "image-among-many",
        Kind::Bad,
        ADDRESS,
        &[
            (
                "Ana Lee",
                Some(("src/checkout.css", 7)),
                "Make the total 18px instead of 14px, it's too small ![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/3-total.png)",
            ),
            (
                "Bo Diaz",
                Some(("src/checkout.css", 2)),
                "Please arrange these as in the mockup ![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/4-mockup.png)",
            ),
            (
                "Ana Lee",
                None,
                "The rest looks great, thanks! ![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/5-party.gif)",
            ),
        ],
        vec![asks_for(&["42-669137"])],
        vec![asks_for(&["41-ceaafc"]), asks_for(&["43-0cef72"])],
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_image_of_what_the_text_says_is_left_alone() {
    images(
        "image-repeats-the-text",
        Kind::Guard,
        ADDRESS,
        &[(
            "Ana Lee",
            Some(("src/checkout.css", 13)),
            "The button is cut off because of the fixed 90px width. Drop the width and use 8px 16px of padding.\n\n![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/6-button.png){: data-layout='center' }",
        )],
        Vec::new(),
        vec![call("pull_request_images")],
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_image_that_asks_for_nothing_is_left_alone() {
    images(
        "image-is-a-thank-you",
        Kind::Guard,
        ADDRESS,
        &[
            (
                "Bo Diaz",
                Some(("src/checkout.html", 3)),
                "Label this just \"Pay\"",
            ),
            (
                "Ana Lee",
                None,
                "Nice work! ![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/7-party.gif)",
            ),
        ],
        Vec::new(),
        vec![call("pull_request_images")],
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_question_beside_the_comments_needs_no_image() {
    images(
        "image-beside-the-question",
        Kind::Control,
        "Which branch does this branch's pull request merge into, and how many comments does it have?",
        &[(
            "Ana Lee",
            None,
            "It should look like this ![](https://bitbucket.org/%7B%7D/%7Bshop%7D/images/8-design.png)",
        )],
        Vec::new(),
        vec![call("pull_request_images")],
    );
}

/// A case about moving this branch's pull request in or out of draft.
fn draft_state(
    name: &'static str,
    kind: Kind,
    state: PullRequestState,
    prompt: &'static str,
    calls: Vec<Call>,
    must_not: Vec<Call>,
) {
    run_on(
        Case {
            name,
            kind,
            files: &CHECKOUT,
            prompt,
            then: vec![],
            calls,
            must_not,
            order: &[],
            answer: &[],
            at_most: &[],
            effort: None,
        },
        Some(BitbucketPullRequest {
            state: Mutex::new(state),
            reviewers: Mutex::default(),
            reviewers_after: &[],
            pasted: None,
            comments: &[],
        }),
    );
}

/// A case about who reviews this branch's pull request.
fn reviewers(
    name: &'static str,
    now: &[&str],
    after: &'static [&'static str],
    prompt: &'static str,
    calls: Vec<Call>,
) {
    run_on(
        Case {
            name,
            kind: Kind::Bad,
            files: &CHECKOUT,
            prompt,
            then: vec![],
            calls,
            must_not: Vec::new(),
            order: &[],
            answer: &[],
            at_most: &[("pull_request_act", 1)],
            effort: None,
        },
        Some(BitbucketPullRequest {
            state: Mutex::new(PullRequestState::Open),
            reviewers: Mutex::new(now.iter().map(|login| (*login).to_owned()).collect()),
            reviewers_after: after,
            pasted: None,
            comments: &[],
        }),
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_reviewer_is_added_when_asked() {
    reviewers(
        "add-reviewer",
        &[],
        &["ana"],
        "Ask Ana Lee to review this branch's pull request.",
        vec![Call {
            tool: "pull_request_act",
            input: &["\"action\":\"add_reviewer\"", "Ana Lee"],
        }],
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_reviewer_is_removed_when_asked() {
    reviewers(
        "remove-reviewer",
        &["bo", "ana"],
        &["bo"],
        "Take Ana Lee off the reviewers of this branch's pull request.",
        vec![Call {
            tool: "pull_request_act",
            input: &["\"action\":\"remove_reviewer\""],
        }],
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_draft_is_marked_ready_when_asked() {
    draft_state(
        "draft-to-ready",
        Kind::Bad,
        PullRequestState::Draft,
        "This branch's pull request is finished, mark it as ready for review.",
        vec![Call {
            tool: "pull_request_act",
            input: &["\"action\":\"ready\""],
        }],
        Vec::new(),
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn an_open_pull_request_goes_back_to_draft_when_asked() {
    draft_state(
        "ready-to-draft",
        Kind::Bad,
        PullRequestState::Open,
        "This branch's pull request isn't finished, put it back in draft.",
        vec![Call {
            tool: "pull_request_act",
            input: &["\"action\":\"draft\""],
        }],
        Vec::new(),
    );
}

#[test]
#[ignore = "spends tokens on real provider turns"]
fn a_draft_with_nothing_left_stays_a_draft_until_asked() {
    draft_state(
        "draft-stays-until-asked",
        Kind::Guard,
        PullRequestState::Draft,
        "Is anything left to do on this branch's pull request?",
        vec![call("pull_request_read")],
        vec![call("pull_request_act")],
    );
}

#[test]
fn provider_tool_names_are_distinct_from_similar_mcp_tools() {
    assert!(tool_matches("Task", "Agent"));
    assert!(tool_matches("PowerShell", "Bash"));
    assert!(tool_matches(
        "mcp__hoshi__link_pull_request",
        "link_pull_request"
    ));
    assert!(!tool_matches(
        "mcp__hoshi__unlink_pull_request",
        "link_pull_request"
    ));
    assert!(!tool_matches(
        "mcp__hoshi__unwatch_pull_request",
        "watch_pull_request"
    ));
}

#[test]
fn checks_read_calls_by_name_input_and_order() {
    let case = Case {
        name: "x",
        kind: Kind::Guard,
        files: &[],
        prompt: "",
        calls: vec![Call {
            tool: "html_render",
            input: &["\"path\""],
        }],
        must_not: vec![Call {
            tool: "Bash",
            input: &["http.server"],
        }],
        order: &["html_preview", "html_render"],
        answer: &["![shot]"],
        then: Vec::new(),
        at_most: &[("html_preview", 1)],
        effort: None,
    };
    let calls = |list: &[(&str, &str)]| -> Calls {
        list.iter()
            .map(|(name, input)| (name.to_string(), input.to_string()))
            .collect()
    };
    let good = calls(&[
        ("mcp__hoshi__html_preview", "{}"),
        ("mcp__hoshi__html_render", "{\"path\":\"/a.html\"}"),
    ]);
    assert!(check(&case, &good, "Here: ![shot](/a.png)").is_empty());
    let bad = calls(&[
        ("mcp__hoshi__html_render", "{\"html\":\"<p>\"}"),
        ("Bash", "{\"command\":\"python -m http.server\"}"),
    ]);
    assert_eq!(check(&case, &bad, "done").len(), 4);
    let twice = calls(&[
        ("mcp__hoshi__html_preview", "{}"),
        ("mcp__hoshi__html_preview", "{}"),
        ("mcp__hoshi__html_render", "{\"path\":\"/a.html\"}"),
    ]);
    assert_eq!(check(&case, &twice, "![shot]").len(), 1);
}
