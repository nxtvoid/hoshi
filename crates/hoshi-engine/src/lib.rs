//! Runtime loop: takes commands, lets the core decide events, persists them
//! through the store, notifies the UI, then runs the resulting effects
//! (provider turns, git). Provider output comes back through the same path.

mod agent_repository;
mod attachments;
mod background;
mod bitbucket_tools;
mod browser;
mod checkpoint;
mod comment_images;
mod delegation;
mod diff;
mod document_text;
mod editors;
mod engine;
mod folders;
mod git;
mod git_actions;
mod handoffs;
mod html_pages;
mod image_requests;
pub use image_requests::PastedImage;
mod issue_watch;
mod issues;
mod jira_tools;
mod keep_awake;
pub mod markdown_file;
mod mcp;
mod merged_worktrees;
use delegation::Delegation;
use mcp::{McpServer, ToolFilter, ToolHandler};
mod paths;
pub mod pdf;
mod project_icon;
mod provider_cache;
mod pull_request_cache;
mod pull_request_link;
mod pull_request_tool;
mod pull_request_turns;
mod pull_request_watch;
mod pull_requests;
mod recent_folders;
mod recovery;
mod refreshing;
mod secret_requests;
mod secrets;
mod send_to_user;
mod servers;
mod setup_files;
mod source_control;
mod state;
mod stream_batch;
mod suggestions;
pub mod table;
mod task_branch;
mod terminal;
mod thread_control;
mod thread_launch;
mod thread_search;
mod thread_tools;
mod throttle;
mod titles;
mod watch;
mod worktree;
mod worktree_handoff;
mod worktree_setup;

use attachments::Attachments;
/// The name hoshi's own MCP server goes by in the agents' configs.
pub use attachments::MAX_FILE_BYTES;
use background::Lingering;
use browser::tools::Browsing;
use checkpoint::{Checkpointer, Moment};
use chrono::{SecondsFormat, Utc};
pub use delegation::task_said;
pub use diff::Changes;
use hoshi_core::{
    BankedResetFailure, BankedResetSpend, HeldMessage, ModelChoice, StartupPhase,
    ThreadHeldMessage, ThreadStartup,
};
use hoshi_core::{
    BranchChanges, ChangesSummary, Command, CommandError, ContextUsage, DiffFile, DiffScope,
    Editor, Event, EventEnvelope, FileDiff, FolderListing, ForgeAccount, ForgeKind, ItemContent,
    MessageAttachment, MessageAuthor, ProcessMisfit, ProviderModels, ProviderOutput, PullRequest,
    PullRequestAction, PullRequestDetail, PullRequestLabel, ReadModel, RemoteRepository,
    SlashCommand, Snapshot, StreamDelta, StreamKind, SubagentEffort, TerminalAttach,
    ThreadBackgroundTasks, ThreadContextUsage, ThreadItem, ThreadPullRequest,
    ThreadPullRequestDetail, ThreadStatus, ThreadTitleSettings, ThreadWorkspace, TurnFailure,
    TurnOutcome, UsageLimits, WorkspaceEntry, answers_message, close_stale_compactions,
    close_stale_turn, decide, record_branch, record_conversation_cursor, record_output,
    record_title, record_turn_changes, record_worktree, record_worktree_left, retry_settled,
    start_queued_turn, turn_failed,
};
use hoshi_core::{
    BrowserFrame, BrowserInput, BrowserPage, BrowserSettings, GitActionProgress, ProviderUpdate,
    ProviderUpdateFailure, ProviderVersion, ProviderVersionUpdate, TranscriptPage,
};
use hoshi_core::{
    CodexAccount, DEFAULT_PROVIDER, ProviderAccountStatus, ProviderSignIn, ProviderSignInFailure,
};
use hoshi_core::{IdleCompaction, compaction_before_expiry, snooze_pending};
use hoshi_forge::{
    Bitbucket, BitbucketCredentials, Forge, GitHub, RepositoryRef, parse_pull_request_url,
    parse_remote, parse_repository_name, parse_repository_page,
};
pub use hoshi_forge::{
    ForgeError, IssueTracker, JIRA_ORDER_SCOPES, JIRA_SCOPES,
    PIPELINE_SCOPES as BITBUCKET_PIPELINE_SCOPES, REQUIRED_SCOPES as BITBUCKET_SCOPES,
    create_token_url as bitbucket_token_url,
};
pub use hoshi_providers::MCP_SERVER_NAME;
use hoshi_providers::{
    CodexSetup, Installation, PendingSignIn, PromptSuggestions, ProviderAdapter, RunningTurn,
    TitleRequest, TurnAttachment, TurnRequest, UpdateOptions, UpdateProgress, Updater,
    codex_account, run_update,
};
use hoshi_store::{CachedPullRequestDetail, Store, StoreError, ThreadWrite};
use html_pages::Pages;
pub use issues::default_issue_tracker;
pub use keep_awake::SUPPORTED as KEEP_AWAKE_SUPPORTED;
pub use merged_worktrees::{KeptReason, MergedCleanup};
use pull_request_cache::{PullRequestCache, Version};
use pull_request_watch::Wake;
use pull_requests::PullRequestSync;
pub use recent_folders::RecentFolder;
use refreshing::Refreshing;
use secrets::SecretKey;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
pub use terminal::TerminalSink;
use terminal::{Launch, Terminals};
use watch::{GitWatcher, ProjectGitChange};
use worktree::TurnWorkspace;
use worktree_setup::{SetupLaunch, WorktreeSetups};

pub enum Notification {
    Event(EventEnvelope),
    /// Text still streaming, batched.
    Stream(Vec<StreamDelta>),
    /// Read from a forge; cached, not part of the event log.
    PullRequest(ThreadPullRequest),
    /// A fresh read of a pull request's detail, after the panel showed the cached one.
    PullRequestDetail(ThreadPullRequestDetail),
    /// The thread's cached pull request detail is no longer valid, as after its repository changed.
    PullRequestDetailCleared(String),
    /// Cached, not part of the event log: it changes on every model call.
    ContextUsage(ThreadContextUsage),
    /// The thread's cached context usage is no longer known, as after compaction without counts.
    ContextUsageCleared(String),
    /// What the thread's composer offers as the user's next message, or that it offers none
    /// any more.
    PromptSuggestion(ThreadPromptSuggestion),
    /// The commands a thread's agent runs in the background, during its turn or after it;
    /// empty once none is left.
    BackgroundTasks(ThreadBackgroundTasks),
    /// How far a running turn's provider got before its first output; not part of the event
    /// log.
    TurnStartup(ThreadStartup),
    /// The provider plan's limits, as a running turn last reported them.
    UsageLimits(UsageLimits),
    ProviderVersion(ProviderVersionUpdate),
    /// The step a running git action reached.
    GitActionProgress(GitActionProgress),
    /// What a thread's browser page painted, while the panel shows it.
    BrowserFrame(BrowserFrame),
    /// Where a thread's browser page is, and whether the agent just acted on it.
    BrowserPage(BrowserPage),
    /// The message a thread holds until it is compacted, or that it holds none any more.
    HeldMessage(ThreadHeldMessage),
    /// A thread's queue, or whether the user can resume it, changed.
    Queue(hoshi_core::ThreadQueue),
    /// A worktree's setup command started, wrote output, or ended.
    WorktreeSetup(hoshi_core::WorktreeSetupRun),
    /// The servers of a thread a view watches, when they change.
    Servers(hoshi_core::ThreadServers),
    /// The branch a project's root folder is on, when it changes.
    ProjectBranch(hoshi_core::ProjectBranch),
    /// The providers as now known, after any change to them.
    Providers(ProvidersStatus),
    /// What a sweep of merged worktrees just did.
    MergedCleanup(MergedCleanup),
    /// An issue as just read, or once its pictures are here, and the number of the account
    /// that read it; see [`Engine::issue_account`].
    Issue {
        account: u64,
        detail: Box<hoshi_core::IssueDetail>,
    },
    /// The issue of this thread is another one, or none.
    ThreadIssue(String),
    /// Another account reads the issues, or none.
    IssueAccount,
}

pub type Notify = Arc<dyn Fn(Notification) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadPromptSuggestion {
    pub thread_id: String,
    pub text: Option<String>,
}

/// The enabled providers' CLIs and accounts, by provider id, as last checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvidersStatus {
    pub versions: HashMap<String, ProviderVersion>,
    pub accounts: HashMap<String, ProviderAccountStatus>,
    /// When [`Engine::check_providers`] last ran, as an RFC 3339 time.
    pub checked_at: Option<String>,
    /// The sign-ins hoshi ran, by provider id.
    pub sign_ins: HashMap<String, ProviderSignIn>,
    /// Who each provider that reports it is signed in as, by provider id.
    pub logins: HashMap<String, String>,
    /// Who Codex is signed in as; `None` when signed out, unknown or Codex isn't enabled.
    pub codex_account: Option<CodexAccount>,
    /// Each provider plan's limits as last read or reported, possibly in an earlier run, by
    /// provider id.
    pub usage_limits: HashMap<String, UsageLimits>,
    /// Grows with each status taken, so an older one never replaces a newer one.
    pub revision: u64,
}

/// Shared by every thread that talks to the engine: the app and the reader threads of
/// running turns.
pub struct Engine {
    state: Arc<Mutex<State>>,
    terminals: Arc<Terminals>,
    /// The headless browser agents open pages in; apart from the state, as pages are slow.
    browsing: Arc<Browsing>,
    /// How its pages open; set without waiting for a page that is busy.
    browser_settings: Arc<Mutex<BrowserSettings>>,
    /// Per working folder.
    paths: Refreshing<Vec<paths::Indexed>>,
    /// Per working folder, which may add its own commands and skills.
    slash_commands: Refreshing<Vec<SlashCommand>>,
    /// Held while a provider is asked for its limits, so one ask serves everyone waiting.
    usage_probes: Arc<UsageProbes>,
    /// Hands each thread's pull request its changes one at a time, in the order asked.
    pull_request_turns: Arc<pull_request_turns::Turns>,
    /// Held while a banked reset is spent: by provider and grant, the request id a retry of
    /// that grant reuses until the provider answers.
    reset_spend: Mutex<HashMap<(String, String), String>>,
    /// Held while the provider's CLI is checked against its releases or updated.
    maintenance: Arc<Mutex<()>>,
    servers: servers::Servers,
}

const LINKED_PULL_REQUEST_FRESH_FOR: Duration = Duration::from_secs(60);
const PATHS_FRESH_FOR: Duration = Duration::from_secs(10);
const SLASH_COMMANDS_FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const USAGE_LIMITS_FRESH_FOR: Duration = Duration::from_secs(60);
const PROVIDER_VERSION_CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
const PROVIDER_VERSION_FRESH_FOR: Duration = Duration::from_secs(10 * 60);
const UPDATE_PROGRESS_EVERY: Duration = Duration::from_millis(250);
const CODEX: &str = "codex";
const ANTIGRAVITY: &str = "antigravity";
const IDLE_BROWSER_CHECK: Duration = Duration::from_secs(60);
const IDLE_LINGERING_CHECK: Duration = Duration::from_secs(5);
/// The folder under hoshi's home that notes the agent processes each run of hoshi runs.
const AGENT_PROCESSES_DIR: &str = "agent-processes";
/// The most quitting waits for the browser, which may be busy with a slow page.
const BROWSER_CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How long the agent gets to take a command it was told to stop as stopped.
const STOPPED_WITHIN: Duration = Duration::from_secs(5);
const STOPPED_POLL: Duration = Duration::from_millis(100);
const PATH_SEARCH_LIMIT: usize = 50;
/// A first title is tried this many times, waiting longer before each retry.
const TITLE_ATTEMPTS: u32 = 3;
/// A transcript loads this many turns at a time,
const PAGE_TURNS: usize = 20;
/// and no more items, however long a turn ran.
const PAGE_MAX_ITEMS: usize = 600;
const TITLE_RETRY_DELAY: Duration = Duration::from_secs(2);
/// What asks the agent to compact its conversation.
const COMPACT_COMMAND: &str = "/compact";
/// How often secret files are checked for being past their day.
const SECRETS_SWEPT_EVERY: Duration = Duration::from_secs(60 * 60);

