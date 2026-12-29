//! Google Antigravity, driven over the Agent Client Protocol (`agy acp`) in a profile of
//! hoshi's own. A turn starts a process with a new session, or the thread's earlier one
//! resumed, and ends it once the turn completes.

mod catalog;
mod children;
mod daemons;
mod edits;
mod install;
mod login;
mod loopback;
mod outcome;
mod profile;
mod protocol;
mod questions;
mod scratch;
mod turn;
mod usage;
mod user_config;

pub use install::AntigravityInstall;

use crate::agent_processes::{self, Identity};
use crate::jsonrpc::{Connection, Incoming, RpcError};
use crate::process::kill_tree;
use crate::updater::{UpdateFailure, Updater, find_program};
use crate::version::{Version, parse_version};
use crate::{
    CommitMessage, CommitMessageRequest, GeneratedTitle, Installation, OutputSink, PendingSignIn,
    ProviderAdapter, PullRequestText, PullRequestTextRequest, RunningTurn, TitleRequest,
    TurnRequest, titles, writing,
};
use hoshi_core::{
    AntigravitySignInMethod, ProcessMisfit, ProviderAccountStatus, ProviderCopy, ProviderModels,
    ProviderSignInFailure, ProviderUpdateFailure, SlashCommand, TurnFailure, UsageLimits,
};
use profile::{Access, Profile};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use turn::Turn;

pub(crate) const PROVIDER: &str = "antigravity";

