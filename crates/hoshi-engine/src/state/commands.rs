use crate::secret_requests::{Asked, settle};
use crate::*;
use hoshi_core::RequestResponse;

fn number_answer(source: &str, counts: [usize; 2], offsets: [usize; 2]) -> String {
    use markdown::mdast::Node;
    fn text_ranges(node: &Node, ranges: &mut Vec<std::ops::Range<usize>>) {
        match node {
            Node::Text(text) => {
                if let Some(pos) = &text.position {
                    ranges.push(pos.start.offset..pos.end.offset);
                }
            }
            Node::Link(_) | Node::LinkReference(_) => {}
            _ => {
                for child in node.children().into_iter().flatten() {
                    text_ranges(child, ranges);
                }
            }
        }
    }
    let mut ranges = Vec::new();
    if source.contains('[')
        && let Ok(tree) = markdown::to_mdast(source, &markdown::ParseOptions::gfm())
    {
        text_ranges(&tree, &mut ranges);
    }
    let mut seen = HashSet::new();
    let mut out = String::new();
    let mut at = 0;
    let kinds = ["Image", "File"];
    for range in ranges {
        for (start, _) in source[range.clone()].match_indices('[') {
            let start = range.start + start;
            let tail = &source[start..range.end];
            for (i, kind) in kinds.iter().enumerate() {
                let Some(rest) = tail.strip_prefix(&format!("[{kind} #")) else {
                    continue;
                };
                let Some((digits, _)) = rest.split_once(']') else {
                    continue;
                };
                let Ok(n) = digits.parse::<usize>() else {
                    continue;
                };
                if n == 0 || digits != n.to_string() {
                    continue;
                }
                out.push_str(&source[at..start]);
                let label = format!("[{kind} #{n}]");
                if n <= counts[i] {
                    seen.insert((i, n));
                    out.push_str(&format!("[{kind} #{}]", offsets[i] + n));
                } else {
                    out.push_str(&format!("`{label}`"));
                }
                at = start + label.len();
            }
        }
    }
    out.push_str(&source[at..]);
    let mut missing = Vec::new();
    for (i, kind) in kinds.iter().enumerate() {
        for n in 1..=counts[i] {
            if !seen.contains(&(i, n)) {
                missing.push(format!("[{kind} #{}]", offsets[i] + n));
            }
        }
    }
    if !missing.is_empty() {
        out.push_str("\n\n");
        out.push_str(&missing.join(" "));
    }
    out
}

fn combined_answers(
    content: &ItemContent,
    response: &RequestResponse,
    groups: &[Vec<MessageAttachment>],
) -> Option<String> {
    let RequestResponse::Answers { mut answers } = response.clone() else {
        return None;
    };
    let (mut images, mut files) = (0, 0);
    for (answer, group) in answers.iter_mut().zip(groups) {
        let (mut local_images, mut local_files) = (0, 0);
        for file in group {
            match file {
                MessageAttachment::Image { .. } => local_images += 1,
                MessageAttachment::File { .. } => local_files += 1,
                _ => {}
            }
        }
        if local_images + local_files > 0 {
            *answer = number_answer(answer, [local_images, local_files], [images, files]);
        }
        images += local_images;
        files += local_files;
    }
    answers_message(content, &RequestResponse::Answers { answers })
}

