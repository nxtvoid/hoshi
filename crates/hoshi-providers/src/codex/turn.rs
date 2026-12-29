use super::*;

/// A turn's state, shared by the thread that runs it and the one that reads the server.
pub(super) struct Turn {
    sink: Mutex<OutputSink>,
    /// Set once the thread is open.
    conversation: Mutex<Option<Conversation>>,
    pub(super) connection: Mutex<Option<Connection>>,
    pub(super) finished: AtomicBool,
    pub(super) cancelled: AtomicBool,
    requests: Mutex<HashMap<String, Pending>>,
    /// Hands the thread's turn, as it completed, to the thread that waits for it.
    ended: Mutex<Option<mpsc::Sender<Value>>>,
    /// What Codex said last went wrong, for a turn that fails: its `TurnError`.
    error: Mutex<Option<Value>>,
    /// The model call Codex retries, while no answer came.
    retry: Mutex<Option<Retry>>,
    /// Answers the plan proposal the turn waits on.
    plan_answer: Mutex<Option<(String, mpsc::Sender<RequestResponse>)>>,
    /// The limits reported last, which Codex repeats after every model call.
    limits: Mutex<Option<UsageLimits>>,
    session_approvals: Arc<Mutex<SessionApprovals>>,
    /// The access mode the turn runs in.
    access: Mutex<AccessMode>,
    /// The model the thread runs, as opening it said.
    thread_model: Mutex<Option<String>>,
    /// The catalog resolved for this server, retained for continuation turns.
    pub(super) catalog: Mutex<Catalog>,
    /// What came before the thread was open and shows once it is.
    early: Mutex<Vec<(String, Value)>>,
    /// The turn completed and the server stays, for the thread's next turn and the commands
    /// it left running.
    pub(super) lingering: AtomicBool,
    /// The thread's latest completed turn, by Codex's id.
    pub(super) completed: Mutex<Option<String>>,
    /// Until the server is shut down.
    pub(super) server: Mutex<Option<Arc<Server>>>,
    startup: Mutex<Startup>,
}

/// What a turn that gave no output yet waits on, and the step of it last told.
struct Startup {
    /// The thread's earlier conversation loads.
    resuming: bool,
    /// The thread's MCP servers still starting, by name.
    servers: HashSet<String>,
    /// The thread is open.
    open: bool,
    told: Option<StartupPhase>,
}

impl Startup {
    fn step(&self) -> Option<StartupPhase> {
        if self.resuming {
            Some(StartupPhase::Resuming)
        } else if !self.servers.is_empty() {
            Some(StartupPhase::StartingMcp)
        } else if !self.open {
            Some(StartupPhase::Starting)
        } else {
            None
        }
    }
}

/// A model call Codex retries.
pub(super) struct Retry {
    attempt: u32,
    /// When Codex last said it retries.
    since: Instant,
    /// Its `TurnError`.
    error: Value,
}

impl Turn {
    pub(super) fn new(sink: OutputSink, session_approvals: Arc<Mutex<SessionApprovals>>) -> Self {
        Self {
            sink: Mutex::new(sink),
            conversation: Mutex::default(),
            connection: Mutex::default(),
            finished: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            requests: Mutex::default(),
            ended: Mutex::default(),
            error: Mutex::default(),
            retry: Mutex::default(),
            plan_answer: Mutex::default(),
            limits: Mutex::default(),
            session_approvals,
            access: Mutex::default(),
            thread_model: Mutex::default(),
            catalog: Mutex::default(),
            early: Mutex::default(),
            lingering: AtomicBool::new(false),
            completed: Mutex::default(),
            server: Mutex::default(),
            startup: Mutex::new(Startup {
                resuming: false,
                servers: HashSet::new(),
                open: false,
                told: Some(StartupPhase::Starting),
            }),
        }
    }

    /// Changes what the turn's startup waits on, and tells the step it is at now when that
    /// is another one.
    fn startup_moved(&self, change: impl FnOnce(&mut Startup)) {
        let mut startup = lock(&self.startup);
        change(&mut startup);
        let step = startup.step();
        if startup.told != step && !self.finished.load(Ordering::SeqCst) {
            startup.told = step;
            self.emit(vec![ProviderOutput::Startup { phase: step }]);
        }
    }