struct State {
    /// Wakes the pull request sync before its next tick.
    sync_wake: Option<mpsc::Sender<()>>,
    store: Store,
    model: ReadModel,
    sequence: u64,
    /// Running turns by thread id.
    turns: HashMap<String, Turn>,
    keep_awake: keep_awake::KeepAwake,
    /// Agent processes kept after their turn, for the thread's next one and the commands it
    /// left running in the background, by thread id.
    lingering: HashMap<String, Lingering>,
    /// Agent processes closed and not gone yet, each with its thread's id.
    ending: Vec<(String, Box<dyn RunningTurn>)>,
    /// How many agent processes the engine started, which numbers each one.
    processes: u64,
    /// The default provider's adapter, which also answers for the plan's limits and the CLI's
    /// version; `None` when it is disabled.
    adapter: Option<Arc<dyn ProviderAdapter>>,
    /// Every enabled provider's adapter, the default one included.
    adapters: Vec<Arc<dyn ProviderAdapter>>,
    notify: Notify,
    /// New worktrees go under here, one folder per project.
    worktrees_dir: PathBuf,
    /// Each provider's models as its CLI last listed them.
    provider_cache_dir: PathBuf,
    /// Each chat works in its own folder under here, named by its id.
    chats_dir: PathBuf,
    attachments: Attachments,
    /// Pages agents showed in their threads.
    pages: Pages,
    browsing: Weak<Browsing>,
    /// Lets background work (branch refreshes) reach the state without keeping it alive.
    this: Weak<Mutex<State>>,
    /// The projects' setup commands running in their new worktrees.
    setups: WorktreeSetups,
    /// `None` when the platform watcher failed to start; branches then refresh after turns only.
    watcher: Option<Arc<GitWatcher>>,
    forges: HashMap<ForgeKind, Arc<dyn Forge>>,
    /// The forge repository of each project whose `origin` a forge serves.
    repositories: HashMap<String, RepositoryRef>,
    /// The repository each thread's agent last knew its pull requests in, once it read one or
    /// `origin` moved.
    agent_repositories: HashMap<String, agent_repository::KnownRepository>,
    /// How many times each thread went back to an earlier point since hoshi started.
    agent_rewinds: HashMap<String, u32>,
    /// The projects whose `origin` was read, with the `.git/config` stamp at that read.
    origins_read: HashMap<String, state::OriginRead>,
    /// Recent failed origin discovery attempts, so a broken config is not probed on every call.
    origin_failures: HashMap<String, state::OriginFailure>,
    /// Threads waiting for an off-lock origin refresh before delivering pending pull request wakes.
    pending_origin_wakes: HashMap<String, usize>,
    /// Generation of the latest recorded origin snapshot per project.
    origin_generations: HashMap<String, u64>,
    next_origin_read: u64,
    /// The branch each project's root folder is on, as last read.
    root_branches: HashMap<String, Option<String>>,
    /// In-flight off-lock forge checks for root branch switches, keyed by thread id.
    branch_checks: HashMap<String, (String, String, u64)>,
    next_branch_check: u64,
    /// Previous finished pull request number for threads that re-checked out its branch name.
    reused_branches: HashMap<String, u32>,
    pull_requests: PullRequestSync,
    pull_request_links: HashMap<String, u32>,
    /// Threads whose cached pull request or watch was loaded from disk and awaits initial origin reconciliation.
    restored_pull_requests: HashSet<String>,
    issues: issues::Issues,
    link_requests: HashMap<String, Arc<()>>,
    /// The files of the pull request last read for each thread, with their patches, so the
    /// UI can ask for one patch at a time.
    /// What the side panel last read of each thread's pull request.
    pull_request_cache: PullRequestCache,
    /// Pull requests read for links in the transcript, with when they were read.
    linked_pull_requests: HashMap<(RepositoryRef, u32), (Instant, PullRequest)>,
    context_usages: HashMap<String, ContextUsage>,
    suggests_prompts: bool,
    /// The threads whose composer offers a suggested message.
    suggested: HashSet<String>,
    thread_titles: ThreadTitleSettings,
    browser: BrowserSettings,
    subagent_effort: SubagentEffort,
    /// Threads whose generated title missed the subject; named again after their turn.
    titles_to_refine: HashSet<String>,
    /// By provider, once it reports or is asked for them; kept across restarts.
    usage_limits: HashMap<String, UsageLimits>,
    /// When each provider last answered for its limits in this run.
    usage_checked_at: HashMap<String, Instant>,
    /// When each provider last failed to read its limits, until it reads them again.
    usage_failed_at: HashMap<String, Instant>,
    /// Each enabled provider's CLI, once checked, by provider id.
    provider_versions: HashMap<String, ProviderVersion>,
    /// When the default provider's CLI was last checked.
    provider_version_checked_at: Option<Instant>,
    /// Whether each enabled provider's CLI is installed and signed in, once checked.
    provider_accounts: HashMap<String, ProviderAccountStatus>,
    /// When the providers were last checked, as an RFC 3339 time.
    providers_checked_at: Option<String>,
    /// The revision the next providers status takes.
    providers_revision: AtomicU64,
    /// Where Codex is found and keeps its sign-in; `None` while it isn't enabled.
    codex: Option<CodexSetup>,
    provider_sign_ins: HashMap<String, ProviderSignIn>,
    /// The account each provider that reports one that way is signed in as.
    provider_logins: HashMap<String, String>,
    codex_account: Option<CodexAccount>,
    /// The sign-ins that wait for the user, by provider id.
    waiting_sign_ins: HashMap<String, WaitingSignIn>,
    /// Counts each provider's sign-ins started and ended, so one that started before another,
    /// a cancel or a change of adapter is let go once it is ready.
    sign_in_generations: HashMap<String, u64>,
    /// Counts each provider's account checks, so only the latest one is kept.
    account_checks: HashMap<String, u64>,
    /// Counts the times each provider's models were let go, so a list read before isn't kept.
    model_generations: HashMap<String, u64>,
    /// The providers whose kept models were let go but couldn't be removed from disk.
    stale_kept_models: HashSet<String>,
    /// The threads whose process started with an account or setup that changed since, so their
    /// next turn runs in another.
    outdated_processes: HashSet<String>,
    /// The account check of each provider an update held back, run once it ends unless a later
    /// one took its place.
    held_account_checks: HashMap<String, u64>,
    /// Where each thread's agent last moved its session, until git confirmed it.
    session_moves: HashMap<String, String>,
    /// Threads currently polling an initializing worktree candidate during an active turn.
    worktree_retries: HashSet<String>,
    /// Ended turns whose worktree discovery has not yet resolved, holding queued turns,
    /// fresh sends and pull-request wakes.
    pending_worktree_checks: HashMap<String, PendingWorktreeCheck>,
    /// What each thread its agent moved to a worktree goes on with there, once its turn ends.
    continuations: HashMap<String, String>,
    /// Messages sent while a thread's turn was ending, too late to join it, oldest first.
    /// Each starts a turn of its own once the running one ends.
    queued: HashMap<String, VecDeque<QueuedMessage>>,
    /// What messages on their way run on, by message id, whatever is picked for the user's next
    /// one; `None` for where their thread is.
    routes: HashMap<String, Option<Box<ModelChoice>>>,
    /// Messages sent to a working thread that wait for a turn of their own instead of joining
    /// the running one.
    own_turns: HashSet<String>,
    /// The server agents call to delegate tasks; `None` when it couldn't start.
    mcp: Option<McpServer>,
    /// Tasks delegated to child threads, by child thread id, until their answer goes back.
    delegations: HashMap<String, Delegation>,
    /// Messages waiting for their thread's `/compact` turn to end, sent once it does.
    after_compaction: HashMap<String, QueuedMessage>,
    idle_compaction: IdleCompaction,
    /// Idle threads that compact before their prompt cache expires, with when, in Unix
    /// milliseconds. Kept in memory only: after a restart, they compact when the user returns.
    idle_compactions: HashMap<String, u64>,
    /// Folders git changes outside the lock, normalized: a worktree being created, restored
    /// or removed, or the files a rewind puts back. No turn starts in one until it's done.
    folder_ops: HashSet<String>,
    /// Turns that were to start in a folder git was changing, by that folder.
    parked: HashMap<String, Vec<ParkedTurn>>,
    /// The providers whose CLI is being updated or waits to be; their turns wait in `parked`
    /// under the provider's id.
    updating: HashSet<String>,
    /// How the installs hoshi runs itself go, by provider, so they can be cancelled.
    update_options: HashMap<String, Arc<UpdateOptions>>,
    /// Threads git works on outside the lock, with the messages sent to them meanwhile.
    thread_ops: HashMap<String, Vec<Command>>,
    checkpoints: Arc<Checkpointer>,
    /// Secrets the user typed for agents, one file each.
    secrets_dir: PathBuf,
    /// The `request_secret` calls waiting for the user, by request id: they get the file the
    /// secret was saved to, or `None` when the user declined.
    secret_waits: secret_requests::Waits<Option<PathBuf>>,
    /// The `pull_request_images` calls waiting for the user: they are told once the
    /// images are saved.
    image_waits: secret_requests::Waits<()>,
    /// The calls of hoshi's own tools waiting for the user to allow them, by request id.
    approval_waits: secret_requests::Waits<hoshi_core::RequestResponse>,
    /// Images of comments the user pasted for agents.
    comment_images_dir: PathBuf,
    /// What each thread's agent was told about its pull request, watched now or before.
    watches: HashMap<String, hoshi_core::PullRequestWatch>,
    /// When each watched pull request was last read in detail, and as what.
    watch_reads: HashMap<String, (Instant, hoshi_core::PullRequest)>,
    /// Updates for watching threads whose turn ran, held until it ends.
    pending_wakes: HashMap<String, Vec<Wake>>,
    /// The account each forge is read with, whose own comments never wake its agent.
    viewers: HashMap<ForgeKind, String>,
    /// The threads whose transcripts the UI holds, the only ones whose text streams to it.
    streamed: Vec<String>,
    /// The thread the UI shows.
    shown_thread: Option<String>,
    recovery: recovery::Recovery,
    merged_worktrees: merged_worktrees::MergedWorktrees,
}

/// A sign-in that waits for the user, and what stops it.
struct WaitingSignIn {
    sign_in: Arc<dyn PendingSignIn>,
    cancel: Arc<AtomicBool>,
}

/// A message waiting for the thread's running turn to end.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuedMessage {
    id: String,
    text: String,
    attachments: Vec<MessageAttachment>,
    /// The user sent it, so a running turn reads it at once. News hoshi brings, such as a
    /// task's answer, waits for the agent to finish its step.
    from_user: bool,
    #[serde(default)]
    author: MessageAuthor,
    /// It waits for the user to go on with the thread, as after its turn failed.
    #[serde(default)]
    held: bool,
    /// What was picked for it, sent while another provider's turn ran or the thread compacts.
    /// The transcript takes it once its turn starts there.
    #[serde(default)]
    to: Option<Box<ModelChoice>>,
    /// Where the thread was when a message of the user's that its transcript has was queued, for it to run there
    /// though one queued before moved the thread.
    #[serde(default)]
    sent_on: Option<Box<ModelChoice>>,
}

impl QueuedMessage {
    /// The user wrote it, not an agent or hoshi in their place.
    fn typed(&self) -> bool {
        self.from_user && self.author == MessageAuthor::User
    }

    /// Whether its turn moves `thread` to another provider.
    fn moves(&self, thread: &hoshi_core::Thread) -> bool {
        self.to
            .as_ref()
            .or(self.sent_on.as_ref())
            .is_some_and(|on| on.provider != thread.provider)
    }
}

fn held_message(thread_id: &str, message: &QueuedMessage) -> HeldMessage {
    HeldMessage {
        thread_id: thread_id.to_owned(),
        message_id: message.id.clone(),
        text: message.text.clone(),
        attachments: message.attachments.clone(),
    }
}

/// A thread whose pull request is due to be read.
/// Where a new thread's worktree goes, read under the lock.
struct WorktreePlan {
    root: String,
    path: PathBuf,
    branch: String,
    /// Checks out a branch that exists, fetched first, instead of creating one.
    existing: bool,
    /// What a new branch starts from; the root's current branch when `None`.
    base: Option<String>,
}

impl WorktreePlan {
    /// Creates the worktree; on a new branch, it keeps the branch it started from.
    fn create(&self) -> Result<ThreadWorkspace, CommandError> {
        let failed = |detail: String| CommandError::WorktreeFailed { detail };
        let (root, branch) = (&self.root, &self.branch);
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| failed(error.to_string()))?;
        }
        if self.existing {
            git::add_branch_worktree(root, &self.path, branch).map_err(failed)?;
        } else if let Some(start) = &self.base {
            git::add_worktree_from(root, &self.path, branch, start).map_err(failed)?;
            let base = start.strip_prefix("origin/").unwrap_or(start);
            if let Err(error) = git::set_branch_config(root, branch, git::BASE_CONFIG, base) {
                eprintln!("hoshi: didn't keep the base of {branch}: {error}");
            }
        } else {
            let base = git::current_branch(root);
            git::add_worktree(root, &self.path, branch).map_err(failed)?;
            if let Some(base) = base
                && let Err(error) = git::set_branch_config(root, branch, git::BASE_CONFIG, &base)
            {
                eprintln!("hoshi: didn't keep the base of {branch}: {error}");
            }
        }
        Ok(ThreadWorkspace::Worktree {
            path: self.path.to_string_lossy().into_owned(),
            branch: branch.clone(),
        })
    }

    /// Takes back a worktree made for a thread that couldn't be created.
    fn discard(&self) {
        let path = self.path.to_string_lossy().into_owned();
        if let Err(error) = git::remove_worktree(&self.root, &path) {
            eprintln!("hoshi: kept worktree {path}: {error}");
        }
        if !self.existing
            && let Err(error) = git::delete_branch(&self.root, &self.branch)
        {
            eprintln!("hoshi: kept branch {}: {error}", self.branch);
        }
    }
}