impl State {
    fn answer_message(
        &self,
        thread_id: &str,
        id: String,
        text: String,
        attachments: Vec<MessageAttachment>,
    ) -> QueuedMessage {
        QueuedMessage {
            id,
            text,
            attachments,
            from_user: false,
            author: hoshi_core::MessageAuthor::Hoshi,
            held: false,
            to: self
                .model
                .thread(thread_id)
                .map(|thread| Box::new(ModelChoice::of(thread))),
            sent_on: None,
        }
    }
    /// Does the I/O a command needs before the core can decide it: resolves a
    /// project's folder, and creates a new thread's worktree.
    pub(crate) fn prepare(&self, command: Command) -> Result<Command, CommandError> {
        match command {
            Command::ProjectCreate {
                project_id,
                title,
                workspace_root,
            } => {
                let resolved = dunce::canonicalize(&workspace_root)
                    .ok()
                    .filter(|path| path.is_dir())
                    .ok_or_else(|| CommandError::WorkspaceRootNotFound {
                        path: workspace_root.clone(),
                    })?;
                Ok(Command::ProjectCreate {
                    project_id,
                    title,
                    workspace_root: resolved.to_string_lossy().into_owned(),
                })
            }
            Command::ThreadCreate {
                workspace: ThreadWorkspace::Worktree { .. },
                ..
            } => Err(CommandError::Internal {
                detail: "only the engine creates worktrees".into(),
            }),
            Command::ThreadWorktreeRelease { .. } | Command::ThreadCleanUp { .. } => {
                Err(CommandError::Internal {
                    detail: "worktrees and branches are removed through the engine's own calls"
                        .into(),
                })
            }
            Command::MessageSend {
                ref thread_id,
                ref message_id,
                ref text,
                ref attachments,
                ..
            } => {
                let switching = !hoshi_core::is_compact_message(text, !attachments.is_empty())
                    && self.moves_thread(thread_id, message_id);
                if switching {
                    self.refuse_ending_background_work(thread_id)?;
                }
                self.restore_released_worktree(thread_id)?;
                Ok(command)
            }
            Command::WorktreeContinue { ref thread_id, .. } => {
                self.restore_released_worktree(thread_id)?;
                Ok(command)
            }
            Command::ThreadSnooze { ref thread_id, .. } if self.holds_user_message(thread_id) => {
                Err(CommandError::MessageQueued {
                    thread_id: thread_id.clone(),
                })
            }
            Command::ThreadCreate {
                thread_id,
                project_id,
                title,
                workspace:
                    workspace @ (ThreadWorkspace::NewWorktree
                    | ThreadWorkspace::NamedWorktree { .. }
                    | ThreadWorkspace::BranchWorktree { .. }),
                provider,
                model,
                effort,
                fast_mode,
                ultracode,
                access_mode,
                plan_mode,
            } => {
                let Some(project) = project_id.as_deref() else {
                    return Err(CommandError::ChatNotLocal { thread_id });
                };
                let workspace = self.create_worktree(&thread_id, project, &workspace)?;
                Ok(Command::ThreadCreate {
                    thread_id,
                    project_id,
                    title,
                    workspace,
                    provider,
                    model,
                    effort,
                    fast_mode,
                    ultracode,
                    access_mode,
                    plan_mode,
                })
            }
            other => Ok(other),
        }
    }

    /// A message the user sent waits for the thread: for its turn, its compaction, its git
    /// work or its worktree's setup.
    pub(crate) fn holds_user_message(&self, thread_id: &str) -> bool {
        self.queued
            .get(thread_id)
            .is_some_and(|queued| queued.iter().any(|message| message.from_user))
            || self
                .after_compaction
                .get(thread_id)
                .is_some_and(|message| message.from_user)
            || self
                .thread_ops
                .get(thread_id)
                .is_some_and(|held| !held.is_empty())
            || self
                .pending_worktree_checks
                .get(thread_id)
                .is_some_and(|pending| !pending.held.is_empty())
            || self.setups.holds(thread_id)
    }

    /// The thread's snooze is still ahead, whatever woke it since.
    pub(crate) fn snoozed(&self, thread_id: &str) -> bool {
        self.model
            .thread(thread_id)
            .is_some_and(|thread| snooze_pending(thread, Utc::now()))
    }

