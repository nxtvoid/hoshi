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
use std::sync::{Arc, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};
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
/// How long an `agy` that never said its version may take to.
const FIRST_VERSION_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an `agy` that didn't answer isn't asked again.
const VERSION_RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long a failed read of the models isn't tried again.
const MODELS_RETRY_AFTER: Duration = Duration::from_secs(30);
/// How long the models last read stand.
const MODELS_FRESH_FOR: Duration = Duration::from_secs(30 * 60);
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
    models: Mutex<KeptModels>,
    /// Held while a session is opened to read the models, so only one is.
    probing: Mutex<()>,
    /// `None` until asked.
    version: Mutex<Option<ReadVersion>>,
    /// Held while `agy` is asked its version, so only one is.
    asking_version: Mutex<()>,
    /// Sessions that need inline instructions on their next non-compacting prompt (fresh
    /// sessions that started with `/compact`, or sessions that compacted), preserved across
    /// process restarts.
    sessions_needing_instructions: Arc<Mutex<HashSet<String>>>,
}

/// What an executable last said its version is.
struct ReadVersion {
    executable: Option<Executable>,
    /// `None` when it said none hoshi can read, or never answered.
    version: Option<Version>,
    /// When to ask it again; `None` while what it said stands.
    ask_at: Option<Instant>,
}

#[derive(Default)]
struct KeptModels {
    /// Counts the times they were let go, so a read from before one isn't kept.
    generation: u64,
    read: Option<ReadModels>,
    /// The executable that failed to list them, and when.
    failed: Option<(Option<Executable>, Instant)>,
}

/// The models a session offered, and the executable that ran it.
struct ReadModels {
    models: ProviderModels,
    executable: Option<Executable>,
    at: Instant,
}

/// Why `agy` can't run.
enum Unrunnable {
    Missing,
    Unsupported(Version),
    Unreadable,
    /// It is there, but didn't answer this time.
    Silent,
}

impl From<Unrunnable> for TurnFailure {
    fn from(reason: Unrunnable) -> Self {
        let detail = match reason {
            Unrunnable::Missing => "agy was not found".into(),
            Unrunnable::Unsupported(version) => format!(
                "agy {}.{}.{} is too old; hoshi needs {}.{}.{} or later",
                version.0, version.1, version.2, MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
            ),
            Unrunnable::Unreadable => "agy didn't say its version".into(),
            Unrunnable::Silent => "agy didn't answer when asked its version".into(),
        };
        TurnFailure::SpawnFailed { detail }
    }
}

impl From<Unrunnable> for ProviderSignInFailure {
    fn from(reason: Unrunnable) -> Self {
        match reason {
            Unrunnable::Silent => Self::SpawnFailed,
            _ => Self::NotInstalled,
        }
    }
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

fn no_models() -> ProviderModels {
    ProviderModels {
        provider: PROVIDER.into(),
        ..ProviderModels::default()
    }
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
            asking_version: Mutex::default(),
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
        self.read_version(binary?).ok()
    }

    /// The version of `binary`. hoshi's own install already ran to be checked, so it isn't run
    /// again. Any other that fails to answer keeps the version it last said until the file
    /// changes.
    fn read_version(&self, binary: &Path) -> Result<Version, Unrunnable> {
        if let Some(version) = self.installed_version(binary) {
            return Ok(version);
        }
        let executable = Executable::of(binary);
        if let Some(settled) = self.settled_version(executable.as_ref()) {
            return settled;
        }
        let last = self.last_version(executable.as_ref());
        let _asking = match (self.asking_version.try_lock(), last) {
            (Ok(asking), _) => asking,
            (Err(TryLockError::Poisoned(poisoned)), _) => poisoned.into_inner(),
            (Err(TryLockError::WouldBlock), Some(last)) => return Ok(last),
            (Err(TryLockError::WouldBlock), None) => lock(&self.asking_version),
        };
        if let Some(settled) = self.settled_version(executable.as_ref()) {
            return settled;
        }
        let last = self.last_version(executable.as_ref());
        let timeout = if last.is_some() {
            VERSION_TIMEOUT
        } else {
            FIRST_VERSION_TIMEOUT
        };
        let output = version_output(binary, timeout).unwrap_or_default();
        let version = parse_version(output.trim()).or(last);
        let silent = version.is_none() && output.trim().is_empty();
        *lock(&self.version) = Some(ReadVersion {
            executable,
            version,
            ask_at: silent.then(|| Instant::now() + VERSION_RETRY_AFTER),
        });
        version.ok_or(if silent {
            Unrunnable::Silent
        } else {
            Unrunnable::Unreadable
        })
    }