    /// A server of the thread's started, or is done starting. Once a turn runs Codex may
    /// answer without them, so none counts as starting then.
    fn server_starting(&self, params: &Value) {
        let (Some(thread), Some(name)) = (params["threadId"].as_str(), params["name"].as_str())
        else {
            return;
        };
        if self.thread_id().is_some_and(|own| own != thread) {
            return;
        }
        let running = self.running().is_some();
        self.startup_moved(|startup| {
            if params["status"] == "starting" && !running {
                startup.servers.insert(name.to_owned());
            } else if running {
                startup.servers.clear();
            } else {
                startup.servers.remove(name);
            }
        });
    }

    pub(super) fn emit(&self, outputs: Vec<ProviderOutput>) {
        if outputs.is_empty() {
            return;
        }
        let mut sink = lock(&self.sink);
        if self.finished.load(Ordering::SeqCst) {
            return;
        }
        for output in outputs {
            sink(output);
        }
    }

    /// Ends the turn once.
    pub(super) fn finish(&self, outcome: TurnOutcome) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        lock(&self.sink)(ProviderOutput::TurnCompleted { outcome });
    }

    /// Ends the turn once it ran. A turn that completed keeps the server for the thread's
    /// next turn, with the commands still running left in the background; otherwise the
    /// server ends.
    pub(super) fn end(&self, outcome: TurnOutcome) {
        let mut outputs = Vec::new();
        if outcome == TurnOutcome::Completed
            && !self.cancelled.load(Ordering::SeqCst)
            && let Some(conversation) = lock(&self.conversation).as_mut()
        {
            outputs = conversation.settle();
            conversation.take_background_change();
            self.lingering.store(true, Ordering::SeqCst);
            let tasks = conversation.background();
            if !tasks.is_empty() {
                outputs.push(ProviderOutput::BackgroundTasks {
                    tasks,
                    waiting: false,
                });
            }
        }
        self.emit(outputs);
        self.finish(outcome);
        self.shut_down_unless_kept();
    }

    /// Ends the turn `request` asked for, then samples what the user may write next. The
    /// thread's next turn can run in the same server as soon as this one is told to have ended.
    pub(super) fn end_and_suggest(
        &self,
        outcome: TurnOutcome,
        request: &TurnRequest,
        call: impl FnOnce(&str, Value) -> Result<Value, RpcError>,
    ) {
        let completed = lock(&self.completed).clone();
        self.end(outcome);
        if let Some(turn) = completed {
            self.suggest_prompt(&turn, request, call);
        }
    }

    /// Samples what the user may write next off the thread as `turn` left it. Best effort: an
    /// older Codex has no `thread/sample`, and one asked for a turn that is no longer the
    /// latest fails.
    pub(super) fn suggest_prompt(
        &self,
        turn: &str,
        request: &TurnRequest,
        call: impl FnOnce(&str, Value) -> Result<Value, RpcError>,
    ) {
        if request.prompt_suggestions != PromptSuggestions::AfterTurn
            || hoshi_core::is_compact_message(&request.prompt, !request.attachments.is_empty())
            || !self.kept_after(turn)
        {
            return;
        }
        let Some(thread) = self.thread_id() else {
            return;
        };
        let sampled = call(
            "thread/sample",
            json!({
                "threadId": thread,
                "expectedTurnId": turn,
                "turnTrigger": "automation",
                "prompt": prompt_suggestion::INSTRUCTION,
                "effort": Effort::Low.as_str(),
            }),
        );
        let Some(text) = sampled
            .ok()
            .and_then(|answer| prompt_suggestion::offerable(answer["text"].as_str()?))
        else {
            return;
        };
        let mut sink = lock(&self.sink);
        if self.kept_after(turn) {
            sink(ProviderOutput::PromptSuggestion { text });
        }
    }

    /// `turn` is the last one, it completed and the server waits for the next.
    fn kept_after(&self, turn: &str) -> bool {
        self.finished.load(Ordering::SeqCst)
            && self.lingering.load(Ordering::SeqCst)
            && lock(&self.completed).as_deref() == Some(turn)
    }

    /// Ends the server of a turn that ended, unless it stays for the next one.
    pub(super) fn shut_down_unless_kept(&self) {
        let mut slot = lock(&self.server);
        if !self.finished.load(Ordering::SeqCst) || self.lingering.load(Ordering::SeqCst) {
            return;
        }
        let Some(server) = slot.take() else {
            return;
        };
        drop(slot);
        if let Some(connection) = self.connection() {
            connection.close();
        }
        server.kill();
    }

    /// The server ended: the turn running fails, and a server kept between turns is gone.
    pub(super) fn gone(&self, stderr: String) {
        lock(&self.ended).take();
        lock(&self.plan_answer).take();
        if self.finished.load(Ordering::SeqCst) {
            if self.lingering.swap(false, Ordering::SeqCst) {
                lock(&self.sink)(ProviderOutput::ProcessEnded);
            }
            return;
        }
        let outcome = if self.cancelled.load(Ordering::SeqCst) {
            TurnOutcome::Interrupted
        } else {
            TurnOutcome::Failed {
                reason: TurnFailure::ProcessExited { detail: stderr },
            }
        };
        self.finish(outcome);
    }

    /// Runs the thread's next turn in the server a completed turn kept; refused when it
    /// can't, as when the request asks for a thread opened otherwise. One
    /// with commands running keeps the instructions it was opened with.
    pub(super) fn continue_with(
        self: &Arc<Self>,
        request: &TurnRequest,
        launch: &Launch,
        adapter_catalog: Option<Catalog>,
    ) -> Result<(), ProcessMisfit> {
        if let Some(misfit) = launch.misfit(request) {
            return Err(misfit);
        }
        if request.resume_session_at.is_some() || request.fork_session {
            return Err(ProcessMisfit::ConversationPoint);
        }
        if request.resume_session_id.is_none() || request.resume_session_id != self.thread_id() {
            return Err(ProcessMisfit::Session);
        }
        let slot = lock(&self.server);
        let alive = slot
            .as_ref()
            .is_some_and(|server| !server.exited.load(Ordering::SeqCst));
        if alive && !self.finished.load(Ordering::SeqCst) {
            return Err(ProcessMisfit::Busy);
        }
        if !alive || !self.lingering.load(Ordering::SeqCst) {
            return Err(ProcessMisfit::Ended);
        }
        let connection = self.connection().ok_or(ProcessMisfit::Ended)?;
        let works = lock(&self.conversation)
            .as_ref()
            .is_some_and(|conversation| !conversation.background().is_empty());
        if !works && request.instructions != launch.instructions {
            return Err(ProcessMisfit::Instructions);
        }
        self.cancelled.store(false, Ordering::SeqCst);
        lock(&self.error).take();
        lock(&self.retry).take();
        self.finished.store(false, Ordering::SeqCst);
        self.lingering.store(false, Ordering::SeqCst);
        drop(slot);
        let (turn, request) = (self.clone(), copy(request));
        let catalog = self.retained_catalog(adapter_catalog);
        thread::spawn(move || {
            // Not before this thread: the caller may hold a lock the sink takes.
            turn.startup_moved(|startup| startup.told = None);
            let outcome = turn.turns(&connection, &request, &catalog);
            turn.end_and_suggest(outcome, &request, |method, params| {
                connection.call(method, params, SUGGESTION_TIMEOUT)
            });
        });
        Ok(())
    }

    /// Ends a command the turn left running in the background.
    pub(super) fn stop_background_task(&self, task_id: &str) {
        let target = lock(&self.conversation).as_ref().and_then(|conversation| {
            Some((
                conversation.thread_id().to_owned(),
                conversation.process_id(task_id)?.to_owned(),
            ))
        });
        let (Some(connection), Some((thread, process))) = (self.connection(), target) else {
            return;
        };
        let _ = connection.request(
            "thread/backgroundTerminals/terminate",
            json!({ "threadId": thread, "processId": process }),
        );
    }

    pub(super) fn connection(&self) -> Option<Connection> {
        lock(&self.connection).clone()
    }

    pub(super) fn thread_id(&self) -> Option<String> {
        lock(&self.conversation)
            .as_ref()
            .map(|conversation| conversation.thread_id().to_owned())
    }

    /// The thread's running turn, as `(thread, turn)`.
    pub(super) fn running(&self) -> Option<(String, String)> {
        let conversation = lock(&self.conversation);
        let conversation = conversation.as_ref()?;
        Some((
            conversation.thread_id().to_owned(),
            conversation.turn_id()?.to_owned(),
        ))
    }

    pub(super) fn receive(&self, incoming: Incoming) {
        match incoming {
            Incoming::Notification { method, params } => self.notification(&method, &params),
            Incoming::Request { id, method, params } => match Kind::of(&method) {
                Some(kind) => self.request(id, kind, params),
                None => {
                    if let Some(connection) = self.connection() {
                        connection.reply_error(&id, -32601, "not supported by this client");
                    }
                }
            },
        }
    }

    pub(super) fn notification(&self, method: &str, params: &Value) {
        match method {
            "account/rateLimits/updated" => {
                let update = catalog::usage_update(params);
                let mut reported = lock(&self.limits);
                if let Some(update) = update.filter(|update| reported.as_ref() != Some(update)) {
                    *reported = Some(update.clone());
                    drop(reported);
                    self.emit(vec![ProviderOutput::UsageLimits(update)]);
                }
                return;
            }
            "serverRequest/resolved" => {
                self.resolved(&params["requestId"]);
                return;
            }
            "error" if self.own(params) => {
                if params["willRetry"] == true {
                    self.retrying(&params["error"]);
                } else {
                    *lock(&self.error) = Some(params["error"].clone());
                }
                return;
            }
            _ if MODEL_OUTPUT.contains(&method) && self.own(params) => {
                lock(&self.retry).take();
            }
            "mcpServer/startupStatus/updated" => self.server_starting(params),
            _ => {}
        }
        let (outputs, ended, background) = {
            let mut conversation = lock(&self.conversation);
            let Some(conversation) = conversation.as_mut() else {
                if method == "mcpServer/startupStatus/updated" {
                    lock(&self.early).push((method.to_owned(), params.clone()));
                }
                return;
            };
            let outputs = conversation.notification(method, params);
            let ended = method == "turn/completed"
                && params["threadId"].as_str() == Some(conversation.thread_id());
            if ended {
                conversation.set_turn(None);
            }
            (outputs, ended, conversation.take_background_change())
        };
        self.emit(outputs);
        // Whether a turn runs may change meanwhile, and the change is told only once.
        if let Some(tasks) = background {
            lock(&self.sink)(ProviderOutput::BackgroundTasks {
                tasks,
                waiting: false,
            });
        }
        if ended && let Some(sender) = lock(&self.ended).as_ref() {
            let _ = sender.send(params["turn"].clone());
        }
    }

    /// Whether a notification is of the turn's own thread, not a subagent's.
    pub(super) fn own(&self, params: &Value) -> bool {
        let thread = self.thread_id();
        thread.is_some() && params["threadId"].as_str() == thread.as_deref()
    }

    /// Codex failed to reach the model and tries again.
    pub(super) fn retrying(&self, error: &Value) {
        let progress = retry_progress(error["message"].as_str().unwrap_or_default());
        let mut retry = lock(&self.retry);
        let attempt = progress.map_or_else(
            || retry.as_ref().map_or(0, |retry| retry.attempt) + 1,
            |(attempt, _)| attempt,
        );
        *retry = Some(Retry {
            attempt,
            since: Instant::now(),
            error: error.clone(),
        });
        drop(retry);
        self.emit(vec![ProviderOutput::Retrying {
            attempt,
            max_attempts: progress.map(|(_, max)| max),
            retry_in_ms: None,
            error: Some(error_detail(error)).filter(|detail| !detail.is_empty()),
        }]);
    }

    /// Why the turn fails, once Codex retried for too long with no answer by `now`.
    pub(super) fn stalled_retry(&self, now: Instant) -> Option<TurnFailure> {
        let retry = lock(&self.retry);
        let retry = retry
            .as_ref()
            .filter(|retry| now.saturating_duration_since(retry.since) >= RETRY_STALL_TIMEOUT)?;
        Some(turn_failure(&retry.error, lock(&self.limits).as_ref()))
    }

    /// Opens the thread's conversation, with what came before it was open.
    pub(super) fn opened(&self, thread_id: String) {
        let outputs: Vec<ProviderOutput> = {
            let mut slot = lock(&self.conversation);
            let conversation = slot.insert(Conversation::new(thread_id));
            std::mem::take(&mut *lock(&self.early))
                .into_iter()
                .flat_map(|(method, params)| conversation.notification(&method, &params))
                .collect()
        };
        self.emit(outputs);
    }

    /// Codex stopped waiting for a request hoshi still shows, as when its turn ended.
    pub(super) fn resolved(&self, rpc_id: &Value) {
        let mut requests = lock(&self.requests);
        let Some(request_id) = requests
            .iter()
            .find(|(_, pending)| &pending.rpc_id == rpc_id)
            .map(|(request_id, _)| request_id.clone())
        else {
            return;
        };
        requests.remove(&request_id);
        drop(requests);
        self.emit(vec![ProviderOutput::RequestWithdrawn { request_id }]);
    }

    pub(super) fn request(&self, rpc_id: Value, kind: Kind, params: Value) {
        let Some(connection) = self.connection() else {
            return;
        };
        if self.cancelled.load(Ordering::SeqCst) {
            connection.reply(&rpc_id, requests::withdrawn(kind));
            return;
        }
        let root = self.thread_id().unwrap_or_default();
        let access = *lock(&self.access);
        if lock(&self.session_approvals).allows(&root, access, kind) {
            connection.reply(&rpc_id, requests::accepted_for_session());
            return;
        }
        let tool = lock(&self.conversation).as_ref().and_then(|conversation| {
            conversation.tool(
                params["threadId"].as_str().unwrap_or(&root),
                params["itemId"].as_str()?,
            )
        });
        let request_id = requests::request_id(kind, &params, &rpc_id);
        let content = requests::content(kind, &params, tool);
        lock(&self.requests).insert(
            request_id.clone(),
            Pending {
                rpc_id,
                kind,
                params,
            },
        );
        self.emit(vec![ProviderOutput::RequestOpened {
            request_id,
            content,
        }]);
    }

    pub(super) fn respond(&self, request_id: &str, response: &RequestResponse) {
        let mut plan = lock(&self.plan_answer);
        if plan.as_ref().is_some_and(|(id, _)| id == request_id) {
            if let Some((_, answer)) = plan.take() {
                let _ = answer.send(response.clone());
            }
            return;
        }
        drop(plan);
        let Some(pending) = lock(&self.requests).remove(request_id) else {
            return;
        };
        let Some(connection) = self.connection() else {
            return;
        };
        connection.reply(
            &pending.rpc_id,
            requests::answer(pending.kind, &pending.params, response),
        );
        let RequestResponse::Decision { decision, feedback } = response else {
            return;
        };
        match decision {
            ApprovalDecision::AcceptForSession if pending.kind.lasts_the_session() => {
                if let Some(root) = self.thread_id() {
                    let access = *lock(&self.access);
                    lock(&self.session_approvals).grant(&root, access, pending.kind);
                }
            }
            ApprovalDecision::Decline => {
                let feedback = feedback.as_deref().map(str::trim).unwrap_or_default();
                if let (false, Some((thread, turn))) = (feedback.is_empty(), self.running()) {
                    let _ = connection.request(
                        "turn/steer",
                        json!({ "threadId": thread, "expectedTurnId": turn, "input": [text_input(feedback)] }),
                    );
                }
            }
            ApprovalDecision::Cancel => self.cancel(),
            _ => {}
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        lock(&self.plan_answer).take();
        let Some(connection) = self.connection() else {
            return;
        };
        for (_, pending) in lock(&self.requests).drain() {
            connection.reply(&pending.rpc_id, requests::withdrawn(pending.kind));
        }
        self.interrupt_running(&connection);
    }

    pub(super) fn interrupt_running(&self, connection: &Connection) {
        if let Some((thread, turn)) = self.running() {
            let _ = connection.request(
                "turn/interrupt",
                json!({ "threadId": thread, "turnId": turn }),
            );
        }
    }

    pub(super) fn steer(
        &self,
        message_id: &str,
        prompt: &str,
        attachments: &[TurnAttachment],
    ) -> bool {
        if self.finished.load(Ordering::SeqCst) || self.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let (Some(connection), Some((thread, turn))) = (self.connection(), self.running()) else {
            return false;
        };
        connection
            .call(
                "turn/steer",
                json!({
                    "threadId": thread,
                    "expectedTurnId": turn,
                    "input": user_input(prompt, attachments, &HashMap::new()),
                    "clientUserMessageId": message_id,
                }),
                STEER_TIMEOUT,
            )
            .is_ok()
    }

    pub(super) fn stop_subagent(&self, tool_use_id: &str) {
        let Some(connection) = self.connection() else {
            return;
        };
        let turns = lock(&self.conversation)
            .as_ref()
            .map(|conversation| conversation.subagent_turns(tool_use_id))
            .unwrap_or_default();
        for (thread, turn) in turns {
            let _ = connection.request(
                "turn/interrupt",
                json!({ "threadId": thread, "turnId": turn }),
            );
        }
    }

    /// Opens the thread and runs its turns: one, or one more for each plan the user answers.
    pub(super) fn run(
        &self,
        connection: &Connection,
        request: &TurnRequest,
        catalog: &Catalog,
    ) -> TurnOutcome {
        if let Err(error) = initialize(connection) {
            return provider_failed(error.detail());
        }
        let mut request = copy(request);
        let active_catalog =
            self.resolve_catalog(&mut request, catalog, || list_models(connection));
        let call = |method: &str, params| connection.call(method, params, THREAD_TIMEOUT);
        let resumes = request.resume_session_id.is_some()
            && request.resume_session_at.is_none()
            && !request.fork_session;
        self.startup_moved(|startup| startup.resuming = resumes);
        let (thread_id, thread_model) = match open_thread(&call, &request, CLOSING_WAIT) {
            Ok(thread) => thread,
            Err(reason) => return TurnOutcome::Failed { reason },
        };
        *lock(&self.thread_model) = thread_model;
        self.opened(thread_id.clone());
        self.emit(vec![ProviderOutput::SessionStarted {
            session_id: thread_id,
        }]);
        self.startup_moved(|startup| {
            startup.resuming = false;
            startup.open = true;
        });
        self.turns(connection, &request, &active_catalog)
    }

    pub(super) fn resolve_catalog(
        &self,
        request: &mut TurnRequest,
        catalog: &Catalog,
        load_models: impl FnOnce() -> Option<Vec<Value>>,
    ) -> Catalog {
        let active =
            resolve_turn_catalog(request, catalog, load_models).unwrap_or_else(|| catalog.clone());
        *lock(&self.catalog) = active.clone();
        active
    }

    /// Returns this server's retained catalog, adopting `adapter_catalog` if the server started
    /// on a cold cache and discovery has since finished.
    pub(super) fn retained_catalog(&self, adapter_catalog: Option<Catalog>) -> Catalog {
        let mut stored = lock(&self.catalog);
        if stored.models.models.is_empty()
            && let Some(cached) = adapter_catalog.filter(|cached| !cached.models.models.is_empty())
        {
            *stored = cached;
        }
        stored.clone()
    }

    /// Runs the request's turns in the open thread.
    pub(super) fn turns(
        &self,
        connection: &Connection,
        request: &TurnRequest,
        catalog: &Catalog,
    ) -> TurnOutcome {
        let Some(thread_id) = self.thread_id() else {
            return provider_failed(String::new());
        };
        *lock(&self.access) = request.access_mode;
        lock(&self.session_approvals).begin(&thread_id, request.access_mode);
        let compact =
            hoshi_core::is_compact_message(&request.prompt, !request.attachments.is_empty());
        let skills = skill_paths(connection, request);
        let prompt = match &request.handoff {
            Some(handoff) => {
                let injected = connection
                    .call(
                        "thread/inject_items",
                        json!({ "threadId": thread_id, "items": history_items(handoff) }),
                        THREAD_TIMEOUT,
                    )
                    .is_ok();
                self.emit(vec![ProviderOutput::ContextHandoffDelivered { injected }]);
                if injected {
                    request.prompt.clone()
                } else {
                    handoff.inline_prompt(&request.prompt)
                }
            }
            None => request.prompt.clone(),
        };
        let mut input = user_input(&prompt, &request.attachments, &skills);
        let model = request
            .model
            .clone()
            .or_else(|| lock(&self.thread_model).clone())
            .unwrap_or_default();
        let active_catalog = if catalog.models.models.is_empty()
            && needs_catalog_metadata(request, (!model.is_empty()).then_some(model.as_str()))
        {
            let mut probe_request = copy(request);
            probe_request.model = (!model.is_empty()).then(|| model.clone());
            self.resolve_catalog(&mut probe_request, catalog, || list_models(connection))
        } else {
            catalog.clone()
        };
        let settings = TurnSettings {
            effort: active_catalog.effective_effort(&model, request),
            fast_tier: active_catalog.fast_tier(&model, request),
            model,
            access: request.access_mode,
            cwd: request.cwd.clone(),
        };
        let mut planning = request.plan_mode;
        let mut compacting = compact;
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return TurnOutcome::Interrupted;
            }
            let (sender, ended) = mpsc::channel();
            *lock(&self.ended) = Some(sender);
            let started = if compacting {
                connection.call(
                    "thread/compact/start",
                    json!({ "threadId": thread_id }),
                    THREAD_TIMEOUT,
                )
            } else {
                connection.call(
                    "turn/start",
                    settings.turn_params(&thread_id, &input, planning),
                    THREAD_TIMEOUT,
                )
            };
            match started {
                Ok(answer) => {
                    if let Some(turn) = answer["turn"]["id"].as_str()
                        && let Some(conversation) = lock(&self.conversation).as_mut()
                    {
                        conversation.set_turn(Some(turn.to_owned()));
                    }
                    self.startup_moved(|startup| startup.servers.clear());
                }
                Err(error) => return provider_failed(error.detail()),
            }
            if self.cancelled.load(Ordering::SeqCst) {
                self.interrupt_running(connection);
            }
            let turn = loop {
                match ended.recv_timeout(STALL_POLL) {
                    Ok(turn) => break turn,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return TurnOutcome::Interrupted,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(reason) = self.stalled_retry(Instant::now()) {
                            self.interrupt_running(connection);
                            return TurnOutcome::Failed { reason };
                        }
                    }
                }
            };
            lock(&self.retry).take();
            *lock(&self.completed) = turn["id"].as_str().map(str::to_owned);
            if let Some(cursor) = turn["id"].as_str() {
                self.emit(vec![ProviderOutput::ConversationCursor {
                    cursor: cursor.to_owned(),
                }]);
            }
            match turn["status"].as_str() {
                Some("interrupted") => return TurnOutcome::Interrupted,
                Some("failed") => {
                    let error = latest_error(&turn["error"], lock(&self.error).take());
                    return TurnOutcome::Failed {
                        reason: turn_failure(&error, lock(&self.limits).as_ref()),
                    };
                }
                _ => {}
            }
            if self.cancelled.load(Ordering::SeqCst) {
                return TurnOutcome::Interrupted;
            }
            compacting = false;
            let plan = lock(&self.conversation)
                .as_mut()
                .and_then(Conversation::take_plan);
            let (true, Some(plan)) = (planning, plan) else {
                return TurnOutcome::Completed;
            };
            let request_id = plan_request_id(turn["id"].as_str().unwrap_or_default());
            let (sender, answers) = mpsc::channel();
            *lock(&self.plan_answer) = Some((request_id.clone(), sender));
            self.emit(vec![ProviderOutput::RequestOpened {
                request_id,
                content: ItemContent::ProposedPlan {
                    plan,
                    status: RequestStatus::Pending,
                    decision: None,
                    feedback: None,
                },
            }]);
            let Ok(RequestResponse::Decision { decision, feedback }) = answers.recv() else {
                return if self.cancelled.load(Ordering::SeqCst) {
                    TurnOutcome::Interrupted
                } else {
                    TurnOutcome::Completed
                };
            };
            let next = match (decision, feedback.filter(|text| !text.trim().is_empty())) {
                (decision, _) if decision.accepts() => {
                    planning = false;
                    IMPLEMENT_PLAN.to_owned()
                }
                (ApprovalDecision::Decline, Some(feedback)) => feedback,
                _ => return TurnOutcome::Completed,
            };
            input = vec![text_input(&next)];
        }
    }
}