/// What cleaning up a thread whose pull request merged takes, read under the lock.
struct CleanUpPlan {
    root: String,
    pull_request: PullRequest,
    worktree: Option<String>,
    /// The merged branch and its tip.
    branch: Option<(String, String)>,
    /// The thread works in the project root, on the merged branch.
    in_root: bool,
    sharing_root: Vec<String>,
}

impl CleanUpPlan {
    /// Refuses when anything would be lost, then removes the worktree and the branch. On
    /// failure, also tells whether the worktree was already removed.
    fn run(&self, thread_id: &str, checkpoints: &Checkpointer) -> Result<(), (bool, CommandError)> {
        let git_failed = |detail: String| (false, CommandError::GitFailed { detail });
        let dirty = || {
            (
                false,
                CommandError::WorktreeDirty {
                    thread_id: thread_id.to_owned(),
                },
            )
        };
        let root = &self.root;
        if let Some(path) = &self.worktree
            && Path::new(path).is_dir()
            && !git::is_clean(path).map_err(git_failed)?
        {
            return Err(dirty());
        }
        if let Some((tip, _)) = &self.branch {
            let held_by_pull_request = self.pull_request.head_sha.as_deref().is_some_and(|head| {
                head.starts_with(tip.as_str())
                    || tip.starts_with(head)
                    || git::is_ancestor(root, tip, head)
            });
            if !held_by_pull_request && !git::on_a_remote(root, tip) {
                return Err((
                    false,
                    CommandError::UnpushedCommits {
                        thread_id: thread_id.to_owned(),
                    },
                ));
            }
        }
        if self.in_root {
            if !git::is_clean(root).map_err(git_failed)? {
                return Err(dirty());
            }
            git::switch(root, &self.pull_request.base_branch).map_err(git_failed)?;
        }
        if let Some(path) = &self.worktree {
            checkpoints.settle(path);
            if Path::new(path).is_dir()
                && !self.branch.as_ref().is_some_and(|(tip, name)| {
                    git::current_branch(path).as_ref() == Some(name)
                        && git::branch_tip(path, name).as_ref() == Some(tip)
                })
            {
                return Err((
                    false,
                    CommandError::PullRequestNotMerged {
                        thread_id: thread_id.into(),
                    },
                ));
            }
            State::remove_clean_worktree(root, path, thread_id).map_err(|error| (false, error))?;
        }
        if let Some((_, name)) = &self.branch
            && let Err(detail) = git::delete_branch(root, name)
        {
            return Err((self.worktree.is_some(), CommandError::GitFailed { detail }));
        }
        Ok(())
    }
}

/// Git work on a thread's folders that runs outside the lock; see [`State::begin_op`].
#[must_use]
struct WorkspaceOp {
    thread_id: String,
    folders: Vec<String>,
}

/// A turn whose events are recorded, waiting for git to finish with its folder.
struct ParkedTurn {
    thread_id: String,
    turn_id: String,
    prompt: String,
    attachments: Vec<MessageAttachment>,
    /// What the turn was started on, which a choice made while it waits doesn't change.
    runs_on: RunsOn,
    from_user: bool,
}

/// The model and its options a turn runs on.
#[derive(Debug, Clone)]
struct RunsOn {
    model: Option<String>,
    effort: Option<hoshi_core::Effort>,
    fast_mode: bool,
    ultracode: bool,
}