/// The first release that serves editors other than Google's own.
const MIN_VERSION: Version = (1, 5, 1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const RESUME_TIMEOUT: Duration = Duration::from_secs(120);
const SETTING_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancelled turn may take to stop before its process is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const TITLE_TIMEOUT: Duration = Duration::from_secs(90);
const WRITING_TIMEOUT: Duration = Duration::from_secs(180);
/// How often the files of the subagents at work are read.
const CHILDREN_POLL: Duration = Duration::from_millis(500);
const STDERR_TAIL_BYTES: usize = 2_000;
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// `agy usage` unpacks the whole CLI each time it runs, so its limits are read sparingly.
const USAGE_LIMITS_FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const VERSION_OUTPUT_LIMIT: u64 = 64 * 1024;

/// Reads the API key hoshi keeps for the sign-in methods that use one.
pub type ApiKeySource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct AntigravityAdapter {
    /// Empty means `agy` on the PATH.
    binary_path: Option<String>,
    profile: Profile,
    /// The program that serves hoshi's MCP server over stdio, which is how `agy` reaches it.
    mcp_bridge: Option<PathBuf>,
    /// The program `agy` runs as its browser while it signs in, as [`crate::sign_in_link`].
    browser: Option<PathBuf>,
    /// hoshi's own install of `agy`, used when the settings name none.
    install: Option<AntigravityInstall>,
    api_key: Option<ApiKeySource>,
    models: Mutex<Option<ProviderModels>>,
    /// Held while a session is opened to read the models, so only one is.
    probing: Mutex<()>,
    /// `None` until asked; then the executable it was read from, and `None` for a CLI that
    /// can't be run.
    version: Mutex<Option<(Option<Executable>, Option<Version>)>>,
    /// Sessions that need inline instructions on their next non-compacting prompt (fresh
    /// sessions that started with `/compact`, or sessions that compacted), preserved across
    /// process restarts.
    sessions_needing_instructions: Arc<Mutex<HashSet<String>>>,
}

/// An executable as it is on disk: replaced, it is another.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Executable {
    path: PathBuf,
    /// The file's own id on its volume, which a file moved or written in its place doesn't
    /// keep.
    file: Option<(u64, u64)>,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl Executable {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_owned(),
            file: file_id(path, &metadata),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

#[cfg(unix)]
fn file_id(_: &Path, metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path, _: &std::fs::Metadata) -> Option<(u64, u64)> {
    let file = std::fs::File::open(path).ok()?;
    let information = winapi_util::file::information(&file).ok()?;
    Some((information.volume_serial_number(), information.file_index()))
}

impl AntigravityAdapter {
    /// `profile_dir` is the folder hoshi keeps Antigravity's sign-in and conversations in.
    pub fn new(binary_path: Option<String>, profile_dir: PathBuf) -> Self {
        Self {
            binary_path: binary_path.as_deref().and_then(expand_home),
            profile: Profile::new(profile_dir),
            mcp_bridge: None,
            browser: None,
            install: None,
            api_key: None,
            models: Mutex::default(),
            probing: Mutex::default(),
            version: Mutex::default(),
            sessions_needing_instructions: Arc::default(),
        }
    }

    /// Gives the agent hoshi's tools through `program`, run as [`crate::mcp_bridge`].
    pub fn with_mcp_bridge(mut self, program: PathBuf) -> Self {
        self.mcp_bridge = Some(program);
        self
    }

    /// Signs in with Google through `program`, run as [`crate::sign_in_link`], so no page
    /// opens by itself.
    pub fn with_browser(mut self, program: PathBuf) -> Self {
        self.browser = Some(program);
        self
    }

    /// Reaches Gemini through `method`, billing `gcp_project` in `gcp_location` when the
    /// method uses a project.
    pub fn with_sign_in(
        mut self,
        method: AntigravitySignInMethod,
        gcp_project: Option<String>,
        gcp_location: Option<String>,
    ) -> Self {
        self.profile = self.profile.with_access(Access {
            method,
            gcp_project,
            gcp_location,
        });
        self
    }

    /// Where the API key of the methods that use one is read from, each time `agy` starts.
    pub fn with_api_key(mut self, source: ApiKeySource) -> Self {
        self.api_key = Some(source);
        self
    }

    /// Installs and updates `agy` into `install` when the settings name no `agy` of their own.
    pub fn with_install(mut self, install: AntigravityInstall) -> Self {
        self.install = Some(install);
        self
    }

    /// The `agy` the settings name, else hoshi's install, else the one on the `PATH`.
    fn binary(&self) -> Option<PathBuf> {
        if let Some(path) = &self.binary_path {
            return find_program(path, true);
        }
        self.managed_binary().or_else(|| find_program("agy", true))
    }

    fn managed_binary(&self) -> Option<PathBuf> {
        self.install.as_ref()?.binary()
    }

    /// The saved key, when the method reads one.
    fn api_key(&self) -> Option<String> {
        if !self.profile.access().method.uses_api_key() {
            return None;
        }
        let key = (self.api_key.as_ref()?)()?;
        let key = key.trim();
        (!key.is_empty()).then(|| key.to_owned())
    }

    /// Whether `agy` has what its sign-in method needs: a Google sign-in, a key, or a project.
    fn ready(&self) -> bool {
        let access = self.profile.access();
        match access.method {
            AntigravitySignInMethod::GoogleAccount => self.profile.signed_in(),
            AntigravitySignInMethod::GeminiEnterprise => {
                self.profile.signed_in() && access.gcp().is_some()
            }
            AntigravitySignInMethod::GeminiApiKey => self.api_key().is_some(),
            AntigravitySignInMethod::AgentPlatform => {
                access.gcp().is_some() || self.api_key().is_some()
            }
        }
    }

    /// `agy acp` on hoshi's profile, with the key the method reads.
    fn command(&self, binary: &Path) -> Command {
        self.profile.command(binary, self.api_key().as_deref(), &[])
    }

    fn version(&self, binary: Option<&Path>) -> Option<Version> {
        let executable = binary.and_then(Executable::of);
        let mut cached = lock(&self.version);
        if let Some((read_from, version)) = cached.as_ref()
            && *read_from == executable
        {
            return *version;
        }
        let version = binary
            .and_then(|binary| version_output(binary, VERSION_TIMEOUT))
            .and_then(|output| parse_version(output.trim()));
        *cached = Some((executable, version));
        version
    }

    /// The CLI to run, when it answers with a version recent enough to serve hoshi.
    fn runnable(&self) -> Result<PathBuf, TurnFailure> {
        let binary = self.binary().ok_or_else(|| TurnFailure::SpawnFailed {
            detail: "agy was not found".into(),
        })?;
        match self.version(Some(&binary)) {
            Some(version) if version < MIN_VERSION => Err(TurnFailure::SpawnFailed {
                detail: format!(
                    "agy {}.{}.{} is too old; hoshi needs {}.{}.{} or later",
                    version.0, version.1, version.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                ),
            }),
            Some(_) => Ok(binary),
            None => Err(TurnFailure::SpawnFailed {
                detail: "agy didn't say its version".into(),
            }),
        }
    }
}

impl ProviderAdapter for AntigravityAdapter {
    fn provider(&self) -> &'static str {
        PROVIDER
    }

    fn models(&self) -> ProviderModels {
        if let Some(models) = lock(&self.models).clone() {
            return models;
        }
        let _probing = lock(&self.probing);
        if let Some(models) = lock(&self.models).clone() {
            return models;
        }
        let models = self
            .ready()
            .then(|| self.probe())
            .flatten()
            .map(|(session, levels)| catalog::catalog(&session, &levels))
            .unwrap_or_else(|| ProviderModels {
                provider: PROVIDER.into(),
                ..ProviderModels::default()
            });
        if !models.models.is_empty() {
            *lock(&self.models) = Some(models.clone());
        }
        models
    }

    fn installation(&self) -> Option<Installation> {
        let installed = self
            .version(self.binary().as_deref())
            .map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"));
        let updater = self
            .install
            .clone()
            .filter(|_| self.binary_path.is_none() && AntigravityInstall::supported())
            .map(Updater::ManagedAntigravity);
        let latest = AntigravityInstall::supported()
            .then(install::latest_version)
            .flatten();
        let copy = updater.as_ref().and(installed.as_ref()).map(|_| {
            if self.managed_binary().is_some() {
                ProviderCopy::Hoshi
            } else {
                ProviderCopy::Path
            }
        });
        Some(Installation {
            installed,
            latest,
            updater,
            copy,
        })
    }

    fn remove_installation(&self) -> Result<(), UpdateFailure> {
        let install = self
            .install
            .as_ref()
            .filter(|_| self.binary_path.is_none())
            .ok_or_else(|| crate::release::failure(ProviderUpdateFailure::Unsupported))?;
        let removed = install.remove();
        self.forget_version();
        removed
    }

    fn reports_usage_limits(&self) -> bool {
        self.profile.access().method.uses_google_sign_in()
    }

    fn usage_limits(&self) -> Option<UsageLimits> {
        if !self.reports_usage_limits() {
            return None;
        }
        if !self.profile.signed_in() {
            self.profile.forget_usage_sign_in();
            return None;
        }
        let binary = self.runnable().ok()?;
        if self
            .version(Some(&binary))
            .is_some_and(|version| version < usage::MIN_VERSION)
        {
            return None;
        }
        usage::read(self.profile.usage_command(&binary)?)
    }

    fn usage_limits_fresh_for(&self) -> Duration {
        USAGE_LIMITS_FRESH_FOR
    }

    /// A personal account signs in with `agy acp --login`, which shows a code to paste back;
    /// Gemini Enterprise through ACP `authenticate`, on a page `agy` serves.
    fn start_sign_in(&self) -> Result<Box<dyn PendingSignIn>, ProviderSignInFailure> {
        let access = self.profile.access();
        let unready = match access.method {
            AntigravitySignInMethod::GoogleAccount => false,
            AntigravitySignInMethod::GeminiEnterprise => access.gcp().is_none(),
            _ => true,
        };
        if unready {
            return Err(ProviderSignInFailure::Rejected { detail: None });
        }
        let binary = self
            .runnable()
            .map_err(|_| ProviderSignInFailure::NotInstalled)?;
        self.profile
            .prepare()
            .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
        *lock(&self.models) = None;
        let command = self.command(&binary);
        Ok(match access.method {
            AntigravitySignInMethod::GeminiEnterprise => Box::new(loopback::start(
                command,
                self.browser.as_deref(),
                self.profile.clone(),
                access.id(),
            )?),
            _ => Box::new(login::start(command)?),
        })
    }

    fn sign_out(&self) -> Result<(), ProviderSignInFailure> {
        let binary = self
            .runnable()
            .map_err(|_| ProviderSignInFailure::NotInstalled)?;
        self.profile
            .prepare()
            .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
        login::sign_out(self.command(&binary))?;
        self.profile.forget_sign_in();
        self.profile.forget_usage_sign_in();
        *lock(&self.models) = None;
        Ok(())
    }

    fn forget_version(&self) {
        *lock(&self.version) = None;
        *lock(&self.models) = None;
    }

    fn account_status(&self) -> ProviderAccountStatus {
        if self.runnable().is_err() {
            return ProviderAccountStatus::NotInstalled;
        }
        if self.ready() {
            ProviderAccountStatus::Ready
        } else {
            ProviderAccountStatus::SignedOut
        }
    }

    fn slash_commands(&self, cwd: &Path) -> Option<Vec<SlashCommand>> {
        if !self.ready() {
            return None;
        }
        self.commands(cwd)
    }

    fn generate_title(&self, request: &TitleRequest) -> Option<GeneratedTitle> {
        if !self.ready() {
            return None;
        }
        let output = self.write(
            &titles::prompt(request),
            request.model.as_deref(),
            TITLE_TIMEOUT,
        )?;
        titles::parse(&titles::structured(&output)?)
    }

    fn write_commit_message(&self, request: &CommitMessageRequest) -> Option<CommitMessage> {
        if !self.ready() {
            return None;
        }
        let output = self.write(&writing::commit_prompt(request), None, WRITING_TIMEOUT)?;
        writing::parse_commit(&titles::structured(&output)?)
    }

    fn write_pull_request(&self, request: &PullRequestTextRequest) -> Option<PullRequestText> {
        if !self.ready() {
            return None;
        }
        let output = self.write(
            &writing::pull_request_prompt(request),
            None,
            WRITING_TIMEOUT,
        )?;
        writing::parse_pull_request(&titles::structured(&output)?)
    }

    fn start_turn(
        &self,
        request: TurnRequest,
        sink: OutputSink,
    ) -> Result<Box<dyn RunningTurn>, TurnFailure> {
        let binary = self.runnable()?;
        self.profile
            .prepare()
            .map_err(|error| TurnFailure::SpawnFailed {
                detail: error.to_string(),
            })?;
        let request = request.with_inline_handoff();
        let mut command =
            self.profile
                .command(&binary, self.api_key().as_deref(), &request.environment);
        command.current_dir(&request.cwd);
        let mut agent = Agent::spawn(command)?;
        let stderr = agent.stderr();
        let mcp_servers: Vec<Value> = request
            .mcp
            .as_ref()
            .zip(self.mcp_bridge.as_deref())
            .map(|(server, program)| crate::mcp_bridge::stdio_server(program, server))
            .into_iter()
            .collect();
        let turn = Arc::new(Turn::new(
            sink,
            &request,
            mcp_servers,
            self.profile.clone(),
            self.sessions_needing_instructions.clone(),
        ));
        let (reader, ended) = (turn.clone(), turn.clone());
        let connection = agent.connect(
            move |incoming| reader.receive(incoming),
            move || ended.process_ended(stderr.join().unwrap_or_default()),
        );
        turn.attach(connection.clone());
        let agent = Arc::new(agent);
        let (closed, process) = (connection.clone(), agent.clone());
        turn.on_shutdown(Box::new(move || {
            closed.close();
            process.kill();
        }));
        watch_children(turn.clone());
        let running = turn.clone();
        thread::spawn(move || {
            let outcome = running.run(&connection, &request);
            running.end(outcome);
        });
        Ok(Box::new(AntigravityTurn { turn, agent }))
    }
}

/// Reports what the subagents of the process's turns do, for as long as it runs.
fn watch_children(turn: Arc<Turn>) {
    thread::spawn(move || {
        while !turn.has_exited() {
            thread::sleep(CHILDREN_POLL);
            turn.poll_children();
        }
    });
}

/// What `agy --version` at `binary` prints, when it answers within `timeout`.
fn version_output(binary: &Path, timeout: Duration) -> Option<String> {
    let mut command = Command::new(binary);
    crate::updater::with_search_path(&mut command);
    command
        .arg("--version")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    crate::process::hide_console(&mut command);
    crate::process::output_within(command, timeout, VERSION_OUTPUT_LIMIT)
}

/// What hoshi tells `agy` it is and can do: nothing on the files or terminals of its own.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            "elicitation": { "form": {} },
            "session": { "compaction": {} },
        },
        "clientInfo": { "name": "hoshi", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// Why `agy` turned a request down, as hoshi tells the user.
fn failure(error: &RpcError) -> TurnFailure {
    let detail = error.detail();
    let upper = detail.to_ascii_uppercase();
    if error.code == -32000
        || upper.contains("AUTHENTICATION REQUIRED")
        || upper.contains("NO BROWSER IS AVAILABLE HERE")
    {
        return TurnFailure::AuthenticationFailed { detail };
    }
    if ["RESOURCE_EXHAUSTED", "QUOTA_EXHAUSTED", "429"]
        .iter()
        .any(|marker| upper.contains(marker))
    {
        return TurnFailure::UsageLimited {
            detail,
            resets_at: None,
        };
    }
    if ["UNAVAILABLE", "OVERLOADED", "503"]
        .iter()
        .any(|marker| upper.contains(marker))
    {
        return TurnFailure::Overloaded { detail };
    }
    TurnFailure::ProviderError { detail }
}

/// A running `agy acp`.
struct Agent {
    child: Arc<Mutex<Child>>,
    pid: u32,
    /// `None` when it couldn't be read as the process started.
    identity: Option<Identity>,
    exited: Arc<AtomicBool>,
    noted: Option<agent_processes::Noted>,
    stderr: Option<std::process::ChildStderr>,
    pipes: Option<(std::process::ChildStdin, std::process::ChildStdout)>,
}

impl Agent {
    fn spawn(mut command: Command) -> Result<Self, TurnFailure> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| TurnFailure::SpawnFailed {
            detail: error.to_string(),
        })?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let noted = agent_processes::Noted::new(child.id());
        Ok(Self {
            pid: child.id(),
            identity: noted.identity(),
            noted: Some(noted),
            stderr: child.stderr.take(),
            child: Arc::new(Mutex::new(child)),
            exited: Arc::default(),
            pipes,
        })
    }

    fn stderr(&mut self) -> thread::JoinHandle<String> {
        crate::jsonrpc::stderr_tail(self.stderr.take(), STDERR_TAIL_BYTES)
    }

    fn connect(
        &mut self,
        incoming: impl FnMut(Incoming) + Send + 'static,
        ended: impl FnOnce() + Send + 'static,
    ) -> Connection {
        self.connect_with_lines(incoming, |_| {}, ended)
    }

    /// [`Agent::connect`], handing `other` each line of stdout that is not JSON.
    fn connect_with_lines(
        &mut self,
        incoming: impl FnMut(Incoming) + Send + 'static,
        other: impl FnMut(&str) + Send + 'static,
        ended: impl FnOnce() + Send + 'static,
    ) -> Connection {
        if let Some(mut stderr) = self.stderr.take() {
            thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
        }
        let (stdin, stdout) = self.pipes.take().expect("connected once");
        let (child, exited) = (self.child.clone(), self.exited.clone());
        let noted = self.noted.take();
        Connection::start_with_lines(stdin, stdout, incoming, other, move || {
            let _ = lock(&child).wait();
            if let Some(identity) = noted.as_ref().and_then(agent_processes::Noted::identity) {
                agent_processes::end_left_behind(identity);
            }
            drop(noted);
            exited.store(true, Ordering::SeqCst);
            ended();
        })
    }

    /// Ends the process and everything it started.
    fn kill(&self) {
        if self.exited.load(Ordering::SeqCst) {
            return;
        }
        if !self.identity.is_some_and(agent_processes::end) {
            kill_tree(self.pid, &self.child);
        }
    }

    /// Waits up to `timeout` for the process to be gone; whether it is.
    fn wait_exit(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !self.exited.load(Ordering::SeqCst) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
        true
    }
}

