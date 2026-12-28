//! `thread_launch`: an agent starts threads of the user's own in its project, as the user
//! would from the sidebar. Nothing comes back to the agent that started them.

use crate::delegation::{ChildModel, Target, child_model, new_id};
use crate::{State, WorkspaceOp, WorktreePlan, lock};
use hoshi_core::{Command, CommandError, ThreadWorkspace};
use serde_json::{Value, json};
use std::sync::{Mutex, Weak};
use std::thread;

pub(crate) const TOOL: &str = "thread_launch";
pub(crate) const MAX_THREADS: usize = 10;
const NEXT: &str = "Each runs on its own, in the user's sidebar; nothing comes back here. Read one later with thread_read.";

/// A thread to launch, checked under the lock; its worktree, when it has one, is made
/// outside it.
struct Launching {
    thread_id: String,
    prompt: String,
    create: Command,
    worktree: Option<(WorktreePlan, WorkspaceOp)>,
}

/// `thread_launch` from the MCP server: each thread is checked and created in turn, its
/// worktree outside the lock.
pub(crate) fn launch_threads(
    state: &Weak<Mutex<State>>,
    caller: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let specs = arguments["threads"]
        .as_array()
        .filter(|specs| !specs.is_empty())
        .ok_or("`threads` needs at least one thread")?;
    if specs.len() > MAX_THREADS {
        return Err(format!("launch at most {MAX_THREADS} threads at once"));
    }
    let shared = state.upgrade().ok_or("hoshi is closing")?;
    let mut launched = Vec::new();
    for spec in specs {
        let result = (|| {
            let target = lock(&shared).delegation_target(caller, spec)?;
            let target = Target::read(target);
            let mut launching = lock(&shared).plan_launch(caller, spec, &target)?;
            let created = launching.worktree.as_ref().map(|(plan, _)| plan.create());
            lock(&shared).finish_launch(caller, &mut launching, created)
        })();
        match result {
            Ok(thread) => launched.push(thread),
            Err(error) if specs.len() == 1 => return Err(error),
            Err(error) => launched.push(json!({ "error": error })),
        }
    }
    Ok(json!({ "threads": launched, "next": NEXT }))
}

impl State {
    /// Checks one thread of a `thread_launch` call: it runs on what it names or what the
    /// caller runs on, never in broader modes than the caller's running turn or thread.
    fn plan_launch(
        &mut self,
        caller: &str,
        spec: &Value,
        target: &Target,
    ) -> Result<Launching, String> {
        let parent = self
            .model
            .thread(caller)
            .cloned()
            .ok_or("this thread no longer exists")?;
        let prompt = spec["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .ok_or("`prompt` is empty")?
            .to_owned();
        let limit = self.mode_limit(&parent);
        let plan = spec["plan"].as_bool();
        if limit.plan && plan == Some(false) {
            return Err(
                "this thread is in plan mode, so the threads it launches plan too: leave `plan` out"
                    .into(),
            );
        }
        let ChildModel {
            model,
            effort,
            fast_mode,
            ultracode,
        } = child_model(&parent, target, spec)?;
        let base = spec["base"]
            .as_str()
            .map(str::trim)
            .filter(|base| !base.is_empty());
        let isolated = spec["worktree"].as_bool().unwrap_or(false);
        if base.is_some() && !isolated {
            return Err("`base` goes with `worktree`: true".into());
        }
        let thread_id = new_id();
        let worktree = match (isolated, parent.project_id.as_deref()) {
            (false, _) => None,
            (true, None) => return Err("a chat has no repository: leave `worktree` out".into()),
            (true, Some(project)) => {
                let mut plan = self
                    .plan_worktree(
                        &thread_id,
                        project,
                        &hoshi_core::ThreadWorkspace::NewWorktree,
                    )
                    .map_err(|error| error.to_string())?;
                plan.base = base.map(str::to_owned);
                let path = plan.path.to_string_lossy().into_owned();
                let op = self
                    .begin_op(&thread_id, &[&path])
                    .map_err(|error| error.to_string())?;
                Some((plan, op))
            }
        };
        let title = spec["title"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let create = Command::ThreadCreate {
            thread_id: thread_id.clone(),
            project_id: parent.project_id.clone(),
            title,
            workspace: if worktree.is_some() {
                ThreadWorkspace::NewWorktree
            } else {
                ThreadWorkspace::Local
            },
            provider: target.provider.clone(),
            model,
            effort,
            fast_mode,
            ultracode,
            access_mode: limit.access,
            plan_mode: limit.plan || plan.unwrap_or(false),
        };
        Ok(Launching {
            thread_id,
            prompt,
            create,
            worktree,
        })
    }

    /// Creates the thread, in the worktree `created` made if it has one, and sends it its
    /// first message.
    fn finish_launch(
        &mut self,
        caller: &str,
        launching: &mut Launching,
        created: Option<Result<ThreadWorkspace, CommandError>>,
    ) -> Result<Value, String> {
        let thread_id = launching.thread_id.clone();
        let mut create = launching.create.clone();
        let op = match (launching.worktree.take(), created) {
            (Some((plan, op)), Some(Ok(made))) => {
                if let Command::ThreadCreate { workspace, .. } = &mut create {
                    *workspace = made;
                }
                Some((plan, op))
            }
            (Some((_, op)), Some(Err(error))) => {
                self.end_op(op, None).map_err(|error| error.to_string())?;
                return Err(error.to_string());
            }
            _ => None,
        };
        let made = match &op {
            Some(_) => self.run_prepared(create),
            None => self.run_command(create),
        };
        if let Err(error) = made {
            if let Some((plan, op)) = op {
                thread::spawn(move || plan.discard());
                self.end_op(op, None).map_err(|error| error.to_string())?;
            }
            return Err(error.to_string());
        }
        self.agent_instructs(caller, &thread_id);
        let send = Command::MessageSend {
            thread_id: thread_id.clone(),
            message_id: new_id(),
            text: launching.prompt.clone(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Agent,
        };
        match op {
            Some((_, op)) => {
                self.start_worktree_setup(&thread_id);
                self.end_op(op, Some(send))
            }
            None => self.run_command(send),
        }
        .map_err(|error| error.to_string())?;
        let thread = self
            .model
            .thread(&thread_id)
            .ok_or("the thread was deleted at once")?;
        let mut launched = json!({ "threadId": thread_id });
        if let Some(branch) = thread.worktree_path.as_ref().and(thread.branch.as_ref()) {
            launched["branch"] = json!(branch);
        }
        Ok(launched)
    }
}