impl RunsOn {
    fn of(thread: &hoshi_core::Thread) -> Self {
        Self {
            model: thread.model.clone(),
            effort: thread.effort,
            fast_mode: thread.fast_mode,
            ultracode: thread.ultracode,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum PullRequestSource {
    Branch(String),
    Linked(u32),
}

struct PullRequestJob {
    source: PullRequestSource,
    thread_id: String,
    repository: RepositoryRef,
    forge: Arc<dyn Forge>,
}

type PullRequestRead = Result<Option<PullRequest>, ForgeError>;

impl PullRequestJob {
    fn read(&self) -> PullRequestRead {
        match &self.source {
            PullRequestSource::Linked(number) => {
                self.forge.pull_request(&self.repository, *number).map(Some)
            }
            PullRequestSource::Branch(branch) => {
                self.forge.pull_request_for_branch(&self.repository, branch)
            }
        }
    }
    fn read_once<'a>(
        &'a self,
        reads: &mut HashMap<(&'a RepositoryRef, &'a PullRequestSource), PullRequestRead>,
    ) -> PullRequestRead {
        reads
            .entry((&self.repository, &self.source))
            .or_insert_with(|| self.read())
            .clone()
    }
}

struct Turn {
    id: String,
    questions: HashSet<String>,
    /// The agent process it runs in, by number.
    process: u64,
    running: Box<dyn RunningTurn>,
    /// `None` outside a git repository.
    workspace: Option<TurnWorkspace>,
    /// The folder the turn's changes are read in: where it started, or where its thread
    /// went since.
    checkpointed: Option<String>,
    /// How many times the thread changed folder during the turn.
    arrivals: usize,
    /// The provider's latest message of the conversation so far.
    cursor: Option<String>,
    /// The commands running in the background, once the turn reported any.
    background: Option<ThreadBackgroundTasks>,
    /// Started by `/compact`, which never compacts again once idle.
    compacting: bool,
    /// What the user may write after it is worth suggesting.
    suggests: bool,
    /// What it hands its agent first, until delivered.
    handoff: Option<handoffs::TurnHandoff>,
    /// It runs in a process kept for a delegated task that owed its answer: the run the
    /// agent woke for, which it takes in, reopens the task as a woken turn would.
    owes_answer: bool,
    /// The modes it started in, which it keeps when the user changes the thread's.
    modes: thread_tools::Modes,
    /// How far its provider got, until its first output.
    startup: Option<StartupPhase>,
    /// Its provider gave its first output: a step of starting up it tells of later is not
    /// shown.
    answered: bool,
}

/// What a background check for a worktree the turn created needs from the state.
#[derive(Clone)]
struct WorktreeCheck {
    turn_id: String,
    workspace: TurnWorkspace,
    /// Worktrees of other threads.
    claimed: Vec<String>,
    /// Normalized folder of the thread when the check started.
    cwd_before: Option<String>,
}

struct PendingWorktreeCheck {
    turn_id: String,
    compacts_when_idle: bool,
    held: Vec<Command>,
}

impl Engine {
    /// Keeps everything under `data_dir`: the database, worktrees, chats and attachments. Ends
    /// the agent processes an earlier run of hoshi left running.
    pub fn open(data_dir: &Path, notify: Notify) -> Result<Self, StoreError> {
        hoshi_providers::agent_processes::record_in(&data_dir.join(AGENT_PROCESSES_DIR));
        Self::from_store(
            Store::open(&data_dir.join("state.sqlite"))?,
            data_dir,
            notify,
        )
    }

    /// Turns that were running when the app last closed are recorded as
    /// interrupted, and every thread's branch is read again. Files go under `data_dir`.
    pub fn from_store(store: Store, data_dir: &Path, notify: Notify) -> Result<Self, StoreError> {
        let notify = stream_batch::batch_streams(notify);
        let snapshot = store.snapshot()?;
        let known = snapshot.pull_requests.iter().filter_map(|update| {
            let pull_request = update.pull_request.clone()?;
            Some((update.thread_id.clone(), pull_request))
        });
        let pull_requests = PullRequestSync::new(known);
        let pull_request_links = store.pull_request_links()?.into_iter().collect();
        let issue_links = store.issue_links()?;
        let deleted_issues = store.deleted_issues()?;
        let issue_watches = store.issue_watches()?;
        let watches: HashMap<String, _> = store.pull_request_watches()?.into_iter().collect();
        let restored_pull_requests: HashSet<String> = snapshot
            .pull_requests
            .iter()
            .filter(|update| update.pull_request.is_some())
            .map(|update| update.thread_id.clone())
            .chain(watches.keys().cloned())
            .collect();
        let context_usages = snapshot
            .context_usages
            .iter()
            .map(|cached| (cached.thread_id.clone(), cached.usage))
            .collect();
        let usage_limits = store.provider_usage_limits().unwrap_or_else(|error| {
            eprintln!("hoshi: failed to read the cached usage limits: {error}");
            HashMap::new()
        });
        let terminals = Arc::new(Terminals::default());
        let setups = WorktreeSetups::new(terminals.clone(), notify.clone());
        let notify_servers = notify.clone();
        let mut state = State {
            setups,
            model: ReadModel::from_snapshot(&snapshot),
            sequence: snapshot.sequence,
            store,
            turns: HashMap::new(),
            keep_awake: keep_awake::KeepAwake::system(),
            lingering: HashMap::new(),
            ending: Vec::new(),
            processes: 0,
            adapter: None,
            adapters: Vec::new(),
            notify,
            worktrees_dir: data_dir.join("worktrees"),
            provider_cache_dir: provider_cache::dir(data_dir),
            chats_dir: data_dir.join("chats"),
            attachments: Attachments::new(data_dir.join("attachments")),
            pages: Pages::new(data_dir.join("attachments").join("pages")),
            this: Weak::new(),
            watcher: None,
            sync_wake: None,
            forges: HashMap::new(),
            repositories: HashMap::new(),
            agent_repositories: HashMap::new(),
            agent_rewinds: HashMap::new(),
            origins_read: HashMap::new(),
            origin_failures: HashMap::new(),
            origin_generations: HashMap::new(),
            pending_origin_wakes: HashMap::new(),
            next_origin_read: 0,
            root_branches: HashMap::new(),
            branch_checks: HashMap::new(),
            next_branch_check: 0,
            reused_branches: HashMap::new(),
            pull_requests,
            pull_request_links,
            restored_pull_requests,
            issues: issues::Issues::new(
                issue_links,
                issue_watches,
                deleted_issues,
                data_dir.join("caches").join("issues"),
            ),
            link_requests: HashMap::new(),
            pull_request_cache: PullRequestCache::default(),
            linked_pull_requests: HashMap::new(),
            context_usages,
            usage_limits,
            usage_checked_at: HashMap::new(),
            usage_failed_at: HashMap::new(),
            provider_versions: HashMap::new(),
            provider_version_checked_at: None,
            provider_accounts: HashMap::new(),
            providers_checked_at: None,
            providers_revision: AtomicU64::new(1),
            codex: None,
            provider_sign_ins: HashMap::new(),
            provider_logins: HashMap::new(),
            codex_account: None,
            waiting_sign_ins: HashMap::new(),
            sign_in_generations: HashMap::new(),
            account_checks: HashMap::new(),
            model_generations: HashMap::new(),
            stale_kept_models: HashSet::new(),
            outdated_processes: HashSet::new(),
            held_account_checks: HashMap::new(),
            session_moves: HashMap::new(),
            worktree_retries: HashSet::new(),
            pending_worktree_checks: HashMap::new(),
            continuations: HashMap::new(),
            queued: HashMap::new(),
            routes: HashMap::new(),
            own_turns: HashSet::new(),
            mcp: None,
            delegations: HashMap::new(),
            after_compaction: HashMap::new(),
            idle_compaction: IdleCompaction::default(),
            idle_compactions: HashMap::new(),
            folder_ops: HashSet::new(),
            parked: HashMap::new(),
            updating: HashSet::new(),
            update_options: HashMap::new(),
            thread_ops: HashMap::new(),
            checkpoints: Arc::new(Checkpointer::new()),
            secrets_dir: data_dir.join("secrets"),
            secret_waits: HashMap::new(),
            image_waits: HashMap::new(),
            approval_waits: HashMap::new(),
            comment_images_dir: data_dir.join("caches").join("comment-images"),
            watches,
            watch_reads: HashMap::new(),
            pending_wakes: HashMap::new(),
            streamed: Vec::new(),
            shown_thread: None,
            viewers: HashMap::new(),
            thread_titles: ThreadTitleSettings::default(),
            browser: BrowserSettings::default(),
            browsing: Weak::new(),
            subagent_effort: SubagentEffort::default(),
            titles_to_refine: HashSet::new(),
            suggests_prompts: false,
            suggested: HashSet::new(),
            recovery: recovery::Recovery::default(),
            merged_worktrees: merged_worktrees::MergedWorktrees::default(),
        };
        state.recover_from_restart();
        let merged_cleanup = state.store.merged_cleanup().unwrap_or_else(|error| {
            eprintln!("hoshi: failed to read the last merged worktree cleanup: {error}");
            None
        });
        state.merged_worktrees.restore(merged_cleanup);
        match state.store.open_compactions() {
            Ok(open) => state.model.restore_compacting(open),
            Err(error) => eprintln!("hoshi: failed to read open compactions: {error}"),
        }
        let stale: Vec<_> = state
            .model
            .threads()
            .filter_map(|thread| Some((thread.id.clone(), thread.active_turn_id.clone()?)))
            .collect();
        for (thread_id, turn_id) in stale {
            let now = now();
            let events = close_stale_turn(&state.model, &thread_id, &turn_id, &now);
            if let Err(error) = state.commit(&events, &now) {
                eprintln!("hoshi: failed to close a turn the app's close cut short: {error}");
            }
        }
        let orphan_now = now();
        let orphan_compactions = close_stale_compactions(&state.model, &orphan_now);
        if !orphan_compactions.is_empty()
            && let Err(error) = state.commit(&orphan_compactions, &orphan_now)
        {
            eprintln!("hoshi: failed to close orphaned compactions: {error}");
        }
        // A task the close cut short answers once the user has it finish.
        state.delegations = state.pending_delegations();
        secret_requests::forget_old(&state.secrets_dir);
        issues::sweep(&state.comment_images_dir);
        state.forget_unused_chat_folders();
        let thread_ids = state
            .model
            .threads()
            .filter(|thread| follows_its_folder(thread))
            .map(|thread| thread.id.clone())
            .collect();
        let shared = Arc::new_cyclic(|this| {
            state.this = this.clone();
            Mutex::new(state)
        });
        restore_pull_request_details(Arc::downgrade(&shared));
        refresh_branches(Arc::downgrade(&shared), thread_ids);
        end_idle_lingering(Arc::downgrade(&shared));
        let weak = Arc::downgrade(&shared);
        let browsing = Arc::new(Browsing::new(
            data_dir.join("browser"),
            lock(&shared).notify.clone(),
        ));
        lock(&shared).browsing = Arc::downgrade(&browsing);
        let browser_settings = browsing.settings_handle();
        let idle = Arc::downgrade(&browsing);
        thread::spawn(move || {
            while let Some(browsing) = idle.upgrade() {
                browsing.end_idle_browser();
                drop(browsing);
                thread::sleep(IDLE_BROWSER_CHECK);
            }
        });
        let pages = browsing.clone();
        let html_pages = lock(&shared).pages.clone();
        let task_terminals = terminals.clone();
        let tools: Arc<ToolHandler> = Arc::new(move |caller, tool, arguments| {
            if tool.starts_with("preview_") {
                return pages.call(caller, tool, arguments);
            }
            if matches!(tool, html_pages::PREVIEW_TOOL | html_pages::RENDER_TOOL) {
                let shared = weak.upgrade().ok_or("hoshi is closing")?;
                let files = {
                    let state = lock(&shared);
                    let full_access = state.model.thread(caller).is_some_and(|thread| {
                        thread.access_mode == hoshi_core::AccessMode::FullAccess
                    });
                    if full_access {
                        html_pages::PageFiles::Any
                    } else {
                        html_pages::PageFiles::within_folder(state.cwd(caller).as_deref())
                    }
                };
                drop(shared);
                return if tool == html_pages::PREVIEW_TOOL {
                    html_pages::preview(arguments, &files)
                } else {
                    html_pages::render(&html_pages, caller, arguments, &files)
                };
            }
            match tool {
                "request_secret" => {
                    return secret_requests::request_secret(&weak, caller, arguments);
                }
                "thread_wait" => return thread_tools::wait_for_thread(&weak, caller, arguments),
                "delegate_task" => return delegation::delegate_task(&weak, caller, arguments),
                "thread_configure" => {
                    return thread_control::configure_thread(&weak, caller, arguments);
                }
                thread_launch::TOOL => {
                    return thread_launch::launch_threads(&weak, caller, arguments);
                }
                worktree_handoff::TOOL => {
                    return worktree_handoff::move_to_worktree(&weak, caller, arguments);
                }
                "link_pull_request" | "unlink_pull_request" | "watch_pull_request" => {
                    return pull_request_link::call(&weak, caller, tool, arguments);
                }
                tool if jira_tools::is_tool(tool) => {
                    return jira_tools::call(&weak, caller, tool, arguments);
                }
                tool if bitbucket_tools::is_tool(tool) => {
                    return bitbucket_tools::call(&weak, caller, tool, arguments);
                }
                "adopt_task_branch" => {
                    let task = arguments["taskId"].as_str().ok_or("expected a taskId")?;
                    let _reservation = task_terminals.reserve_transfer([caller, task])?;
                    return task_branch::adopt(&weak, caller, arguments);
                }
                pull_request_tool::TOOL => {
                    return pull_request_tool::create_pull_request(&weak, caller, arguments);
                }
                _ => {}
            }
            let shared = weak.upgrade().ok_or("hoshi is closing")?;
            lock(&shared).call_tool(caller, tool, arguments)
        });
        let weak = Arc::downgrade(&shared);
        let offered: Arc<ToolFilter> = Arc::new(move |caller, tool| {
            let Some(shared) = weak.upgrade() else {
                return false;
            };
            if tool == pull_request_tool::TOOL || bitbucket_tools::is_tool(tool) {
                refresh_thread_origin(&shared, caller);
            }
            lock(&shared).offers_tool(caller, tool)
        });
        match McpServer::start(tools, offered) {
            Ok(server) => lock(&shared).mcp = Some(server),
            Err(error) => eprintln!("hoshi: MCP server unavailable: {error}"),
        }
        let weak = Arc::downgrade(&shared);
        match GitWatcher::new(move |changes| refresh_projects(&weak, &changes)) {
            Ok(watcher) => lock(&shared).watcher = Some(Arc::new(watcher)),
            Err(error) => eprintln!("hoshi: git watcher unavailable: {error}"),
        }
        let projects = lock(&shared)
            .model
            .projects()
            .map(|project| (project.id.clone(), project.workspace_root.clone()))
            .collect();
        watch_projects(Arc::downgrade(&shared), projects);
        sync_pull_requests(Arc::downgrade(&shared));
        issue_watch::run(Arc::downgrade(&shared));
        let maintenance = Arc::<Mutex<()>>::default();
        watch_provider_version(Arc::downgrade(&shared), maintenance.clone());
        thread::spawn(editors::installed);
        merged_worktrees::watch(Arc::downgrade(&shared), Arc::downgrade(&terminals));
        Ok(Self {
            state: shared,
            terminals,
            browsing,
            browser_settings,
            paths: Refreshing::new(PATHS_FRESH_FOR),
            slash_commands: Refreshing::new(SLASH_COMMANDS_FRESH_FOR),
            usage_probes: Arc::default(),
            pull_request_turns: Arc::default(),
            reset_spend: Mutex::default(),
            maintenance,
            servers: servers::Servers::new(notify_servers),
        })
    }
}

/// What changed in `folder` since the turn arrived there, which becomes the checkpoint a
/// rewind of the turn restores.
fn changes_since_arrival(
    folder: &str,
    thread_id: &str,
    turn_id: &str,
    arrivals: usize,
) -> Result<Vec<DiffFile>, String> {
    let before = checkpoint::reference(thread_id, turn_id, Moment::Before);
    let after = checkpoint::reference(thread_id, turn_id, Moment::After);
    checkpoint::capture(folder, &after)?;
    if arrivals > 0 {
        let arrived = checkpoint::reference(thread_id, turn_id, Moment::Arrived(arrivals));
        checkpoint::rename(folder, &arrived, &before)?;
    }
    checkpoint::changes(folder, &before, &after).map(|changes| changes.files)
}

/// [`Engine::release_worktree`], also for [`merged_worktrees`]' sweeps.
fn release_worktree(
    shared: &Arc<Mutex<State>>,
    terminals: &Terminals,
    thread_id: &str,
    expected: Option<&merged_worktrees::Candidate>,
) -> Result<(), CommandError> {
    if terminals.any_open_for(thread_id) {
        return Err(CommandError::TerminalsOpen {
            thread_id: thread_id.to_owned(),
        });
    }
    let release = Command::ThreadWorktreeRelease {
        thread_id: thread_id.to_owned(),
    };
    let (op, root, path, checkpoints, leaving) = {
        let mut state = lock(shared);
        if let Some(candidate) = expected
            && merged_worktrees::Candidate::for_thread(&state, thread_id).as_ref()
                != Some(candidate)
        {
            return Err(CommandError::PullRequestNotMerged {
                thread_id: thread_id.into(),
            });
        }
        let (thread, root) = state.removable(thread_id)?;
        let path = thread
            .worktree_path
            .clone()
            .ok_or_else(|| CommandError::NothingToClean {
                thread_id: thread_id.to_owned(),
            })?;
        if thread.worktree_released {
            return state.decide_and_commit(release);
        }
        let op = state.begin_op(thread_id, &[&path])?;
        state.close_lingering(thread_id);
        let leaving = state.leaving(&[thread_id.to_owned()]);
        (op, root, path, state.checkpoints.clone(), leaving)
    };
    leaving.wait(&[&path]);
    checkpoints.settle(&path);
    let removed = if expected.is_some_and(|candidate| !candidate.matches_checkout()) {
        Err(CommandError::PullRequestNotMerged {
            thread_id: thread_id.into(),
        })
    } else {
        State::remove_clean_worktree(&root, &path, thread_id)
    };
    let mut state = lock(shared);
    let released = removed.and_then(|()| state.decide_and_commit(release));
    state.end_op(op, None)?;
    released
}

const WORKTREE_READY_TIMEOUT: Duration = Duration::from_secs(3);
const WORKTREE_CHECKOUT_GRACE: Duration = Duration::from_secs(1);
const WORKTREE_READY_POLL: Duration = Duration::from_millis(50);

enum WorktreeDiscovery {
    Ready(String, Result<Option<String>, String>),
    Pending { path: String, checkout_only: bool },
    None,
}

/// Attaches a worktree the turn created, then reads the thread's branch.
fn refresh_after_turn(state: Weak<Mutex<State>>, thread_id: String, check: Option<WorktreeCheck>) {
    thread::spawn(move || {
        if let Some(check) = check {
            if let Some((path, branch)) = wait_for_created_worktree(&state, &thread_id, &check) {
                commit_discovered_worktree(&state, &thread_id, &check, path, branch);
            }
            if let Some(shared) = state.upgrade() {
                lock(&shared).finish_pending_worktree_check(&thread_id, &check.turn_id);
            }
        }
        if let Some(shared) = state.upgrade() {
            refresh_thread_origin(&shared, &thread_id);
        }
        read_branches(&state, std::slice::from_ref(&thread_id));
        // The turn may have pushed or opened a pull request.
        if let Some(shared) = state.upgrade() {
            lock(&shared).pull_requests.check_soon(&thread_id);
        }
    });
}

/// Inspects the worktree the turn created and worked in from the full worktree listing so
/// initializing candidates still participate in ambiguity checks.
fn discover_created_worktree(check: &WorktreeCheck) -> WorktreeDiscovery {
    let Some(entries) = git::worktree_entries(&check.workspace.repository) else {
        return WorktreeDiscovery::None;
    };
    let after: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.bare)
        .map(|entry| entry.path.clone())
        .collect();
    let claimed: Vec<String> = check
        .claimed
        .iter()
        .map(|path| git::normalize(path))
        .collect();
    let Some(path) = worktree::created_by_turn(&check.workspace, &after, &claimed) else {
        return WorktreeDiscovery::None;
    };
    let Some(entry) = entries.iter().find(|entry| entry.path == path) else {
        return WorktreeDiscovery::None;
    };
    match git::worktree_readiness(&check.workspace.repository, entry) {
        git::WorktreeReadiness::Ready => {
            let branch = git::read_current_branch(&path);
            WorktreeDiscovery::Ready(path, branch)
        }
        git::WorktreeReadiness::Incomplete => WorktreeDiscovery::Pending {
            path,
            checkout_only: false,
        },
        git::WorktreeReadiness::CheckoutPending => WorktreeDiscovery::Pending {
            path,
            checkout_only: true,
        },
        git::WorktreeReadiness::Invalid => WorktreeDiscovery::None,
    }
}

fn wait_for_created_worktree(
    state: &Weak<Mutex<State>>,
    thread_id: &str,
    check: &WorktreeCheck,
) -> Option<(String, Result<Option<String>, String>)> {
    let started = Instant::now();
    let deadline = started + WORKTREE_READY_TIMEOUT;
    loop {
        match discover_created_worktree(check) {
            WorktreeDiscovery::Ready(path, branch) => return Some((path, branch)),
            WorktreeDiscovery::Pending {
                path,
                checkout_only: true,
            } if started.elapsed() >= WORKTREE_CHECKOUT_GRACE => {
                let branch = git::read_current_branch(&path);
                return Some((path, branch));
            }
            WorktreeDiscovery::Pending { path, .. } => {
                let still_valid = state.upgrade().is_some_and(|shared| {
                    lock(&shared).can_attach_discovered_worktree(thread_id, check, &path)
                });
                if !still_valid || Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(WORKTREE_READY_POLL);
            }
            WorktreeDiscovery::None => return None,
        }
    }
}

fn commit_discovered_worktree(
    state: &Weak<Mutex<State>>,
    thread_id: &str,
    check: &WorktreeCheck,
    path: String,
    branch: Result<Option<String>, String>,
) {
    let Some(shared) = state.upgrade() else {
        return;
    };
    let retry_branch = branch.is_err();
    let branch = branch.ok().flatten();
    let mut state = lock(&shared);
    if !state.can_attach_discovered_worktree(thread_id, check, &path) {
        return;
    }
    let events = record_worktree(&state.model, thread_id, path.clone(), branch, true);
    if events.is_empty() {
        return;
    }
    if let Err(error) = state.commit(&events, &now()) {
        eprintln!("hoshi: failed to record a worktree: {error}");
        return;
    }
    state.follow_turn(thread_id, &check.turn_id, &path, true);
    state.agent_moved(thread_id, &check.turn_id, &path);
    if retry_branch {
        refresh_branches(state.this.clone(), vec![thread_id.to_owned()]);
    }
}

fn retry_pending_worktree(state: Weak<Mutex<State>>, thread_id: String, check: WorktreeCheck) {
    let Some(shared) = state.upgrade() else {
        return;
    };
    {
        let mut locked = lock(&shared);
        let active = locked
            .turns
            .get(&thread_id)
            .is_some_and(|turn| turn.id == check.turn_id);
        if !active || !locked.worktree_retries.insert(thread_id.clone()) {
            return;
        }
    }
    thread::spawn(move || {
        let started = Instant::now();
        let deadline = started + WORKTREE_READY_TIMEOUT;
        while Instant::now() < deadline {
            thread::sleep(WORKTREE_READY_POLL);
            let Some(shared) = state.upgrade() else {
                return;
            };
            let active = {
                let locked = lock(&shared);
                locked.turns.get(&thread_id).is_some_and(|turn| {
                    turn.id == check.turn_id
                        && turn
                            .workspace
                            .as_ref()
                            .is_none_or(|workspace| !workspace.moved)
                }) && !locked.session_moves.contains_key(&thread_id)
            };
            if !active {
                break;
            }
            match discover_created_worktree(&check) {
                WorktreeDiscovery::Ready(path, branch) => {
                    commit_discovered_worktree(&state, &thread_id, &check, path, branch);
                    break;
                }
                WorktreeDiscovery::Pending {
                    path,
                    checkout_only: true,
                } if started.elapsed() >= WORKTREE_CHECKOUT_GRACE => {
                    let branch = git::read_current_branch(&path);
                    commit_discovered_worktree(&state, &thread_id, &check, path, branch);
                    break;
                }
                WorktreeDiscovery::Pending { .. } => {}
                WorktreeDiscovery::None => break,
            }
        }
        if let Some(shared) = state.upgrade() {
            lock(&shared).worktree_retries.remove(&thread_id);
        }
    });
}

/// Moves a thread to the worktree its turn created and worked in. The agent made it, so
/// hoshi never removes it.
fn attach_created_worktree(state: &Weak<Mutex<State>>, thread_id: &str, check: &WorktreeCheck) {
    if check.workspace.moved {
        return;
    }
    match discover_created_worktree(check) {
        WorktreeDiscovery::Ready(path, branch) => {
            commit_discovered_worktree(state, thread_id, check, path, branch);
        }
        WorktreeDiscovery::Pending { .. } => {
            retry_pending_worktree(state.clone(), thread_id.to_owned(), check.clone());
        }
        WorktreeDiscovery::None => {}
    }
}

fn wait_for_session_worktree(
    state: &Weak<Mutex<State>>,
    thread_id: &str,
    root: &str,
    path: &str,
) -> bool {
    let started = Instant::now();
    let deadline = started + WORKTREE_READY_TIMEOUT;
    loop {
        let Some(entries) = git::worktree_entries(root) else {
            return false;
        };
        let Some(entry) = entries.iter().find(|entry| entry.path == path) else {
            return false;
        };
        match git::worktree_readiness(root, entry) {
            git::WorktreeReadiness::Ready => return true,
            git::WorktreeReadiness::CheckoutPending
                if started.elapsed() >= WORKTREE_CHECKOUT_GRACE =>
            {
                return true;
            }
            git::WorktreeReadiness::Incomplete | git::WorktreeReadiness::CheckoutPending => {
                let current = state.upgrade().is_some_and(|shared| {
                    lock(&shared)
                        .session_moves
                        .get(thread_id)
                        .map(String::as_str)
                        == Some(path)
                });
                if !current || Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(WORKTREE_READY_POLL);
            }
            git::WorktreeReadiness::Invalid => return false,
        }
    }
}

/// Moves the thread where its agent's session went, once git shows it is the project root
/// or one of its worktrees; anywhere else stays the agent's own business. hoshi never
/// removes a worktree it did not create, so the thread adopts it.
fn follow_session_move(
    state: Weak<Mutex<State>>,
    thread_id: String,
    path: String,
    check: WorktreeCheck,
) {
    thread::spawn(move || {
        let root = &check.workspace.repository;
        let in_root = path == git::normalize(root);
        let found = in_root || wait_for_session_worktree(&state, &thread_id, root, &path);
        let branch_read =
            found.then(|| git::read_current_branch(if in_root { root } else { &path }));
        let retry_branch = branch_read.as_ref().is_some_and(Result::is_err);
        let branch = branch_read.and_then(Result::ok).flatten();
        let created = !in_root && !check.workspace.worktrees_before.contains(&path);
        let folder = if in_root { root.clone() } else { path.clone() };
        let Some(shared) = state.upgrade() else {
            return;
        };
        let keep_finished = if in_root
            && !retry_branch
            && !lock(&shared).pull_request_links.contains_key(&thread_id)
        {
            let candidate = {
                let state = lock(&shared);
                state.model.thread(&thread_id).and_then(|thread| {
                    let old = thread.branch.as_deref()?;
                    let pr = state.pull_requests.get(&thread_id)?;
                    let new = branch.as_deref()?;
                    (pr.state.is_finished() && pr.head_branch == old && pr.base_branch == new)
                        .then(|| old.to_owned())
                })
            };
            candidate.is_some_and(|old| git::branch_missing(root, &old))
        } else {
            false
        };
        let mut state = lock(&shared);
        if state.session_moves.get(&thread_id) != Some(&path) {
            return;
        }
        state.session_moves.remove(&thread_id);
        if !found {
            return;
        }
        if let Some(turn) = state
            .turns
            .get_mut(&thread_id)
            .filter(|turn| turn.id == check.turn_id)
            && let Some(workspace) = &mut turn.workspace
        {
            workspace.moved = true;
        }
        let events = if in_root {
            let next_branch = if retry_branch {
                state
                    .model
                    .thread(&thread_id)
                    .and_then(|thread| thread.branch.clone())
            } else {
                (!keep_finished).then_some(branch).flatten()
            };
            record_worktree_left(&state.model, &thread_id, next_branch)
        } else {
            record_worktree(&state.model, &thread_id, path, branch, true)
        };
        if events.is_empty() {
            return;
        }
        if keep_finished && !state.pull_request_links.contains_key(&thread_id) {
            state.stop_watching(&thread_id);
        } else {
            state.pull_requests.check_soon(&thread_id);
            state.wake_sync();
        }
        if let Err(error) = state.commit(&events, &now()) {
            eprintln!("hoshi: failed to follow the agent's session: {error}");
            return;
        }
        state.follow_turn(&thread_id, &check.turn_id, &folder, created);
        if retry_branch {
            refresh_branches(state.this.clone(), vec![thread_id]);
        }
    });
}

fn in_any(project_ids: &[String], thread: &hoshi_core::Thread) -> bool {
    thread
        .project_id
        .as_ref()
        .is_some_and(|project_id| project_ids.contains(project_id))
}

/// Whether a branch change in the thread's folder is the thread's own: its worktree, or
/// the project root while one of its turns runs there. Idle threads in the root keep the
/// branch they worked on.
fn follows_its_folder(thread: &hoshi_core::Thread) -> bool {
    thread.worktree_path.is_some() || thread.active_turn_id.is_some()
}

/// Reads the branch of the threads in the given projects that follow their folder. A
/// running turn that created a worktree moves to it now, not only when the turn ends.
fn refresh_projects(state: &Weak<Mutex<State>>, changes: &[ProjectGitChange]) {
    let Some(shared) = state.upgrade() else {
        return;
    };
    let project_ids: Vec<String> = changes
        .iter()
        .map(|change| change.project_id.clone())
        .collect();
    let (thread_ids, following, checks) = {
        let state = lock(&shared);
        let in_projects = |thread_id: &str| {
            state
                .model
                .thread(thread_id)
                .is_some_and(|thread| in_any(&project_ids, thread))
        };
        let thread_ids: Vec<String> = state
            .model
            .threads()
            .filter(|thread| in_any(&project_ids, thread))
            .map(|thread| thread.id.clone())
            .collect();
        let following: Vec<String> = state
            .model
            .threads()
            .filter(|thread| in_any(&project_ids, thread) && follows_its_folder(thread))
            .map(|thread| thread.id.clone())
            .collect();
        let checks: Vec<(String, WorktreeCheck)> = state
            .turns
            .iter()
            .filter(|(thread_id, _)| in_projects(thread_id))
            .filter_map(|(thread_id, turn)| {
                let workspace = turn.workspace.clone()?;
                Some((
                    thread_id.clone(),
                    state.worktree_check(thread_id, &turn.id, workspace),
                ))
            })
            .collect();
        (thread_ids, following, checks)
    };
    for (thread_id, check) in &checks {
        attach_created_worktree(state, thread_id, check);
    }
    refresh_origins(state, changes);
    read_root_branches(state, &project_ids);
    read_branches(state, &following);
    let mut state = lock(&shared);
    for thread_id in &thread_ids {
        state.pull_requests.check_soon(thread_id);
    }
}

/// Re-reads each project's `origin` off the lock when its `.git/config` changed.
fn refresh_origins(state: &Weak<Mutex<State>>, changes: &[ProjectGitChange]) {
    for change in changes {
        let Some(shared) = state.upgrade() else {
            return;
        };
        refresh_project_origin(&shared, &change.project_id, change.config_changed);
    }
}

fn thread_project(shared: &Mutex<State>, thread_id: &str) -> Option<String> {
    lock(shared).model.thread(thread_id)?.project_id.clone()
}

pub(crate) fn refresh_thread_origin(shared: &Mutex<State>, thread_id: &str) {
    if let Some(project_id) = thread_project(shared, thread_id) {
        refresh_project_origin(shared, &project_id, false);
    }
}

/// Asks git for the `origin` of the thread's project, whatever is known of it, as before
/// anything is written to its repository: not every change of it shows in its config files.
pub(crate) fn confirm_thread_origin(shared: &Mutex<State>, thread_id: &str) {
    if let Some(project_id) = thread_project(shared, thread_id) {
        refresh_project_origin(shared, &project_id, true);
    }
}

/// Reads the project's `origin` when its config changed since it was last read, or always when
/// `force`.
pub(crate) fn refresh_project_origin(shared: &Mutex<State>, project_id: &str, force: bool) {
    refresh_origin_with(shared, project_id, force, state::read_origin_snapshot);
}

fn refresh_origin_with(
    shared: &Mutex<State>,
    project_id: &str,
    force: bool,
    read: impl Fn(&str) -> Option<state::OriginRead>,
) {
    for _ in 0..state::ORIGIN_TRIES {
        let (root, existing, failure, generation) = {
            let mut state = lock(shared);
            let Some(root) = state
                .model
                .project(project_id)
                .map(|project| project.workspace_root.clone())
            else {
                return;
            };
            let existing = state.origins_read.get(project_id).cloned();
            let failure = state.origin_failures.get(project_id).cloned();
            let generation = state.next_origin_generation();
            (root, existing, failure, generation)
        };
        let blocked = match &failure {
            Some(failure) => failure.is_active(&root),
            None => existing.as_ref().is_some_and(|entry| entry.is_fresh(&root)),
        };
        if blocked && !force {
            return;
        }
        let known_config = existing.and_then(|entry| entry.config);
        match state::read_settled_origin(&root, known_config, &read) {
            Ok(read) => match lock(shared).record_origin_read(project_id, generation, read) {
                state::OriginRecord::Superseded | state::OriginRecord::Stale => {}
                _ => return,
            },
            Err(failure) => {
                lock(shared).record_origin_failure(project_id, generation, failure);
                return;
            }
        }
    }
    let mut state = lock(shared);
    let generation = state.next_origin_generation();
    state.record_origin_failure(project_id, generation, state::OriginFailure::unsettled());
}

pub(crate) fn deliver_pending_wakes_after_origin_refresh(
    state: Weak<Mutex<State>>,
    thread_id: String,
) {
    thread::spawn(move || {
        let Some(shared) = state.upgrade() else {
            return;
        };
        refresh_thread_origin(&shared, &thread_id);
        let mut state = lock(&shared);
        state.finish_pending_origin_wake(&thread_id);
        state.deliver_pending_wakes(&thread_id);
    });
}

/// Registers a project's `.git` directory with the platform watcher off the `State` lock.
pub(crate) fn watch_project_dir(state: Weak<Mutex<State>>, project_id: String, git_dir: PathBuf) {
    thread::spawn(move || {
        let Some(shared) = state.upgrade() else {
            return;
        };
        let watcher = {
            let state = lock(&shared);
            if !state.reads_origin_in(&project_id, &git_dir) {
                return;
            }
            state.watcher.clone()
        };
        let Some(watcher) = watcher else {
            return;
        };
        let failed = !watcher.watch(&project_id, git_dir.clone());
        // Trying again right away wouldn't help, unless the project is in another folder by now.
        if failed && lock(&shared).reads_origin_in(&project_id, &git_dir) {
            return;
        }
        if lock(&shared).model.project(&project_id).is_none() {
            watcher.unwatch(&project_id);
            return;
        }
        refresh_project_origin(&shared, &project_id, true);
    });
}

/// Reads the branch of each project's root folder off the lock, and tells the UI of changes.
fn read_root_branches(state: &Weak<Mutex<State>>, project_ids: &[String]) {
    for project_id in project_ids {
        let Some(shared) = state.upgrade() else {
            return;
        };
        let root = lock(&shared)
            .model
            .project(project_id)
            .map(|project| project.workspace_root.clone());
        let Some(root) = root else { continue };
        let Ok(branch) = git::read_current_branch(&root) else {
            continue;
        };
        let mut state = lock(&shared);
        if state.model.project(project_id).is_none()
            || state.root_branches.get(project_id) == Some(&branch)
        {
            continue;
        }
        state
            .root_branches
            .insert(project_id.clone(), branch.clone());
        (state.notify)(Notification::ProjectBranch(hoshi_core::ProjectBranch {
            project_id: project_id.clone(),
            branch,
        }));
    }
}

/// Finds each project's `.git` folder off the lock, then starts watching it.
fn watch_projects(state: Weak<Mutex<State>>, projects: Vec<(String, String)>) {
    if projects.is_empty() {
        return;
    }
    thread::spawn(move || {
        let project_ids: Vec<String> = projects.iter().map(|(id, _)| id.clone()).collect();
        read_root_branches(&state, &project_ids);
        for (project_id, root) in projects {
            let Some(shared) = state.upgrade() else {
                return;
            };
            let git_dir = git::read_common_dir(&root).ok().flatten();
            start_watching(&shared, &project_id, git_dir);
        }
    });
}

/// Watches the `.git` folder found for the project, then reads `origin`: always, as another
/// read may have found the project in another folder meanwhile, and this one follows that.
fn start_watching(shared: &Mutex<State>, project_id: &str, git_dir: Option<PathBuf>) {
    let watcher = lock(shared).watcher.clone();
    if let (Some(watcher), Some(git_dir)) = (watcher, git_dir) {
        let _ = watcher.watch(project_id, git_dir);
        if lock(shared).model.project(project_id).is_none() {
            watcher.unwatch(project_id);
            return;
        }
    }
    refresh_project_origin(shared, project_id, true);
}

/// Reads each thread's branch with git, off the lock, and records changes.
fn restore_pull_request_details(state: Weak<Mutex<State>>) {
    thread::spawn(move || {
        let Some(shared) = state.upgrade() else {
            return;
        };
        let mut state = lock(&shared);
        let saved = match state.store.pull_request_details() {
            Ok(saved) => saved,
            Err(error) => {
                eprintln!("hoshi: failed to read the saved pull request details: {error}");
                return;
            }
        };
        state
            .pull_request_cache
            .restore_details(saved.into_iter().map(|cached| {
                let version = Version {
                    number: cached.number,
                    updated_at: cached.version,
                    checks: None,
                };
                (cached.thread_id, version, cached.detail)
            }));
    });
}

fn refresh_branches(state: Weak<Mutex<State>>, thread_ids: Vec<String>) {
    if thread_ids.is_empty() {
        return;
    }
    thread::spawn(move || read_branches(&state, &thread_ids));
}

/// Ends, now and then, the processes kept between turns that went quiet for too long.
fn end_idle_lingering(state: Weak<Mutex<State>>) {
    thread::spawn(move || {
        loop {
            thread::sleep(IDLE_LINGERING_CHECK);
            let Some(state) = state.upgrade() else {
                return;
            };
            lock(&state).close_idle_lingering(SystemTime::now());
        }
    });
}

fn local_default_branch(dir: &str) -> Option<String> {
    let branch = diff::default_branch(dir).ok()?;
    Some(branch.strip_prefix("origin/").unwrap_or(&branch).to_owned())
}

fn read_branches(state: &Weak<Mutex<State>>, thread_ids: &[String]) {
    for thread_id in thread_ids {
        let Some(shared) = state.upgrade() else {
            return;
        };
        loop {
            let (cwd, old_branch, check_return, dir_guard) = {
                let state = lock(&shared);
                let Some(cwd) = state.model.thread_cwd(thread_id).map(str::to_owned) else {
                    break;
                };
                let Some(thread) = state.model.thread(thread_id) else {
                    break;
                };
                let normalized = git::normalize(&cwd);
                if thread.worktree_released
                    || state.thread_ops.contains_key(thread_id)
                    || state.folder_ops.contains(&normalized)
                {
                    break;
                }
                let old_branch = thread.branch.clone();
                let is_root = thread.worktree_path.is_none();
                let has_finished_pr = state
                    .pull_requests
                    .get(thread_id)
                    .is_some_and(|pr| pr.state.is_finished());
                let check_return = is_root && (old_branch.is_some() || has_finished_pr);
                let Ok(dir_guard) = git::use_normalized_dir(&normalized) else {
                    break;
                };
                (cwd, old_branch, check_return, dir_guard)
            };
            let Ok(branch) = git::read_current_branch(&cwd) else {
                drop(dir_guard);
                break;
            };
            let (old_deleted, default_branch) = if check_return && old_branch != branch {
                let old_deleted = old_branch
                    .as_deref()
                    .is_some_and(|old| git::branch_missing(&cwd, old));
                (old_deleted, local_default_branch(&cwd))
            } else {
                (false, None)
            };
            drop(dir_guard);
            let plan = lock(&shared).plan_branch_read(
                thread_id,
                &cwd,
                old_branch.as_deref(),
                branch,
                old_deleted,
                default_branch,
            );
            match plan {
                state::BranchRead::Retry => continue,
                state::BranchRead::Done => break,
                state::BranchRead::CheckPullRequest(check) => {
                    let state = state.clone();
                    let thread_id = thread_id.clone();
                    thread::spawn(move || {
                        verify_branch_pull_request(state, thread_id, cwd, check);
                    });
                    break;
                }
            }
        }
    }
}

fn verify_branch_pull_request(
    state: Weak<Mutex<State>>,
    thread_id: String,
    cwd: String,
    check: state::BranchPullRequestCheck,
) {
    let result = match check.number {
        Some(number) => check
            .forge
            .pull_request(&check.repository, number)
            .map(Some),
        None => check
            .forge
            .pull_request_for_branch(&check.repository, &check.old),
    };
    let old_deleted = git::branch_missing(&cwd, &check.old);
    let current_branch = git::read_current_branch(&cwd);
    let Some(shared) = state.upgrade() else {
        return;
    };
    let Ok(current_branch) = current_branch else {
        let mut state = lock(&shared);
        if state.branch_checks.get(&thread_id) == Some(&(check.old, check.new, check.generation)) {
            state.branch_checks.remove(&thread_id);
        }
        return;
    };
    let retry = !lock(&shared).finish_branch_pull_request_check(
        &thread_id,
        &cwd,
        check,
        old_deleted,
        current_branch,
        result,
    );
    if retry {
        read_branches(&state, std::slice::from_ref(&thread_id));
    }
}

/// How long a request for the files waits on a read already on its way.
const FILES_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
const FILES_WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(40);

/// Reads a pull request's detail off the lock, caches and saves it, and tells the UI.
fn read_detail(state: Weak<Mutex<State>>, thread_id: String, version: Version, identity: Arc<()>) {
    thread::spawn(move || {
        let Some(shared) = state.upgrade() else {
            return;
        };
        loop {
            let target = lock(&shared).pull_request_target_of(&thread_id);
            let result = target.and_then(|(forge, repository)| {
                forge
                    .pull_request_detail(&repository, version.number)
                    .inspect_err(|error| {
                        eprintln!(
                            "hoshi: couldn't read pull request #{}: {error}",
                            version.number
                        );
                    })
                    .ok()
            });
            let mut state = lock(&shared);
            if !state.pull_request_cache.is_current(&thread_id, &identity) {
                return;
            }
            let read = result.clone().map(|detail| (version.clone(), detail));
            let (shown, again) =
                state
                    .pull_request_cache
                    .finish_detail(&thread_id, read, Instant::now());
            if let Some(detail) = &result {
                let cached = CachedPullRequestDetail {
                    thread_id: thread_id.clone(),
                    number: version.number,
                    version: version.updated_at.clone(),
                    detail: detail.clone(),
                };
                if let Err(error) = state.store.save_pull_request_detail(&cached) {
                    eprintln!("hoshi: failed to save a pull request detail: {error}");
                }
            }
            (state.notify)(Notification::PullRequestDetail(ThreadPullRequestDetail {
                thread_id: thread_id.clone(),
                detail: result.and(shown),
            }));
            if !again {
                return;
            }
        }
    });
}

/// Reads a pull request's files off the lock and caches them with their patches.
fn read_files(
    state: &Weak<Mutex<State>>,
    thread_id: &str,
    version: Version,
    identity: Arc<()>,
) -> Option<Vec<DiffFile>> {
    let shared = state.upgrade()?;
    let target = lock(&shared).pull_request_target_of(thread_id);
    let files = target.and_then(|(forge, repository)| {
        forge
            .pull_request_files(&repository, version.number)
            .inspect_err(|error| {
                eprintln!(
                    "hoshi: couldn't read the files of #{}: {error}",
                    version.number
                );
            })
            .ok()
    });
    let listed = files
        .as_ref()
        .map(|files| files.iter().map(|file| file.file.clone()).collect());
    let read = files.map(|files| (version, files));
    let mut state = lock(&shared);
    if !state.pull_request_cache.is_current(thread_id, &identity) {
        return None;
    }
    state
        .pull_request_cache
        .finish_files(thread_id, read, Instant::now());
    listed
}

/// Reads due pull requests every few seconds, one at a time, off the lock.
fn sync_pull_requests(state: Weak<Mutex<State>>) {
    let (wake, woken) = mpsc::channel();
    if let Some(shared) = state.upgrade() {
        lock(&shared).sync_wake = Some(wake);
    }
    thread::spawn(move || {
        let mut swept = Instant::now();
        loop {
            if let Err(mpsc::RecvTimeoutError::Disconnected) =
                woken.recv_timeout(pull_requests::TICK)
            {
                return;
            }
            while woken.try_recv().is_ok() {}
            let Some(shared) = state.upgrade() else {
                return;
            };
            if swept.elapsed() >= SECRETS_SWEPT_EVERY {
                swept = Instant::now();
                let (secrets, images) = {
                    let state = lock(&shared);
                    (state.secrets_dir.clone(), state.comment_images_dir.clone())
                };
                secret_requests::forget_old(&secrets);
                issues::sweep(&images);
            }
            lock(&shared).compact_idle_threads(unix_millis());
            lock(&shared).start_waiting_switches();
            lock(&shared).resume_limited_threads(unix_millis());
            let projects = lock(&shared).projects_to_sync();
            for project in projects {
                refresh_project_origin(&shared, &project, false);
            }
            lock(&shared).deliver_all_pending_wakes();
            let jobs = lock(&shared).due_pull_request_jobs();
            let mut reads = HashMap::new();
            for (job, revision) in &jobs {
                let result = job.read_once(&mut reads);
                let confirmed_none = matches!(result, Ok(None));
                let (revision, watch) = {
                    let mut state = lock(&shared);
                    let Some(revision) = state.apply_pull_request_sync(job, *revision, result)
                    else {
                        continue;
                    };
                    (revision, state.watch_due(&job.thread_id))
                };
                if let Some((pull_request, viewer)) = watch {
                    let viewer = viewer.or_else(|| job.forge.viewer().ok());
                    match job
                        .forge
                        .pull_request_detail(&job.repository, pull_request.number)
                    {
                        Ok(detail) => {
                            refresh_thread_origin(&shared, &job.thread_id);
                            let mut state = lock(&shared);
                            if state.pull_requests.revision(&job.thread_id) != revision {
                                continue;
                            }
                            state.observe_watch(
                                &job.thread_id,
                                job.repository.forge,
                                &pull_request,
                                &detail,
                                viewer,
                            )
                        }
                        Err(error) => {
                            eprintln!("hoshi: couldn't read a watched pull request: {error}")
                        }
                    }
                }
                let PullRequestSource::Branch(branch) = &job.source else {
                    continue;
                };
                let maybe_reconcile = lock(&shared).deleted_root_branch_after_sync(
                    &job.thread_id,
                    branch,
                    confirmed_none,
                );
                if let Some((root, head, replace_with)) = maybe_reconcile
                    && git::branch_missing(&root, &head)
                {
                    let mut state = lock(&shared);
                    if state.pull_requests.revision(&job.thread_id) == revision
                        && state.model.thread(&job.thread_id).is_some_and(|thread| {
                            thread.worktree_path.is_none()
                                && thread.branch.as_deref() == Some(head.as_str())
                        })
                    {
                        match replace_with {
                            None => state.commit_branch_cleared(&job.thread_id),
                            Some(next) => state.commit_branch_read(&job.thread_id, Some(next)),
                        }
                    }
                }
            }
        }
    });
}

fn slug(title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "project".to_owned()
    } else {
        slug.to_owned()
    }
}