struct AntigravityTurn {
    turn: Arc<Turn>,
    agent: Arc<Agent>,
}

impl RunningTurn for AntigravityTurn {
    fn interrupt(&self) {
        if self.turn.is_finished() || self.turn.stop_woken() {
            return;
        }
        let stopped = self.turn.turn_number();
        self.turn.cancel();
        let (turn, agent) = (self.turn.clone(), self.agent.clone());
        thread::spawn(move || {
            thread::sleep(CANCEL_GRACE);
            if !turn.is_finished() && turn.turn_number() == stopped {
                agent.kill();
            }
        });
    }

    fn prepare_answer_attachments(
        &self,
        request_id: &str,
        answers: &mut [String],
        groups: &[Vec<crate::TurnAttachment>],
    ) -> bool {
        self.turn.prepare_answers(request_id, answers, groups)
    }

    fn respond_with_attachments(
        &self,
        request_id: &str,
        _message_id: &str,
        prompt: &str,
        answers: Vec<String>,
        groups: Vec<Vec<crate::TurnAttachment>>,
    ) -> bool {
        if !self
            .turn
            .steer(prompt, &groups.into_iter().flatten().collect::<Vec<_>>())
        {
            return false;
        }
        self.turn.respond(
            request_id,
            &hoshi_core::RequestResponse::Answers { answers },
        );
        true
    }

