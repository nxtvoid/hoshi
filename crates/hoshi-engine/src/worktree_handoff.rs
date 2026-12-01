//! `move_to_worktree`: the agent moves its own thread from the project root onto a new
//! branch in a new worktree, where the thread's next turns run.

use crate::{State, WorkspaceOp, WorktreePlan, delegation, git, lock, now};
use hoshi_core::{Command, ThreadWorkspace, TurnOutcome, record_worktree};
use serde_json::{Value, json};
use std::sync::{Mutex, Weak};
use std::thread;

pub(crate) const TOOL: &str = "move_to_worktree";
const NEXT: &str =
    "End your turn now: this turn goes on in the project root; the next one runs in the worktree.";

/// A move checked under the lock, its worktree to make outside it.
struct Moving {
    plan: WorktreePlan,
    op: WorkspaceOp,
    setup: bool,
    prompt: Option<String>,
    turn_id: Option<String>,
}

/// `move_to_worktree` from the MCP server: git makes the worktree outside the lock.
pub(crate) fn move_to_worktree(
    state: &Weak<Mutex<State>>,
    caller: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let shared = state.upgrade().ok_or("hoshi is closing")?;
    let moving = lock(&shared).plan_move(caller, arguments)?;
    let created = moving.plan.create();
    lock(&shared).finish_move(caller, moving, created)
}

impl State {
    fn plan_move(&mut self, caller: &str, arguments: &Value) -> Result<Moving, String> {
        let thread = self
            .model
            .thread(caller)
            .ok_or("this thread no longer exists")?;
        let project = thread
            .project_id
            .clone()
            .ok_or("a chat has no repository to make a worktree of")?;
        if let Some(path) = &thread.worktree_path {
            return Err(format!("this thread already works in worktree {path}"));
        }
        if thread.active_turn_id.is_none() {
            return Err("move_to_worktree works only while this thread's turn runs".into());
        }
        let text = |key: &str| {
            arguments[key]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let mut plan = self
            .plan_worktree(caller, &project, None)
            .map_err(|error| error.to_string())?;
        if let Some(branch) = text("branch") {
            plan.branch = branch;
        }
        if git::branch_tip(&plan.root, &plan.branch).is_some() {
            return Err(format!(
                "branch {} already exists: name a new one in `branch`",
                plan.branch
            ));
        }
        plan.base = text("base");
        let path = plan.path.to_string_lossy().into_owned();
        let op = self
            .begin_op(caller, &[&path])
            .map_err(|error| error.to_string())?;
        Ok(Moving {
            plan,
            op,
            setup: arguments["setup"].as_bool().unwrap_or(true),
            prompt: text("prompt"),
            turn_id: self.turns.get(caller).map(|turn| turn.id.clone()),
        })
    }

    /// Moves the thread into the worktree `created` made: the running turn's changes are
    /// read there from now on, the setup starts, and `prompt` waits for the turn to end.
    fn finish_move(
        &mut self,
        caller: &str,
        moving: Moving,
        created: Result<ThreadWorkspace, hoshi_core::CommandError>,
    ) -> Result<Value, String> {
        let Moving {
            plan,
            op,
            setup,
            prompt,
            turn_id: moving_turn,
        } = moving;
        let (path, branch) = match created {
            Ok(ThreadWorkspace::Worktree { path, branch }) => (path, branch),
            other => {
                self.end_op(op, None).map_err(|error| error.to_string())?;
                return Err(other.err().map_or_else(
                    || "the worktree wasn't made".to_owned(),
                    |error| error.to_string(),
                ));
            }
        };
        let still_root = self
            .model
            .thread(caller)
            .is_some_and(|thread| thread.worktree_path.is_none());
        if !still_root {
            thread::spawn(move || plan.discard());
            self.end_op(op, None).map_err(|error| error.to_string())?;
            return Err("this thread moved meanwhile; the new worktree was removed".into());
        }
        let events = record_worktree(
            &self.model,
            caller,
            path.clone(),
            Some(branch.clone()),
            false,
        );
        if let Err(error) = self.commit(&events, &now()) {
            thread::spawn(move || plan.discard());
            self.end_op(op, None).map_err(|error| error.to_string())?;
            return Err(error.to_string());
        }
        self.pull_requests.check_soon(caller);
        let turn_id = self.turns.get_mut(caller).map(|turn| {
            if let Some(workspace) = &mut turn.workspace {
                workspace.moved = true;
            }
            turn.id.clone()
        });
        if let Some(turn_id) = &turn_id {
            self.follow_turn(caller, turn_id, &path, true);
        }
        let setup = match (setup, self.setup_launch(caller)) {
            (false, _) => "skipped",
            (true, None) => "none",
            (true, Some(launch)) => {
                self.run_worktree_setup(launch);
                "started"
            }
        };
        if let Some(prompt) = &prompt
            && turn_id.is_some()
            && turn_id == moving_turn
        {
            self.continuations.insert(caller.to_owned(), prompt.clone());
        }
        self.end_op(op, None).map_err(|error| error.to_string())?;
        let mut moved = json!({
            "worktreePath": path,
            "branch": branch,
            "setup": setup,
            "next": NEXT,
        });
        if prompt.is_some() {
            moved["prompt"] = json!("runs there once this turn ends");
        }
        Ok(moved)
    }

    /// Once the turn that moved the thread to a worktree completes, the thread goes on there
    /// with what its agent asked for. A turn stopped or failed leaves that to the user.
    pub(crate) fn continue_in_worktree(&mut self, thread_id: &str, outcome: &TurnOutcome) {
        let Some(prompt) = self.continuations.remove(thread_id) else {
            return;
        };
        if *outcome != TurnOutcome::Completed {
            return;
        }
        let send = Command::MessageSend {
            thread_id: thread_id.to_owned(),
            message_id: delegation::new_id(),
            text: prompt,
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::Agent,
        };
        if let Err(error) = self.run_command(send) {
            eprintln!("hoshi: failed to go on in the new worktree: {error}");
        }
    }
}