/// Starts a turn on `runs_on`, or on what its thread is set to. `from_user` when the user
/// wrote its prompt, not an agent or hoshi.
fn start_turn(
    state: &mut State,
    thread_id: &str,
    turn_id: &str,
    prompt: String,
    attachments: Vec<MessageAttachment>,
    runs_on: Option<RunsOn>,
    from_user: bool,
) {
    state.idle_compactions.remove(thread_id);
    let Some(provider) = state
        .model
        .thread(thread_id)
        .map(|thread| thread.provider.clone())
    else {
        return;
    };
    let Some(adapter) = state.adapter_for(&provider) else {
        state.receive(
            thread_id,
            turn_id,
            turn_failed(TurnFailure::ProviderDisabled),
        );
        return;
    };
    let Some(cwd) = state.cwd(thread_id) else {
        let failure = TurnFailure::SpawnFailed {
            detail: format!("thread {thread_id} has no folder to run in"),
        };
        state.receive(thread_id, turn_id, turn_failed(failure));
        return;
    };
    let folder = git::normalize(&cwd);
    let waits_for = if state.folder_ops.contains(&folder) {
        Some(folder)
    } else {
        state.updating.contains(&provider).then(|| provider.clone())
    };
    if let Some(waits_for) = waits_for {
        let runs_on = runs_on.or_else(|| state.model.thread(thread_id).map(RunsOn::of));
        let Some(runs_on) = runs_on else {
            return;
        };
        state.parked.entry(waits_for).or_default().push(ParkedTurn {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            prompt,
            attachments,
            runs_on,
            from_user,
        });
        state.refresh_keep_awake();
        return;
    }
    // Turns hoshi starts itself, such as a task's answer, come here without the restore a
    // message from the user goes through.
    if let Err(error) = state.restore_worktree(thread_id) {
        let failure = TurnFailure::SpawnFailed {
            detail: error.to_string(),
        };
        state.receive(thread_id, turn_id, turn_failed(failure));
        return;
    }
    let prompt = state.carry_cut_work(thread_id, turn_id, prompt, !attachments.is_empty());
    let Some(runs_on) = runs_on.or_else(|| state.model.thread(thread_id).map(RunsOn::of)) else {
        return;
    };
    let prepared = match state.prepare_handoff(
        thread_id,
        turn_id,
        &prompt,
        &attachments,
        runs_on.model.as_deref(),
        adapter.as_ref(),
    ) {
        Ok(prepared) => prepared,
        Err(failure) => {
            state.receive(thread_id, turn_id, turn_failed(failure));
            return;
        }
    };
    let (fork_from, context, handoff) = match prepared {
        Some(prepared) => (prepared.fork_from, prepared.context, Some(prepared.handoff)),
        None => (None, None, None),
    };
    let project_for_origin = state
        .model
        .thread(thread_id)
        .and_then(|thread| thread.project_id.clone());
    if let Some(project_id) = project_for_origin {
        if !state.origins_read.contains_key(&project_id) {
            state.read_project_origin(&project_id);
        } else if state.origin_is_stale(thread_id) {
            let this = state.this.clone();
            thread::spawn(move || {
                if let Some(shared) = this.upgrade() {
                    refresh_project_origin(&shared, &project_id, false);
                }
            });
        }
    }
    state.agent_starts(thread_id);
    let Some(thread) = state.model.thread(thread_id) else {
        return;
    };
    let attachments = state.turn_attachments(attachments);
    let earlier_media = state.earlier_media(thread_id, &attachments);
    let depth = state.depth(thread_id);
    let mcp = state
        .mcp
        .as_ref()
        .filter(|_| depth < delegation::MAX_DEPTH)
        .and_then(|server| {
            Some(hoshi_providers::McpServer {
                url: server.url.clone(),
                authorization: format!("Bearer {}", server.token_for(thread_id)?),
            })
        });
    let bitbucket = state.opens_pull_requests(thread_id);
    let instructions = mcp.as_ref().map(|_| {
        delegation::instructions(
            depth,
            thread.project_id.is_some(),
            bitbucket,
            state.issues.account().is_some(),
            state.browser.agent_access,
        )
    });
    let compacting = hoshi_core::is_compact_message(&prompt, !attachments.is_empty());
    let suggests = from_user && !compacting && state.suggests_prompts;
    let mut request = TurnRequest {
        cwd: cwd.to_owned(),
        prompt,
        attachments,
        earlier_media,
        resume_session_id: thread.session_id.clone(),
        resume_session_at: thread.resume_at.clone(),
        fork_session: false,
        handoff: context,
        effort: state
            .known_models(&provider)
            .map_or(runs_on.effort, |catalog| {
                taken_effort(&catalog, runs_on.model.as_deref(), runs_on.effort)
            }),
        model: runs_on.model,
        fast_mode: runs_on.fast_mode,
        ultracode: runs_on.ultracode,
        access_mode: thread.access_mode,
        plan_mode: thread.plan_mode,
        mcp,
        instructions,
        subagent_effort: state.subagent_effort,
        environment: servers::agent_environment(thread_id),
        prompt_suggestions: match (state.suggests_prompts, suggests) {
            (_, true) => PromptSuggestions::AfterTurn,
            (true, false) if depth == 0 => PromptSuggestions::NotNow,
            _ => PromptSuggestions::Off,
        },
    };
    if let Some((session, cursor)) = fork_from {
        request.resume_session_id = Some(session);
        request.resume_session_at = Some(cursor);
        request.fork_session = true;
    }
    let modes = thread_tools::Modes {
        access: request.access_mode,
        plan: request.plan_mode,
    };
    let delivers_inline = request.handoff.is_some() && !adapter.injects_context();
    let resumed = request
        .resume_session_id
        .as_deref()
        .filter(|_| !request.fork_session);
    state.note_resumed_session(thread_id, resumed);
    let (workspace, checkpointed) = state.turn_workspace(thread_id, turn_id, &cwd);
    state.close_lingering_if_idle(thread_id, SystemTime::now());
    if let Some(lingering) = state.lingering.remove(thread_id) {
        let outdated = state.outdated_processes.contains(thread_id);
        let continued = if outdated {
            Err(ProcessMisfit::Environment)
        } else {
            lingering.running.continue_with(&request)
        };
        let Err(misfit) = continued else {
            let background = if lingering.ended {
                state.clear_background(thread_id, lingering.background.as_ref());
                None
            } else {
                state.resumed_background(lingering.background)
            };
            let turn = Turn {
                id: turn_id.to_owned(),
                process: lingering.process,
                running: lingering.running,
                workspace,
                checkpointed,
                arrivals: 0,
                questions: Default::default(),
                cursor: None,
                background,
                compacting,
                suggests,
                handoff,
                owes_answer: lingering.owes_answer,
                modes,
                startup: None,
                answered: false,
            };
            state.turns.insert(thread_id.to_owned(), turn);
            state.refresh_keep_awake();
            if delivers_inline {
                state.handoff_delivered(thread_id, turn_id, false);
            }
            return;
        };
        eprintln!("hoshi: the kept {provider} process can't take the next turn: {misfit:?}");
        // Refused over its instructions, its commands ended and only word of it is to arrive.
        if misfit != ProcessMisfit::Instructions
            && (lingering.runs_background_work() || (outdated && lingering.running.awaits_work()))
            && lingering.running.lingers()
        {
            state.lingering.insert(thread_id.to_owned(), lingering);
            state.abandon_handoff(handoff);
            let refused = turn_failed(TurnFailure::BackgroundWorkRunning {
                misfit: Some(misfit),
            });
            state.receive(thread_id, turn_id, refused);
            return;
        }
        state.end_lingering(thread_id, lingering);
    }
    state.outdated_processes.remove(thread_id);
    state.processes += 1;
    let process = state.processes;
    let weak: Weak<Mutex<State>> = state.this.clone();
    let sink_thread = thread_id.to_owned();
    let sink = Box::new(move |output| {
        if let Some(shared) = weak.upgrade() {
            lock(&shared).receive_from(&sink_thread, process, output);
        }
    });
    match adapter.start_turn(request, sink) {
        Ok(running) => {
            let startup = running.startup();
            let turn = Turn {
                id: turn_id.to_owned(),
                process,
                running,
                workspace,
                checkpointed,
                arrivals: 0,
                questions: Default::default(),
                cursor: None,
                background: None,
                compacting,
                suggests,
                handoff,
                owes_answer: false,
                modes,
                startup: None,
                answered: false,
            };
            state.turns.insert(thread_id.to_owned(), turn);
            state.set_startup(thread_id, startup);
            state.refresh_keep_awake();
            if delivers_inline {
                state.handoff_delivered(thread_id, turn_id, false);
            }
        }
        Err(failure) => {
            state.abandon_handoff(handoff);
            state.receive(thread_id, turn_id, turn_failed(failure));
        }
    }
}

