use crate::{
    BackgroundTask, ContextUsage, ItemContent, StartupPhase, Task, ToolDetail, TurnOutcome,
    UsageLimits,
};

/// What a provider adapter reports while it runs a turn, in provider-neutral terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderOutput {
    SessionStarted {
        session_id: String,
    },
    /// How far the provider got before the turn's first output, where it tells: `None` once
    /// it is up and only the model's answer is awaited.
    Startup {
        phase: Option<StartupPhase>,
    },
    /// Streaming text for an assistant message that is still being written.
    TextDelta {
        item_id: String,
        delta: String,
    },
    /// Streaming text of the model's reasoning that is still being written.
    ReasoningDelta {
        item_id: String,
        delta: String,
    },
    /// A tool's output so far while it runs, replacing what was reported before. Its final
    /// output comes with `ToolCallCompleted`.
    ToolOutput {
        item_id: String,
        output: String,
    },
    /// The model's reasoning before it answers or calls a tool, as the provider shows it.
    Reasoning {
        item_id: String,
        text: String,
    },
    AssistantMessage {
        item_id: String,
        text: String,
    },
    /// Where the agent's session works: reported as a turn starts, and again whenever the
    /// agent moves, such as into a worktree.
    WorkingDirectory {
        path: String,
    },
    /// The model began writing a call to `name`; it starts, with its input, once written.
    ToolCallWriting {
        item_id: String,
        name: String,
    },
    ToolCallStarted {
        item_id: String,
        name: String,
        input: String,
    },
    ToolCallCompleted {
        item_id: String,
        output: String,
        is_error: bool,
        detail: Option<ToolDetail>,
    },
    /// What a running call did so far, such as the model a subagent runs on; replaces what
    /// was reported before.
    ToolCallDetail {
        item_id: String,
        detail: ToolDetail,
    },
    /// What a subagent did, which the agent's `tool_use_id` call started. Only its messages,
    /// reasoning and tool calls are kept.
    Subagent {
        tool_use_id: String,
        output: Box<ProviderOutput>,
    },
    /// The agent's whole task list, after it changed.
    TaskList {
        tasks: Vec<Task>,
    },
    /// The agent waits for the user: `content` is an approval, questions or a proposed plan,
    /// pending.
    RequestOpened {
        request_id: String,
        content: ItemContent,
    },
    /// The agent stopped waiting for an answer to the request.
    RequestWithdrawn {
        request_id: String,
    },
    /// The user stopped the call before it finished, as a subagent stopped on its own.
    /// Follows its `ToolCallCompleted`.
    ToolCallStopped {
        item_id: String,
    },
    /// After each model call of the thread's own agent, not its subagents.
    ContextUsage(ContextUsage),
    /// The thread's cached context usage is no longer known, as after a compaction whose
    /// provider reports no post-compaction token count.
    ContextUsageCleared,
    /// Plan limits the provider reported mid-turn; may cover only some windows.
    UsageLimits(UsageLimits),
    /// A task that ran in the background ended, and the agent's next run answers it.
    /// `tool_use_id` is the call that started it, when one did.
    BackgroundTaskEnded {
        task_id: String,
        tool_use_id: Option<String>,
        failed: bool,
    },
    /// The commands the agent left running in the background, whenever they change or a run
    /// starts or ends beside them. The turn waits only for those the agent said it awaits;
    /// the others outlive it. `waiting` when no run goes on: the turn only waits.
    BackgroundTasks {
        tasks: Vec<BackgroundTask>,
        waiting: bool,
    },
    /// The agent answered, but its turn goes on: a background task that ended or a message
    /// it took in starts another run. `run` counts the turn's runs from 1.
    RunEnded {
        run: u32,
    },
    /// The agent began compacting its conversation into a summary, as `/compact` asks.
    CompactionStarted {
        id: Option<String>,
    },
    /// The conversation was compacted; `before_tokens` and `after_tokens` are set when the
    /// provider reports them.
    CompactionFinished {
        id: Option<String>,
        before_tokens: Option<u64>,
        after_tokens: Option<u64>,
    },
    /// Compacting failed; `error` is the provider's own message.
    CompactionFailed {
        id: Option<String>,
        error: String,
    },
    /// The provider's session does not offer context compaction.
    CompactionUnsupported,
    /// The provider took the turn's context handoff: `injected` into its conversation as
    /// items of their own, otherwise written ahead of the message.
    ContextHandoffDelivered {
        injected: bool,
    },
    /// The provider's id for its latest message of the conversation, where a rewind can
    /// later resume it.
    ConversationCursor {
        cursor: String,
    },
    TurnCompleted {
        outcome: TurnOutcome,
    },
    /// After its turn completed, the agent went on by itself, as a command it left running in
    /// the background ended: what follows, up to the next `TurnCompleted`, is a turn of its
    /// own.
    Woke,
    /// The process a completed turn left running for its background commands ended; nothing
    /// more comes from it.
    ProcessEnded,
    /// What the user may well write next, predicted after a turn completed.
    PromptSuggestion {
        text: String,
    },
    /// The provider failed to reach the model and tries again: attempt `attempt` of
    /// `max_attempts`, the next in `retry_in_ms`. Holds until the run's next output.
    Retrying {
        attempt: u32,
        max_attempts: Option<u32>,
        retry_in_ms: Option<u64>,
        error: Option<String>,
    },
    /// Messages sent to the running turn, by message id, that the agent never read: the
    /// turn ended first.
    MessagesDropped {
        message_ids: Vec<String>,
    },
    /// The provider ran the turn on `model` rather than the one asked, for `reason`.
    ModelRerouted {
        model: String,
        reason: Option<String>,
    },
    /// An MCP server the agent was given failed to start: `name`, with the provider's
    /// `error`.
    McpServerFailed {
        name: String,
        error: String,
    },
    /// A hook the user configured for `event` stopped the turn, saying `reason`; `source` is
    /// where the hook comes from. The turn ends interrupted.
    HookStopped {
        event: String,
        source: Option<String>,
        reason: String,
    },
}
