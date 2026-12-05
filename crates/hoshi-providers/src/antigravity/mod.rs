//! Google Antigravity, driven over the Agent Client Protocol (`agy acp`) in a profile of
//! hoshi's own. A turn starts a process with a new session, or the thread's earlier one
//! resumed, and ends it once the turn completes.

mod catalog;
mod children;
mod daemons;
mod edits;
mod install;
mod login;
mod outcome;
mod profile;
mod protocol;
mod questions;
mod scratch;
mod turn;
mod usage;
mod user_config;

pub use install::AntigravityInstall;
pub use login::AntigravitySignIn;

use crate::agent_processes::{self, Identity};
use crate::jsonrpc::{Connection, Incoming, RpcError};
use crate::process::kill_tree;
use crate::updater::{UpdateFailure, Updater, find_program};
use crate::version::{Version, parse_version};
use crate::{
    CommitMessage, CommitMessageRequest, GeneratedTitle, Installation, OutputSink, ProviderAdapter,
    PullRequestText, PullRequestTextRequest, RunningTurn, TitleRequest, TurnRequest, titles,
    writing,
};
use hoshi_core::{
    AntigravitySignInMethod, ProviderAccountStatus, ProviderCopy, ProviderModels,
    ProviderSignInFailure, ProviderUpdateFailure, SlashCommand, TurnFailure, UsageLimits,
};
use profile::{Access, Profile};
use serde_json::{Value, json};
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

/// Reads the API key hoshi keeps for the sign-in methods that use one.
pub type ApiKeySource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct AntigravityAdapter {
    /// Empty means `agy` on the PATH.
    binary_path: Option<String>,
    profile: Profile,
    /// The program that serves hoshi's MCP server over stdio, which is how `agy` reaches it.
    mcp_bridge: Option<PathBuf>,
    /// hoshi's own install of `agy`, used when the settings name none.
    install: Option<AntigravityInstall>,
    api_key: Option<ApiKeySource>,
    models: Mutex<Option<ProviderModels>>,
    /// `None` until asked; then `Some(None)` when the CLI can't be run.
    version: Mutex<Option<Option<Version>>>,
}

impl AntigravityAdapter {
    /// `profile_dir` is the folder hoshi keeps Antigravity's sign-in and conversations in.
    pub fn new(binary_path: Option<String>, profile_dir: PathBuf) -> Self {
        Self {
            binary_path: binary_path.filter(|path| !path.trim().is_empty()),
            profile: Profile::new(profile_dir),
            mcp_bridge: None,
            install: None,
            api_key: None,
            models: Mutex::default(),
            version: Mutex::default(),
        }
    }

    /// Gives the agent hoshi's tools through `program`, run as [`crate::mcp_bridge`].
    pub fn with_mcp_bridge(mut self, program: PathBuf) -> Self {
        self.mcp_bridge = Some(program);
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

    fn version(&self) -> Option<Version> {
        let mut version = lock(&self.version);
        *version.get_or_insert_with(|| {
            let mut command = Command::new(self.binary()?);
            command
                .arg("--version")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            crate::process::hide_console(&mut command);
            let output = command.output().ok()?;
            parse_version(String::from_utf8_lossy(&output.stdout).trim())
        })
    }

    /// The CLI to run, when it is recent enough to serve hoshi.
    fn runnable(&self) -> Result<PathBuf, TurnFailure> {
        let binary = self.binary().ok_or_else(|| TurnFailure::SpawnFailed {
            detail: "agy was not found".into(),
        })?;
        match self.version() {
            Some(version) if version < MIN_VERSION => Err(TurnFailure::SpawnFailed {
                detail: format!(
                    "agy {}.{}.{} is too old; hoshi needs {}.{}.{} or later",
                    version.0, version.1, version.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
                ),
            }),
            _ => Ok(binary),
        }
    }

    /// Starts signing in with Google; the user then opens [`AntigravitySignIn::url`] and
    /// gives back the code the page shows.
    pub fn start_sign_in(&self) -> Result<AntigravitySignIn, ProviderSignInFailure> {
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
        let sign_in = login::start(self.command(&binary))?;
        *lock(&self.models) = None;
        Ok(sign_in)
    }

    /// Signs the profile out of Google.
    pub fn sign_out(&self) -> Result<(), ProviderSignInFailure> {
        let binary = self
            .runnable()
            .map_err(|_| ProviderSignInFailure::NotInstalled)?;
        self.profile
            .prepare()
            .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
        login::sign_out(self.command(&binary))?;
        self.profile.forget_usage_sign_in();
        *lock(&self.models) = None;
        Ok(())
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
        let empty = ProviderModels {
            provider: PROVIDER.into(),
            ..ProviderModels::default()
        };
        if !self.ready() {
            return empty;
        }
        let Some(session) = self.probe() else {
            return empty;
        };
        let models = catalog::catalog(&session);
        *lock(&self.models) = Some(models.clone());
        models
    }

    fn installation(&self) -> Option<Installation> {
        let installed = self
            .version()
            .map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"));
        let updater = self
            .install
            .clone()
            .filter(|_| self.binary_path.is_none() && AntigravityInstall::supported())
            .map(Updater::ManagedAntigravity);
        let latest = updater.as_ref().and_then(|_| install::latest_version());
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
        if !self.reports_usage_limits() || !self.profile.signed_in() {
            return None;
        }
        let binary = self.runnable().ok()?;
        if self
            .version()
            .is_some_and(|version| version < usage::MIN_VERSION)
        {
            return None;
        }
        usage::read(self.profile.usage_command(&binary)?)
    }

    fn forget_version(&self) {
        *lock(&self.version) = None;
        *lock(&self.models) = None;
    }

    fn account_status(&self) -> ProviderAccountStatus {
        if self.version().is_none() {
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
        let turn = Arc::new(Turn::new(sink, &request, mcp_servers, self.profile.clone()));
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

/// What hoshi tells `agy` it is and can do: nothing on the files or terminals of its own.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            "elicitation": { "form": {} },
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
        if let Some(mut stderr) = self.stderr.take() {
            thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
        }
        let (stdin, stdout) = self.pipes.take().expect("connected once");
        let (child, exited) = (self.child.clone(), self.exited.clone());
        let noted = self.noted.take();
        Connection::start(stdin, stdout, incoming, move || {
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

    fn continue_with(&self, request: &TurnRequest) -> bool {
        let request = request.clone().with_inline_handoff();
        let Some(connection) = self.turn.next(&request) else {
            return false;
        };
        let turn = self.turn.clone();
        thread::spawn(move || {
            let outcome = turn.run_next(&connection, &request);
            turn.end(outcome);
        });
        true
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
        let command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            #[cfg(windows)]
            std::os::windows::process::CommandExt::raw_arg(
                &mut command,
                format!(
                    "/C for /L %i in (1,1,3000) do @echo {} 1>&2",
                    "x".repeat(80)
                ),
            );
            command
        } else {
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
    fn hoshi_reads_no_file_and_runs_no_terminal_for_the_agent() {
        let params = initialize_params();
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(params["clientInfo"]["name"], "hoshi");
    }
}