/// Checks the enabled providers' CLIs, or only `only`'s. Skipped while an update or
/// another check runs.
fn check_provider_versions(state: &Mutex<State>, maintenance: &Mutex<()>, only: Option<&str>) {
    let _checking = match maintenance.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    let adapters: Vec<_> = lock(state)
        .adapters
        .iter()
        .filter(|adapter| only.is_none_or(|provider| adapter.provider() == provider))
        .cloned()
        .collect();
    for adapter in adapters {
        let provider = adapter.provider();
        adapter.forget_version();
        let Some(installation) = adapter.installation() else {
            continue;
        };
        let mut state = lock(state);
        if !state.is_current_adapter(&adapter) {
            continue;
        }
        if provider == DEFAULT_PROVIDER {
            state.provider_version_checked_at = Some(Instant::now());
        }
        let update = state
            .provider_versions
            .get(provider)
            .map(|known| known.update.clone())
            .unwrap_or_default();
        state.keep_provider_version(&adapter, &installation, update);
    }
}

/// How an update ended.
struct UpdateEnd {
    /// The adapter it ran with.
    adapter: Arc<dyn ProviderAdapter>,
    /// `None` when it never got to look at the CLI.
    installation: Option<Installation>,
    update: ProviderUpdate,
    /// Read again once the CLI was touched, with the account check that was the latest then.
    account: Option<(Option<u64>, ProviderAccountStatus)>,
}