    /// [`Self::snoozed`] at `now`, in Unix milliseconds.
    pub(crate) fn snoozed_at_millis(&self, thread_id: &str, now: u64) -> bool {
        let now = i64::try_from(now)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis);
        self.model
            .thread(thread_id)
            .zip(now)
            .is_some_and(|(thread, now)| snooze_pending(thread, now))
    }

    /// Refuses what would close the process the thread's completed turn kept while it still
    /// runs commands in the background.
    pub(crate) fn refuse_ending_background_work(
        &self,
        thread_id: &str,
    ) -> Result<(), CommandError> {
        if self
            .lingering
            .get(thread_id)
            .is_some_and(background::Lingering::runs_background_work)
        {
            return Err(CommandError::BackgroundWorkRunning {
                thread_id: thread_id.to_owned(),
            });
        }
        Ok(())
    }

    /// Decides `command` and commits its events, for work the engine did itself first.
    pub(crate) fn decide_and_commit(&mut self, command: Command) -> Result<(), CommandError> {
        let now = now();
        let events = decide(&self.model, command, &now)?;
        self.commit(&events, &now)
    }

    /// The images and files in the transcripts of the threads `command` deletes.
    pub(crate) fn images_freed_by(&self, command: &Command) -> Vec<MessageAttachment> {
        self.threads_deleted_by(command)
            .into_iter()
            .flat_map(|thread| self.store.thread_items(&thread.id).unwrap_or_default())
            .flat_map(|item| match item.content {
                ItemContent::UserMessage { attachments, .. } => attachments,
                ItemContent::Questions {
                    answer_attachments, ..
                } => answer_attachments.into_iter().flatten().collect(),
                _ => Vec::new(),
            })
            .filter(|attachment| {
                matches!(
                    attachment,
                    MessageAttachment::Image { .. } | MessageAttachment::File { .. }
                )
            })
            .collect()
    }

    pub(crate) fn threads_deleted_by(&self, command: &Command) -> Vec<&hoshi_core::Thread> {
        match command {
            Command::ThreadDelete { thread_id } => {
                self.model.thread(thread_id).into_iter().collect()
            }
            Command::ProjectRemove { project_id } => self
                .model
                .threads()
                .filter(|thread| thread.project_id.as_ref() == Some(project_id))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Worktrees (with their repository) that a deletion leaves without a thread.
    pub(crate) fn worktrees_freed_by(&self, command: &Command) -> Vec<(String, String)> {
        let deleted: Vec<String> = self
            .threads_deleted_by(command)
            .into_iter()
            .map(|thread| thread.id.clone())
            .collect();
        self.threads_deleted_by(command)
            .into_iter()
            .filter(|thread| !thread.worktree_adopted)
            .filter(|thread| self.sharing_worktree(thread, &deleted).is_none())
            .filter_map(|thread| {
                let path = thread.worktree_path.clone()?;
                let project = self.model.project(thread.project_id.as_deref()?)?;
                Some((project.workspace_root.clone(), path))
            })
            .fold(Vec::new(), |mut freed, (root, path)| {
                if !freed.iter().any(|(_, kept): &(String, String)| {
                    git::normalize(kept) == git::normalize(&path)
                }) {
                    freed.push((root, path));
                }
                freed
            })
    }

    pub(crate) fn commit(&mut self, events: &[Event], now: &str) -> Result<(), CommandError> {
        self.commit_with(events, now, None)
    }

    /// Records the events and `write` together, or neither.
    pub(crate) fn commit_with(
        &mut self,
        events: &[Event],
        now: &str,
        write: Option<ThreadWrite<'_>>,
    ) -> Result<(), CommandError> {
        if events.is_empty() && write.is_none() {
            return Ok(());
        }
        let resolved = self.with_models_named(events);
        let events = resolved.as_deref().unwrap_or(events);
        let sequences = self
            .store
            .append_with(events, now, write)
            .map_err(internal)?;
        for (sequence, event) in sequences.into_iter().zip(events) {
            self.model.apply(event);
            self.sequence = sequence;
            (self.notify)(Notification::Event(EventEnvelope {
                sequence,
                event: event.clone(),
            }));
        }
        self.close_lingering_after(events);
        self.recovery_after(events);
        self.withdraw_suggestions_after(events);
        Ok(())
    }

    /// Carries out a command: decides its events, records them, and starts what they call for.
    /// A message to a thread git works on waits for that work to end.
    pub(crate) fn run_command(&mut self, command: Command) -> Result<(), CommandError> {
        // A thread goes with the tasks it delegated, which nothing else would list.
        if let Command::ThreadDelete { thread_id } = &command {
            let tasks: Vec<String> = self
                .model
                .threads()
                .filter(|thread| thread.parent_thread_id.as_deref() == Some(thread_id))
                .map(|thread| thread.id.clone())
                .collect();
            for task in tasks {
                self.run_command(Command::ThreadDelete { thread_id: task })?;
            }
        }
        if let Command::MessageSend {
            thread_id,
            message_id,
            ..
        } = &command
            && (self.thread_ops.contains_key(thread_id)
                || self.pending_worktree_checks.contains_key(thread_id))
        {
            let picked = self.shown_choice(thread_id).map(Box::new);
            self.routes.entry(message_id.clone()).or_insert(picked);
            if let Some(held) = self.thread_ops.get_mut(thread_id) {
                held.push(command);
            } else if let Some(pending) = self.pending_worktree_checks.get_mut(thread_id) {
                pending.held.push(command);
            }
            return Ok(());
        }
        if let Command::WorktreeContinue { thread_id, .. } = &command {
            if let Some(held) = self.thread_ops.get_mut(thread_id) {
                held.push(command);
                return Ok(());
            }
            if let Some(pending) = self.pending_worktree_checks.get_mut(thread_id) {
                pending.held.push(command);
                return Ok(());
            }
        }
        let restoring = match &command {
            Command::MessageSend { thread_id, .. }
            | Command::WorktreeContinue { thread_id, .. }
                if self.worktree_missing(thread_id) =>
            {
                Some(thread_id.clone())
            }
            _ => None,
        };
        let creating = match &command {
            Command::ThreadCreate {
                thread_id,
                workspace:
                    ThreadWorkspace::NewWorktree
                    | ThreadWorkspace::NamedWorktree { .. }
                    | ThreadWorkspace::BranchWorktree { .. },
                ..
            } => Some(thread_id.clone()),
            _ => None,
        };
        let command = self.prepare(command)?;
        if let Some(thread_id) = restoring {
            self.start_worktree_setup(&thread_id);
        }
        let Some(command) = self.setups.hold(command) else {
            return Ok(());
        };
        self.run_prepared(command)?;
        if let Some(thread_id) = creating {
            self.start_worktree_setup(&thread_id);
        }
        Ok(())
    }

    /// Carries out a command `prepare` already went through, or one the engine itself made. A
    /// routed message runs on its route, and what the user picked stays picked.
    pub(crate) fn run_prepared(&mut self, command: Command) -> Result<(), CommandError> {
        let routed = match &command {
            Command::MessageSend {
                thread_id,
                message_id,
                ..
            } => self
                .routes
                .remove(message_id)
                .map(|to| (thread_id.clone(), to)),
            _ => None,
        };
        let Some((thread_id, to)) = routed else {
            return self.carry_out(command);
        };
        let (Some(picked), Some(thread)) =
            (self.shown_choice(&thread_id), self.model.thread(&thread_id))
        else {
            return self.carry_out(command);
        };
        let to = to.map_or_else(|| ModelChoice::of(thread), |to| *to);
        self.choose(&thread_id, to)?;
        let sent = self.carry_out(command);
        if let Err(error) = self.choose(&thread_id, picked) {
            eprintln!("hoshi: failed to keep what was picked for the next message: {error}");
        }
        sent
    }

    fn carry_out(&mut self, command: Command) -> Result<(), CommandError> {
        if let Command::ThreadArchive {
            thread_id,
            archived: true,
        } = &command
            && self.has_tasks_in_flight(thread_id)
        {
            return Err(CommandError::TasksRunning {
                thread_id: thread_id.clone(),
            });
        }
        let interrupt = match &command {
            Command::TurnInterrupt { thread_id } => Some(thread_id.clone()),
            _ => None,
        };
        let stop = match &command {
            Command::SubagentStop {
                thread_id,
                tool_use_id,
            } => Some((thread_id.clone(), tool_use_id.clone())),
            _ => None,
        };
        let stop_background = match &command {
            Command::BackgroundTaskStop { thread_id, task_id } => {
                Some((thread_id.clone(), task_id.clone()))
            }
            _ => None,
        };
        let mut answer = match &command {
            Command::RequestRespond {
                thread_id,
                request_id,
                response,
                answer_attachments,
            } => Some((
                thread_id.clone(),
                request_id.clone(),
                response.clone(),
                answer_attachments.clone(),
            )),
            _ => None,
        };
        let freed_worktrees = self.worktrees_freed_by(&command);
        let freed_images = self.images_freed_by(&command);
        let deleted_threads: Vec<String> = self
            .threads_deleted_by(&command)
            .into_iter()
            .map(|thread| thread.id.clone())
            .collect();
        let forgotten_checkpoints: Vec<(String, String)> = self
            .threads_deleted_by(&command)
            .into_iter()
            .filter_map(|thread| Some((self.project_root(thread).ok()?, thread.id.clone())))
            .collect();
        let removed_with_project: Vec<String> = match &command {
            Command::ProjectRemove { .. } => self
                .threads_deleted_by(&command)
                .into_iter()
                .map(|thread| thread.id.clone())
                .collect(),
            _ => Vec::new(),
        };
        let now = now();
        let mut events = decide(&self.model, command, &now)?;

        let mut by_message = false;
        let mut delivery = None;
        let mut deferred = None;

        if let Some((thread_id, request_id, response, groups)) = &mut answer
            && let Some(asked) = self.model.pending_request(request_id)
            && let Some(text) = combined_answers(&asked.content, response, groups)
        {
            let message_id = delegation::new_id();
            if let Some(turn) = self.turns.get(thread_id) {
                if !turn.questions.contains(request_id) {
                    return Err(CommandError::ThreadBusy {
                        thread_id: thread_id.clone(),
                    });
                }
                if groups.iter().any(|group| !group.is_empty())
                    && let RequestResponse::Answers { answers } = response
                {
                    let files: Vec<_> = groups
                        .iter()
                        .cloned()
                        .map(|group| self.turn_attachments(group))
                        .collect();
                    if !turn
                        .running
                        .prepare_answer_attachments(request_id, answers, &files)
                    {
                        return Err(CommandError::RequestResponseInvalid {
                            request_id: request_id.clone(),
                        });
                    }
                    delivery = Some((message_id, text, files));
                }
            } else {
                let attachments = std::mem::take(groups).into_iter().flatten().collect();
                by_message = true;
                let busy = self.thread_ops.contains_key(thread_id);
                let restoring = !busy && self.worktree_missing(thread_id);
                if busy || restoring || self.setups.waiting(thread_id) {
                    if restoring {
                        self.restore_worktree(thread_id)?;
                    }
                    let message = self.answer_message(thread_id, message_id, text, attachments);
                    deferred = Some((thread_id.clone(), message, restoring));
                } else {
                    let message = self.prepare(Command::MessageSend {
                        thread_id: thread_id.clone(),
                        message_id,
                        text,
                        attachments,
                        author: hoshi_core::MessageAuthor::Hoshi,
                    })?;
                    events.extend(decide(&self.model, message, &now)?);
                }
            }
        }
        self.commit(&events, &now)?;
        self.react(&events);
        if let Some((thread_id, message, restoring)) = deferred {
            self.queue_message(&thread_id, message);
            if restoring {
                self.start_worktree_setup(&thread_id);
            }
            self.start_next_queued(&thread_id);
        }
        for thread_id in &removed_with_project {
            self.forget_thread(thread_id);
        }
        if let Some(thread_id) = interrupt {
            if let Some(browsing) = self.browsing.upgrade() {
                browsing.release_agent_press(&thread_id);
            }
            match self.turns.get(&thread_id) {
                Some(turn) => turn.running.interrupt(),
                None => {
                    self.interrupt_parked(&thread_id);
                }
            }
        }
        let tool_waits = answer
            .as_ref()
            .is_some_and(|(_, request_id, ..)| self.approval_waits.contains_key(request_id));
        if tool_waits {
            if let Some((_, request_id, response, _)) = answer {
                let answered = Asked::Answered(response);
                settle(&mut self.approval_waits, &request_id, &answered);
            }
        } else if let Some((thread_id, request_id, response, groups)) = answer
            && !by_message
            && let Some(turn) = self.turns.get(&thread_id)
        {
            if let (Some((message_id, text, files)), RequestResponse::Answers { answers }) =
                (delivery, &response)
            {
                if !turn.running.respond_with_attachments(
                    &request_id,
                    &message_id,
                    &text,
                    answers.clone(),
                    files,
                ) {
                    let queued = self.answer_message(
                        &thread_id,
                        message_id,
                        text,
                        groups.into_iter().flatten().collect(),
                    );
                    self.queue_message(&thread_id, queued);
                    if let Some(turn) = self.turns.get(&thread_id) {
                        turn.running.respond(&request_id, &response);
                    }
                }
            } else {
                turn.running.respond(&request_id, &response);
            }
        }
        if let Some((thread_id, tool_use_id)) = stop
            && let Some(turn) = self.turns.get(&thread_id)
        {
            turn.running.stop_subagent(&tool_use_id);
        }
        if let Some((thread_id, task_id)) = stop_background {
            self.stop_background_command(&thread_id, &task_id);
        }
        // A deleted thread (or a removed project's threads) must not keep an agent running.
        let orphaned: Vec<_> = self
            .turns
            .keys()
            .filter(|thread_id| self.model.thread(thread_id).is_none())
            .cloned()
            .collect();
        for thread_id in orphaned {
            self.set_startup(&thread_id, None);
            if let Some(turn) = self.turns.remove(&thread_id) {
                turn.running.interrupt();
            }
        }
        let orphaned: Vec<_> = self
            .lingering
            .keys()
            .filter(|thread_id| self.model.thread(thread_id).is_none())
            .cloned()
            .collect();
        for thread_id in orphaned {
            self.close_lingering(&thread_id);
        }
        self.refresh_keep_awake();
        let State {
            model,
            context_usages,
            ..
        } = self;
        context_usages.retain(|thread_id, _| model.thread(thread_id).is_some());
        self.setups
            .retain_threads(|thread_id| self.model.thread(thread_id).is_some());
        if !freed_worktrees.is_empty() {
            let checkpoints = self.checkpoints.clone();
            let leaving = self.leaving(&deleted_threads);
            thread::spawn(move || {
                let folders: Vec<&str> = freed_worktrees
                    .iter()
                    .map(|(_, path)| path.as_str())
                    .collect();
                leaving.wait(&folders);
                for (repository, path) in freed_worktrees {
                    checkpoints.settle(&path);
                    if let Err(error) = git::remove_worktree(&repository, &path) {
                        eprintln!("hoshi: kept worktree {path}: {error}");
                    }
                }
            });
        }
        for image in &freed_images {
            self.attachments.remove(image);
        }
        for thread_id in &deleted_threads {
            self.pages.remove_thread(thread_id);
        }
        for (root, thread_id) in forgotten_checkpoints {
            self.checkpoints.queue(&root.clone(), move || {
                if let Err(error) = checkpoint::forget(&root, &thread_id) {
                    eprintln!("hoshi: kept the checkpoints of thread {thread_id}: {error}");
                }
            });
        }
        Ok(())
    }

    /// Starts what recorded events call for: turns, titles, watches, cleanups.
    pub(crate) fn react(&mut self, events: &[Event]) {
        let mut message: Option<QueuedMessage> = None;
        let mut joining: Option<String> = None;
        let titled: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ThreadTitleSet { thread_id, title } => {
                    Some((thread_id.clone(), title.clone()))
                }
                _ => None,
            })
            .collect();
        for event in events {
            match event {
                Event::ItemAdded {
                    item:
                        ThreadItem {
                            id,
                            thread_id,
                            content:
                                ItemContent::UserMessage {
                                    text,
                                    attachments,
                                    task_result,
                                    pull_request_update,
                                    issue_update,
                                    resumed,
                                    author,
                                    ..
                                },
                            ..
                        },
                } => {
                    message = Some(QueuedMessage {
                        id: id.clone(),
                        text: text.clone(),
                        attachments: attachments.clone(),
                        from_user: task_result.is_none()
                            && pull_request_update.is_none()
                            && issue_update.is_none()
                            && resumed.is_none(),
                        author: *author,
                        held: false,
                        to: None,
                        sent_on: None,
                    });
                    joining = Some(thread_id.clone());
                    if let Some((thread_id, provisional)) = titled.first() {
                        let request = TitleRequest {
                            context: text.clone(),
                            previous_title: None,
                            images: titles::attachment_names(attachments),
                            model: None,
                            instructions: String::new(),
                        };
                        self.name_thread(thread_id, provisional, request);
                    }
                }
                Event::TurnStarted {
                    thread_id, turn_id, ..
                } => {
                    let started = message.take();
                    let from_user = started.as_ref().is_some_and(QueuedMessage::typed);
                    let (prompt, attachments) = started
                        .map(|message| (message.text, message.attachments))
                        .unwrap_or_default();
                    start_turn(
                        self,
                        thread_id,
                        turn_id,
                        prompt,
                        attachments,
                        None,
                        from_user,
                    );
                }
                Event::ThreadCreated { thread } if thread.worktree_path.is_none() => {
                    refresh_branches(self.this.clone(), vec![thread.id.clone()]);
                }
                Event::ProjectCreated { project } => {
                    let watched = (project.id.clone(), project.workspace_root.clone());
                    watch_projects(self.this.clone(), vec![watched]);
                }
                Event::ProjectRemoved { project_id } => {
                    if let Some(watcher) = &mut self.watcher {
                        watcher.unwatch(project_id);
                    }
                    self.repositories.remove(project_id);
                    self.origins_read.remove(project_id);
                    self.origin_failures.remove(project_id);
                    self.origin_generations.remove(project_id);
                    self.root_branches.remove(project_id);
                }
                Event::ThreadDeleted { thread_id } => self.forget_thread(thread_id),
                _ => {}
            }
        }
        if let (Some(message), Some(thread_id)) = (message, joining) {
            self.join_turn(&thread_id, message);
        }
    }

    /// Marks `folders` as ones git changes outside the lock for `thread_id`. Refused while
    /// other git work runs on the thread or in one of the folders.
    pub(crate) fn begin_op(
        &mut self,
        thread_id: &str,
        folders: &[&str],
    ) -> Result<WorkspaceOp, CommandError> {
        let folders: Vec<String> = folders
            .iter()
            .map(|folder| git::normalize(folder))
            .collect();
        let taken = self.thread_ops.contains_key(thread_id)
            || folders
                .iter()
                .any(|folder| self.folder_ops.contains(folder));
        if taken {
            return Err(CommandError::ThreadBusy {
                thread_id: thread_id.to_owned(),
            });
        }
        self.link_requests.remove(thread_id);
        self.thread_ops.insert(thread_id.to_owned(), Vec::new());
        self.folder_ops.extend(folders.iter().cloned());
        Ok(WorkspaceOp {
            thread_id: thread_id.to_owned(),
            folders,
        })
    }

    /// Ends git work [`State::begin_op`] started: runs `first`, then the messages sent to the
    /// thread meanwhile, then the turns that waited for its folders. Returns how `first` went.
    pub(crate) fn end_op(
        &mut self,
        op: WorkspaceOp,
        first: Option<Command>,
    ) -> Result<(), CommandError> {
        let held = self.thread_ops.remove(&op.thread_id).unwrap_or_default();
        for folder in &op.folders {
            self.folder_ops.remove(folder);
        }
        let result = first.map_or(Ok(()), |command| self.run_command(command));
        for command in held {
            if self.queue_to_switch(&command) {
                continue;
            }
            if let Err(error) = self.run_command(command) {
                eprintln!("hoshi: failed to send a message held for git work: {error}");
            }
        }
        self.start_next_queued(&op.thread_id);
        for folder in &op.folders {
            self.start_parked(folder);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn answer_labels_stay_outside_code() {
        let source = "```text\n[Image #1]\n```";
        assert_eq!(
            number_answer(source, [1, 0], [1, 0]),
            format!("{source}\n\n[Image #2]")
        );
    }
}