    fn respond(&self, request_id: &str, response: &hoshi_core::RequestResponse) {
        self.turn.respond(request_id, response);
    }

    fn steer(
        &self,
        _message_id: &str,
        prompt: &str,
        attachments: &[crate::TurnAttachment],
        _at_once: bool,
    ) -> bool {
        self.turn.steer(prompt, attachments)
    }

    fn lingers(&self) -> bool {
        self.turn.lingers() && !self.agent.exited.load(Ordering::SeqCst)
    }

    fn awaits_work(&self) -> bool {
        self.turn.awaits_work()
    }

    /// `agy` can't stop one of its daemons alone, and they live as long as it does: the
    /// process ends, and the thread's next turn resumes its session in another.
    fn stop_background_task(&self, task_id: &str) {
        if self.turn.runs_daemon(task_id) {
            self.close();
        }
    }

    fn continue_with(&self, request: &TurnRequest) -> Result<(), ProcessMisfit> {
        if self.agent.exited.load(Ordering::SeqCst) {
            return Err(ProcessMisfit::Ended);
        }
        let request = request.clone().with_inline_handoff();
        let connection = self.turn.next(&request)?;
        let turn = self.turn.clone();
        thread::spawn(move || {
            let outcome = turn.run_next(&connection, &request);
            turn.end(outcome);
        });
        Ok(())
    }