    /// The version of `binary` when it is hoshi's own install.
    fn installed_version(&self, binary: &Path) -> Option<Version> {
        if self.binary_path.is_some() {
            return None;
        }
        self.install.as_ref()?.version_of(binary)
    }

    /// What `executable` said of its version, unless it is to be asked.
    fn settled_version(
        &self,
        executable: Option<&Executable>,
    ) -> Option<Result<Version, Unrunnable>> {
        let cached = lock(&self.version);
        let read = cached
            .as_ref()
            .filter(|read| read.executable.as_ref() == executable)?;
        let unknown = match read.ask_at {
            None => Unrunnable::Unreadable,
            Some(at) if Instant::now() < at => Unrunnable::Silent,
            Some(_) => return None,
        };
        Some(read.version.ok_or(unknown))
    }

    /// The version `executable` last said, even if it is to be asked again.
    fn last_version(&self, executable: Option<&Executable>) -> Option<Version> {
        lock(&self.version)
            .as_ref()
            .filter(|read| read.executable.as_ref() == executable)?
            .version
    }

    /// The CLI a turn runs. It never waits for the version: one not known yet is left for the
    /// turn to find out.
    fn startable(&self) -> Result<PathBuf, Unrunnable> {
        let binary = self.binary().ok_or(Unrunnable::Missing)?;
        let executable = Executable::of(&binary);
        let version = self
            .installed_version(&binary)
            .or_else(|| self.last_version(executable.as_ref()));
        match version {
            Some(version) if version < MIN_VERSION => Err(Unrunnable::Unsupported(version)),
            Some(_) => Ok(binary),
            None => match self.settled_version(executable.as_ref()) {
                Some(Err(Unrunnable::Unreadable)) => Err(Unrunnable::Unreadable),
                _ => Ok(binary),
            },
        }
    }

    /// The CLI to run, when its version is recent enough to serve hoshi.
    fn runnable(&self) -> Result<PathBuf, Unrunnable> {
        let binary = self.binary().ok_or(Unrunnable::Missing)?;
        match self.read_version(&binary)? {
            version if version < MIN_VERSION => Err(Unrunnable::Unsupported(version)),
            _ => Ok(binary),
        }
    }

    /// The models last read, while they stand for `executable` or it just failed to list them.
    fn fresh_models(&self, executable: Option<&Executable>) -> Option<ProviderModels> {
        let kept = lock(&self.models);
        let failed = kept.failed.as_ref().is_some_and(|(failed, at)| {
            failed.as_ref() == executable && at.elapsed() < MODELS_RETRY_AFTER
        });
        if failed {
            let last = kept.read.as_ref().map(|read| read.models.clone());
            return Some(last.unwrap_or_else(no_models));
        }
        kept.read
            .as_ref()
            .filter(|read| {
                read.executable.as_ref() == executable && read.at.elapsed() < MODELS_FRESH_FOR
            })
            .map(|read| read.models.clone())
    }
}