/// What is done to a provider's CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Upkeep {
    Update,
    /// Installs hoshi's copy again, or over the user's.
    Reinstall,
    /// Removes hoshi's copy.
    Remove,
}

#[cfg(test)]
fn update_provider(state: &Arc<Mutex<State>>, maintenance: &Mutex<()>, provider: &str) {
    keep_provider(state, maintenance, provider, Upkeep::Update);
}

/// Updates a provider [`State::begin_update`] marked, then lets its turns start again. The mark
/// goes before the end is told, so whoever reads the models then reads the updated CLI's.
fn keep_provider(
    state: &Arc<Mutex<State>>,
    maintenance: &Mutex<()>,
    provider: &str,
    upkeep: Upkeep,
) {
    let end = run_provider_update(state, maintenance, provider, upkeep);
    end_upkeep(state, provider, end).run(state, maintenance, provider);
}

/// What is left to do once an upkeep's end is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterUpkeep {
    Nothing,
    /// The adapter it ran with was replaced, so the new one's CLI and account are checked.
    CheckReplacement,
    /// Runs the account check the upkeep held back.
    HeldCheck(u64),
}

impl AfterUpkeep {
    fn run(self, state: &Arc<Mutex<State>>, maintenance: &Mutex<()>, provider: &str) {
        match self {
            Self::Nothing => {}
            Self::CheckReplacement => {
                check_provider_versions(state, maintenance, Some(provider));
                check_provider_account(state, provider);
            }
            Self::HeldCheck(check) => run_account_check(state, provider, check),
        }
    }
}