    fn close(&self) {
        self.turn.cancel();
        self.turn.shut_down();
        self.agent.kill();
    }

    fn gone(&self) -> bool {
        self.agent.exited.load(Ordering::SeqCst)
    }
}

impl Drop for AntigravityTurn {
    fn drop(&mut self) {
        self.close();
    }
}

/// A path the settings name, with a leading `~` as the user's home, which no shell expanded.
fn expand_home(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let rest = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\"))
        .or_else(|| (path == "~").then_some(""));
    Some(match (rest, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_owned(),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: i64, message: &str) -> RpcError {
        RpcError {
            code,
            message: message.into(),
            data: Value::Null,
        }
    }

    #[test]
    fn an_agent_whose_errors_nobody_reads_still_ends() {
        let _noting = crate::agent_processes::tests::noting();
        #[cfg(windows)]
        let command = {
            let mut command = Command::new("cmd");
            std::os::windows::process::CommandExt::raw_arg(
                &mut command,
                format!(
                    "/C for /L %i in (1,1,3000) do @echo {} 1>&2",
                    "x".repeat(80)
                ),
            );
            command
        };
        #[cfg(not(windows))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", "head -c 300000 /dev/zero >&2"]);
            command
        };
        let mut agent = Agent::spawn(command).unwrap();
        let _connection = agent.connect(|_| {}, || {});
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let ended = loop {
            if matches!(lock(&agent.child).try_wait(), Ok(Some(_))) {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(50));
        };
        agent.kill();
        assert!(ended);
    }

    #[test]
    fn a_refused_request_tells_why() {
        assert!(matches!(
            failure(&error(-32000, "Authentication required")),
            TurnFailure::AuthenticationFailed { .. }
        ));
        assert!(matches!(
            failure(&error(-32603, "Error 429, Message: RESOURCE_EXHAUSTED")),
            TurnFailure::UsageLimited { .. }
        ));
        assert!(matches!(
            failure(&error(-32603, "UNAVAILABLE (code 503): try later")),
            TurnFailure::Overloaded { .. }
        ));
        assert!(matches!(
            failure(&error(-32603, "SUBSCRIPTION_REQUIRED")),
            TurnFailure::ProviderError { .. }
        ));
    }

    #[test]
    fn a_turn_let_go_without_closing_ends_its_agy() {
        let _noting = crate::agent_processes::tests::noting();
        let dir = std::env::temp_dir().join(format!("hoshi-agy-drop-{}", uuid::Uuid::new_v4()));
        let mut command = crate::agent_processes::tests::long_running();
        crate::process::hide_console(&mut command);
        let mut agent = Agent::spawn(command).unwrap();
        let _connection = agent.connect(|_| {}, || {});
        let agent = Arc::new(agent);
        let request = TurnRequest {
            cwd: dir.to_string_lossy().into_owned(),
            prompt: "hi".into(),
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
            access_mode: hoshi_core::AccessMode::default(),
            plan_mode: false,
            mcp: None,
            instructions: None,
            subagent_effort: hoshi_core::SubagentEffort::default(),
            environment: Vec::new(),
            prompt_suggestions: Default::default(),
        };
        let turn = Arc::new(Turn::new(
            Box::new(|_| {}),
            &request,
            Vec::new(),
            Profile::new(dir),
            Arc::default(),
        ));

        drop(AntigravityTurn {
            turn,
            agent: agent.clone(),
        });

        assert!(agent.wait_exit(Duration::from_secs(10)));
    }

    #[test]
    fn an_agy_replaced_in_place_is_asked_its_version_again() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-version-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join(if cfg!(windows) { "agy.cmd" } else { "agy" });
        let written = dir.join("written");
        let built =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let install = |version: &str| {
            #[cfg(windows)]
            std::fs::write(
                &written,
                format!(
                    "@echo {version}
"
                ),
            )
            .unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(
                    &written,
                    format!(
                        "#!/bin/sh
echo {version}
"
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::fs::File::options()
                .write(true)
                .open(&written)
                .and_then(|file| file.set_modified(built))
                .unwrap();
            std::fs::rename(&written, &binary).unwrap();
        };
        install("1.5.21");
        let adapter = AntigravityAdapter::new(
            Some(binary.to_string_lossy().into_owned()),
            dir.join("profile"),
        );
        assert_eq!(adapter.runnable().ok(), Some(binary.clone()));

        let before = Executable::of(&binary).unwrap();

        install("1.4.99");

        let after = Executable::of(&binary).unwrap();
        assert_eq!((after.len, after.modified), (before.len, before.modified));
        assert!(adapter.runnable().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_settings_path_under_the_user_folder_is_expanded() {
        let home = std::env::home_dir().unwrap();
        let expanded = |path: &str| expand_home(path).map(PathBuf::from);

        assert_eq!(expanded(" ~/bin/agy "), Some(home.join("bin").join("agy")));
        assert_eq!(expanded("~"), Some(home));
        assert_eq!(expanded("  "), None);
        assert_eq!(expanded(" /opt/agy "), Some(PathBuf::from("/opt/agy")));
    }

    #[test]
    fn hoshi_reads_no_file_and_runs_no_terminal_for_the_agent() {
        let params = initialize_params();
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(params["clientInfo"]["name"], "hoshi");
    }
}