pub(super) fn provider_failed(detail: String) -> TurnOutcome {
    TurnOutcome::Failed {
        reason: TurnFailure::ProviderError { detail },
    }
}

/// The error a turn failed with: the one it completed with, filled in with what Codex said
/// before it.
pub(super) fn latest_error(completed: &Value, notified: Option<Value>) -> Value {
    let mut error = notified
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    for (key, value) in completed.as_object().into_iter().flatten() {
        if !value.is_null() {
            error[key] = value.clone();
        }
    }
    error
}

/// What a `TurnError` says went wrong. `limits` are the plan's, as reported last.
pub(super) fn turn_failure(error: &Value, limits: Option<&UsageLimits>) -> TurnFailure {
    let detail = error_detail(error);
    let info = &error["codexErrorInfo"];
    let code = match info {
        Value::String(code) => Some(code.as_str()),
        Value::Object(fields) => fields.keys().next().map(String::as_str),
        _ => None,
    };
    let status = info
        .as_object()
        .and_then(|fields| fields.values().next())
        .and_then(|fields| fields["httpStatusCode"].as_u64());
    match (code, status) {
        (Some("usageLimitExceeded"), _) => TurnFailure::UsageLimited {
            detail,
            resets_at: limits.and_then(catalog::resets_at),
        },
        (Some("contextWindowExceeded"), _) => TurnFailure::ContextFull { detail },
        (Some("unauthorized"), _) | (_, Some(401)) => TurnFailure::AuthenticationFailed { detail },
        (Some("rateLimitExceeded" | "serverOverloaded"), _) | (_, Some(429)) => {
            TurnFailure::Overloaded { detail }
        }
        _ => TurnFailure::ProviderError { detail },
    }
}