impl ProviderAdapter for AntigravityAdapter {
    fn provider(&self) -> &'static str {
        PROVIDER
    }

    fn models(&self) -> ProviderModels {
        if !self.offers_models() {
            self.invalidate_models();
            return no_models();
        }
        let executable = || self.binary().as_deref().and_then(Executable::of);
        if let Some(models) = self.fresh_models(executable().as_ref()) {
            return models;
        }
        let _probing = lock(&self.probing);
        let generation = lock(&self.models).generation;
        if !self.offers_models() {
            self.invalidate_models();
            return no_models();
        }
        let executable = executable();
        if let Some(models) = self.fresh_models(executable.as_ref()) {
            return models;
        }
        match self.runnable() {
            Ok(_) => {}
            Err(Unrunnable::Silent) => {
                let kept = lock(&self.models);
                let last = kept.read.as_ref().map(|read| read.models.clone());
                return last.unwrap_or_else(no_models);
            }
            Err(_) => {
                self.invalidate_models();
                return no_models();
            }
        }
        let read = self
            .probe()
            .map(|(session, levels)| catalog::catalog(&session, &levels))
            .filter(|models| !models.models.is_empty());
        let mut kept = lock(&self.models);
        if kept.generation == generation {
            let at = Instant::now();
            match read {
                Some(models) => {
                    kept.failed = None;
                    kept.read = Some(ReadModels {
                        models,
                        executable,
                        at,
                    });
                }
                None => kept.failed = Some((executable, at)),
            }
        }
        kept.read
            .as_ref()
            .map_or_else(no_models, |read| read.models.clone())
    }

    fn offers_models(&self) -> bool {
        self.binary().is_some() && self.ready()
    }

    fn invalidate_models(&self) {
        let mut kept = lock(&self.models);
        kept.generation = kept.generation.wrapping_add(1);
        kept.read = None;
        kept.failed = None;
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
        self.invalidate_models();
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
        let binary = self.runnable()?;
        self.profile
            .prepare()
            .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
        self.invalidate_models();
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
        let binary = self.runnable()?;
        self.profile
            .prepare()
            .map_err(|_| ProviderSignInFailure::SpawnFailed)?;
        login::sign_out(self.command(&binary))?;
        self.profile.forget_sign_in();
        self.profile.forget_usage_sign_in();
        self.invalidate_models();
        Ok(())
    }

    fn forget_version(&self) {
        if let Some(read) = lock(&self.version).as_mut() {
            read.ask_at = Some(Instant::now());
        }
    }

    fn account_status(&self) -> ProviderAccountStatus {
        match self.runnable() {
            Ok(_) => {}
            Err(Unrunnable::Silent) => return ProviderAccountStatus::Unknown,
            Err(_) => return ProviderAccountStatus::NotInstalled,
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
        let binary = self.startable()?;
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
    fn hoshis_own_agy_is_the_version_its_install_checked_without_running_it() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-managed-{}", uuid::Uuid::new_v4()));
        let tools = home.join("tools").join("antigravity");
        let release = tools.join("1.6.7");
        std::fs::create_dir_all(&release).unwrap();
        for executable in ["agy.exe", "antigravity"] {
            std::fs::write(release.join(executable), "not a program").unwrap();
        }
        std::fs::write(release.join(".install-complete.json"), "{}").unwrap();
        std::fs::write(tools.join("active.json"), r#"{"version":"1.6.7"}"#).unwrap();
        let adapter = AntigravityAdapter::new(None, home.join("profile"))
            .with_install(AntigravityInstall::new(&home));

        assert_eq!(
            adapter.version(adapter.binary().as_deref()),
            Some((1, 6, 7))
        );
        assert_eq!(adapter.account_status(), ProviderAccountStatus::SignedOut);
        assert!(adapter.startable().is_ok());

        std::fs::rename(&release, tools.join("1.4.0")).unwrap();
        std::fs::write(tools.join("active.json"), r#"{"version":"1.4.0"}"#).unwrap();
        assert!(matches!(
            adapter.startable(),
            Err(Unrunnable::Unsupported((1, 4, 0)))
        ));
        let _ = std::fs::remove_dir_all(home);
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