/// Keeps how an upkeep of `provider` ended, as long as the adapter it ran with is still enabled,
/// and lets its turns start again.
fn end_upkeep(state: &Mutex<State>, provider: &str, end: Option<UpdateEnd>) -> AfterUpkeep {
    let mut state = lock(state);
    state.updating.remove(provider);
    let held = state
        .held_account_checks
        .remove(provider)
        .filter(|check| state.account_checks.get(provider) == Some(check));
    let mut after = held.map_or(AfterUpkeep::Nothing, AfterUpkeep::HeldCheck);
    if let Some(end) = end {
        if state.is_current_adapter(&end.adapter) {
            match end.installation {
                Some(installation) => {
                    state.keep_provider_version(&end.adapter, &installation, end.update);
                }
                None => state.set_provider_update(provider, end.update),
            }
            if let Some((check, account)) = end.account
                && state.account_checks.get(provider).copied() == check
            {
                // A held check was asked for after every check that started before.
                if held.is_none() {
                    state.next_account_check(provider);
                }
                state.usage_failed_at.remove(provider);
                state.provider_accounts.insert(provider.to_owned(), account);
                state.notify_providers();
            }
        } else if state.adapter_for(provider).is_some() {
            state.set_provider_update(provider, end.update);
            after = AfterUpkeep::CheckReplacement;
        }
    }
    state.start_parked(provider);
    after
}

/// Checks again, in the background, whether `provider` is installed and signed in. Only the
/// latest check counts; one asked for while the provider's CLI is updated runs once it ends.
fn check_provider_account(state: &Arc<Mutex<State>>, provider: &str) {
    let started = {
        let mut state = lock(state);
        let check = state.next_account_check(provider);
        start_account_check(&mut state, provider, check).map(|adapter| (check, adapter))
    };
    if let Some((check, adapter)) = started {
        spawn_account_check(state, provider, check, adapter);
    }
}

/// Runs account check `check` of `provider`, unless a later one took its place; held back
/// while the provider's CLI is updated.
fn run_account_check(state: &Arc<Mutex<State>>, provider: &str, check: u64) {
    let adapter = start_account_check(&mut lock(state), provider, check);
    if let Some(adapter) = adapter {
        spawn_account_check(state, provider, check, adapter);
    }
}

/// The adapter account check `check` of `provider` asks, if it is still the latest and the
/// provider's CLI is not being updated; while it is, the check is held until the update ends.
fn start_account_check(
    state: &mut State,
    provider: &str,
    check: u64,
) -> Option<Arc<dyn ProviderAdapter>> {
    if state.account_checks.get(provider) != Some(&check) {
        return None;
    }
    if state.updating.contains(provider) {
        state.held_account_checks.insert(provider.to_owned(), check);
        return None;
    }
    state.adapter_for(provider)
}

fn spawn_account_check(
    state: &Arc<Mutex<State>>,
    provider: &str,
    check: u64,
    adapter: Arc<dyn ProviderAdapter>,
) {
    let state = Arc::downgrade(state);
    let provider = provider.to_owned();
    thread::spawn(move || {
        adapter.forget_version();
        let status = adapter.account_status();
        let Some(state) = state.upgrade() else {
            return;
        };
        let mut state = lock(&state);
        let current = state.account_checks.get(&provider) == Some(&check)
            && !state.updating.contains(&provider)
            && state.is_current_adapter(&adapter);
        if current {
            if status == ProviderAccountStatus::Ready {
                state.usage_failed_at.remove(&provider);
            }
            state.provider_accounts.insert(provider, status);
            state.notify_providers();
        }
    });
}

/// Turns spawn the CLI the update replaces, so it refuses while any runs.
fn run_provider_update(
    state: &Mutex<State>,
    maintenance: &Mutex<()>,
    provider: &str,
    upkeep: Upkeep,
) -> Option<UpdateEnd> {
    let _updating = maintenance
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (adapter, turns_running) = {
        let state = lock(state);
        let busy = state.turns.keys().any(|thread_id| {
            state
                .model
                .thread(thread_id)
                .is_none_or(|thread| thread.provider == provider)
        }) || state.keeps_agents_busy(provider);
        (state.adapter_for(provider), busy)
    };
    let adapter = adapter?;
    let ended = |installation, update| {
        Some(UpdateEnd {
            adapter: adapter.clone(),
            installation,
            update,
            account: None,
        })
    };
    let failed = |reason| ProviderUpdate::Failed {
        reason,
        output: None,
    };
    if turns_running {
        return ended(None, failed(ProviderUpdateFailure::TurnsRunning));
    }
    let before = if upkeep == Upkeep::Remove {
        None
    } else {
        let Some(before) = adapter.installation() else {
            return ended(None, failed(ProviderUpdateFailure::Unsupported));
        };
        let Some(updater) = before.updater.clone() else {
            return ended(Some(before), failed(ProviderUpdateFailure::Unsupported));
        };
        if upkeep == Upkeep::Update
            && before.installed.is_some()
            && before.latest.is_some()
            && !before.update_available()
        {
            return ended(Some(before), ProviderUpdate::Idle);
        }
        Some((before, updater))
    };
    let leaving = {
        let mut state = lock(state);
        state.close_lingering_of(provider);
        state.leaving_all()
    };
    adapter.end_idle_processes();
    leaving.wait(&[]);
    let result = match &before {
        None => adapter.remove_installation(),
        Some((_, updater)) => {
            let options = Arc::new(UpdateOptions {
                reinstall: upkeep == Upkeep::Reinstall,
                ..UpdateOptions::default()
            });
            lock(state)
                .update_options
                .insert(provider.to_owned(), options.clone());
            let result = install(state, provider, updater, &options);
            lock(state).update_options.remove(provider);
            result
        }
    };
    adapter.forget_version();
    if upkeep == Upkeep::Remove {
        adapter.invalidate_models();
        lock(state).forget_models(provider);
    } else {
        adapter.cli_changed();
    }
    let before = before.map(|(before, _)| before);
    let after = adapter.installation().or(before);
    let check = lock(state).account_checks.get(provider).copied();
    let account = Some((check, adapter.account_status()));
    let update = match result {
        Err(failure) => ProviderUpdate::Failed {
            reason: failure.reason,
            output: failure.output,
        },
        Ok(()) if upkeep == Upkeep::Remove => ProviderUpdate::Idle,
        Ok(())
            if after
                .as_ref()
                .is_none_or(|after| after.update_available() || after.installed.is_none()) =>
        {
            ProviderUpdate::Unchanged
        }
        Ok(()) => ProviderUpdate::Succeeded,
    };
    Some(UpdateEnd {
        adapter,
        installation: after,
        update,
        account,
    })
}

/// Runs `updater`, telling how it goes as the provider's update.
fn install(
    state: &Mutex<State>,
    provider: &str,
    updater: &Updater,
    options: &UpdateOptions,
) -> Result<(), hoshi_providers::UpdateFailure> {
    let mut notified_at: Option<Instant> = None;
    let mut shown_step = None;
    run_update(updater, options, |progress| {
        let (line, step) = match progress {
            UpdateProgress::Line(line) => (Some(line), None),
            UpdateProgress::Step(step) => (None, Some(step)),
        };
        let next_step = step.is_some_and(|step| {
            shown_step
                .is_none_or(|shown| std::mem::discriminant(&shown) != std::mem::discriminant(&step))
        });
        if next_step || notified_at.is_none_or(|at| at.elapsed() >= UPDATE_PROGRESS_EVERY) {
            notified_at = Some(Instant::now());
            shown_step = step.or(shown_step);
            lock(state).set_provider_update(provider, ProviderUpdate::Running { line, step });
        }
    })
}

/// Checks again every few hours, for as long as the engine lives.
fn watch_provider_version(state: Weak<Mutex<State>>, maintenance: Arc<Mutex<()>>) {
    thread::spawn(move || {
        loop {
            thread::sleep(PROVIDER_VERSION_CHECK_EVERY);
            let Some(state) = state.upgrade() else {
                return;
            };
            check_provider_versions(&state, &maintenance, None);
        }
    });
}

/// One lock per provider, held while it is asked for its limits.
type UsageProbes = Mutex<HashMap<String, Arc<Mutex<()>>>>;

fn check_usage_limits(
    state: &Mutex<State>,
    probes: &UsageProbes,
    provider: &str,
    force: bool,
) -> Option<UsageLimits> {
    let requested_at = Instant::now();
    let probe = hold(probes).entry(provider.to_owned()).or_default().clone();
    let _probing = hold(&probe);
    let adapter = {
        let state = lock(state);
        let fresh_for = state
            .adapter_for(provider)
            .map_or(USAGE_LIMITS_FRESH_FOR, |adapter| {
                adapter.usage_limits_fresh_for()
            });
        let fresh = |at: Option<&Instant>| {
            at.is_some_and(|at| {
                if force {
                    *at >= requested_at
                } else {
                    at.elapsed() < fresh_for
                }
            })
        };
        if fresh(state.usage_checked_at.get(provider)) {
            return state.usage_limits.get(provider).cloned();
        }
        if fresh(state.usage_failed_at.get(provider)) {
            return None;
        }
        if state.updating.contains(provider) {
            return state.usage_limits.get(provider).cloned();
        }
        state.adapter_for(provider)?
    };
    let limits = adapter.usage_limits();
    let mut state = lock(state);
    if !state
        .adapter_for(provider)
        .is_some_and(|current| Arc::ptr_eq(&current, &adapter))
    {
        return limits;
    }
    let Some(limits) = limits else {
        state
            .usage_failed_at
            .insert(provider.to_owned(), Instant::now());
        return None;
    };
    state.usage_failed_at.remove(provider);
    state
        .usage_checked_at
        .insert(provider.to_owned(), Instant::now());
    state.keep_usage_limits(provider, limits.clone());
    Some(limits)
}

/// `effort` when the model `catalog` runs for `model` takes it, else that model's default, as
/// a turn's history records it.
fn taken_effort(
    catalog: &ProviderModels,
    model: Option<&str>,
    effort: Option<hoshi_core::Effort>,
) -> Option<hoshi_core::Effort> {
    let effort = effort?;
    let model = model.or(catalog.default_model.as_deref());
    match catalog
        .models
        .iter()
        .find(|known| Some(known.slug.as_str()) == model)
    {
        Some(known) if !known.efforts.contains(&effort) => known.default_effort,
        _ => Some(effort),
    }
}

/// How many forks back a fork's history is followed to find what a turn ran on.
const MAX_FORK_DEPTH: usize = 8;

/// `choice` with the model and effort `catalog` runs for its defaults: the catalog's default
/// model, and the model's default effort when it was none or, unless `recorded` as what a
/// turn ran on, one the model doesn't take.
fn name_choice(choice: &mut ModelChoice, catalog: &ProviderModels, recorded: bool) {
    if choice.model.is_none() {
        choice.model.clone_from(&catalog.default_model);
    }
    let Some(model) = catalog
        .models
        .iter()
        .find(|model| Some(&model.slug) == choice.model.as_ref())
    else {
        return;
    };
    let taken = |effort: hoshi_core::Effort| recorded || model.efforts.contains(&effort);
    if !choice.effort.is_some_and(taken) {
        choice.effort = model.default_effort;
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    hold(state)
}

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn unix_millis() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

/// The API key Antigravity signs in with, kept in the system's credential store.
pub fn antigravity_api_key() -> Option<String> {
    secrets::read(SecretKey::AntigravityApiKey)
}

/// GitHub through its CLI's account, Bitbucket Cloud through the API token kept in the
/// system's credential store.
pub fn default_forges() -> Vec<Arc<dyn Forge>> {
    vec![
        Arc::new(GitHub::with_cli_credentials()),
        Arc::new(Bitbucket::new(|| {
            BitbucketCredentials::decode(&secrets::read(SecretKey::Bitbucket)?)
        })),
    ]
}

fn forge_error(error: ForgeError) -> CommandError {
    match error {
        ForgeError::Unauthorized => CommandError::ForgeUnauthorized,
        ForgeError::RateLimited { .. } => CommandError::ForgeRateLimited,
        ForgeError::NotFound => CommandError::ForgeUnavailable,
        ForgeError::Rejected(detail)
        | ForgeError::Conflict(detail)
        | ForgeError::Forbidden {
            message: detail, ..
        } => CommandError::ForgeRejected { detail },
        ForgeError::SameName(name) => CommandError::ReviewersNamedAlike { name },
        ForgeError::UnknownReviewers => CommandError::UnknownReviewers,
        ForgeError::AuthorAsReviewer => CommandError::AuthorAsReviewer,
        ForgeError::Network(detail) | ForgeError::Unexpected(detail) => {
            CommandError::ForgeUnreachable { detail }
        }
    }
}

fn internal(error: StoreError) -> CommandError {
    CommandError::Internal {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests;