/// A `TurnError`'s own words: its details when it gave some, else its message.
pub(super) fn error_detail(error: &Value) -> String {
    error["additionalDetails"]
        .as_str()
        .map(str::trim)
        .filter(|details| !details.is_empty())
        .or_else(|| error["message"].as_str().map(str::trim))
        .unwrap_or_default()
        .to_owned()
}

/// The attempt and the most Codex makes, as a retry's message counts them: `Reconnecting...
/// 2/5`.
fn retry_progress(message: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = message.chars().collect();
    let number = |digits: &[char]| -> Option<u32> {
        if digits.is_empty() {
            return None;
        }
        digits.iter().collect::<String>().parse().ok()
    };
    let bounded = |at: Option<&char>| at.is_none_or(|char| !char.is_alphanumeric());
    chars
        .iter()
        .enumerate()
        .filter(|(_, char)| **char == '/')
        .find_map(|(slash, _)| {
            let mut end = slash;
            while end > 0 && chars[end - 1] == ' ' {
                end -= 1;
            }
            let mut start = end;
            while start > 0 && chars[start - 1].is_ascii_digit() {
                start -= 1;
            }
            let mut first = slash + 1;
            while chars.get(first) == Some(&' ') {
                first += 1;
            }
            let mut last = first;
            while chars.get(last).is_some_and(char::is_ascii_digit) {
                last += 1;
            }
            let before = start.checked_sub(1).and_then(|at| chars.get(at));
            if !bounded(before) || !bounded(chars.get(last)) {
                return None;
            }
            let attempt = number(&chars[start..end])?;
            let max = number(&chars[first..last])?;
            (attempt >= 1 && max >= 1).then_some((attempt, max))
        })
}

/// Whether a turn needs model metadata from `model/list` when no catalog is cached yet.
pub(super) fn needs_catalog_metadata(request: &TurnRequest, model: Option<&str>) -> bool {
    request.fast_mode
        || (request.effort.is_none()
            && !request.ultracode
            && model.is_some_and(|model| models::model_family(model) == "gpt-6-astra"))
}

/// Resolves the catalog for a turn when discovery hasn't populated the cache yet: sets the
/// default model for new chats without one, and loads capabilities when the turn needs them.
pub(super) fn resolve_turn_catalog(
    request: &mut TurnRequest,
    catalog: &Catalog,
    load_models: impl FnOnce() -> Option<Vec<Value>>,
) -> Option<Catalog> {
    let needs_default = request.model.is_none() && request.resume_session_id.is_none();
    if needs_default && catalog.models.default_model.is_some() {
        request.model.clone_from(&catalog.models.default_model);
        return None;
    }
    if !catalog.models.models.is_empty()
        || (!needs_default && !needs_catalog_metadata(request, request.model.as_deref()))
    {
        return None;
    }
    let models = load_models()?;
    let loaded = Catalog::from_models(&models, None, crate::today());
    if needs_default {
        request.model.clone_from(&loaded.models.default_model);
    }
    Some(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_messages_count_their_attempts() {
        assert_eq!(retry_progress("Reconnecting... 2/5"), Some((2, 5)));
        assert_eq!(retry_progress("Reconnecting... (3 / 10)"), Some((3, 10)));
        assert_eq!(retry_progress("Reconnecting..."), None);
        assert_eq!(retry_progress("see https://status.openai.com/v2"), None);
        assert_eq!(retry_progress("0/5"), None);
    }
}
