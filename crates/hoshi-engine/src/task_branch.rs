use crate::*;
use serde_json::{Value, json};

pub(crate) fn adopt(
    weak: &Weak<Mutex<State>>,
    caller: &str,
    args: &Value,
) -> Result<Value, String> {
    let shared = weak.upgrade().ok_or("hoshi is closing")?;
    let branch = args["branch"].as_str().ok_or("expected a branch")?;
    let task = args["taskId"].as_str().ok_or("expected a taskId")?;
    let (parent, child, op) = {
        let mut state = lock(&shared);
        let thread = state
            .model
            .thread(caller)
            .ok_or("thread no longer exists")?;
        let delegated = state
            .model
            .thread(task)
            .filter(|t| {
                t.parent_thread_id.as_deref() == Some(caller) && t.project_id == thread.project_id
            })
            .ok_or("expected a task delegated by this thread")?;
        if thread.parent_thread_id.is_some()
            || thread.worktree_released
            || delegated.worktree_released
            || !delegated.task_answered
            || delegated.status != ThreadStatus::Idle
            || delegated.active_turn_id.is_some()
            || state.thread_ops.contains_key(task)
        {
            return Err("expected a finished task in its own worktree".into());
        }
        let parent = thread
            .worktree_path
            .clone()
            .ok_or("adoption requires a parent worktree")?;
        let child = delegated
            .worktree_path
            .clone()
            .ok_or("task has no worktree")?;
        if git::normalize(&parent) == git::normalize(&child)
            || state.model.threads().any(|t| {
                t.id != caller
                    && t.id != task
                    && t.worktree_path
                        .as_ref()
                        .is_some_and(|p| p == &child || p == &parent)
            })
        {
            return Err("adoption requires two unshared worktrees".into());
        }
        let op = state
            .begin_op(caller, &[&parent, &child])
            .map_err(|e| e.to_string())?;
        (parent, child, op)
    };
    let result = transfer(&parent, &child, branch);
    lock(&shared).end_op(op, None).map_err(|e| e.to_string())?;
    read_branches(weak, &[caller.to_owned(), task.to_owned()]);
    result.map(|replacement| json!({"branch":branch,"taskBranch":replacement}))
}

fn transfer(parent: &str, child: &str, branch: &str) -> Result<String, String> {
    if !git::common_dir(parent).is_some_and(|dir| Some(dir) == git::common_dir(child)) {
        return Err("the worktrees belong to different repositories".into());
    }
    if git::current_branch(child).as_deref() != Some(branch)
        || git::current_branch(parent).is_none()
        || git::branch_tip(parent, branch).is_none()
    {
        return Err(
            "expected the task's current local branch and an attached parent branch".into(),
        );
    }
    if !git::is_clean(parent)? || !git::is_clean(child)? {
        return Err("both worktrees must be clean before adopting a branch".into());
    }
    let replacement = format!("hoshi/{}", delegation::new_id());
    git::stdout(child, &["switch", "-c", &replacement])?;
    if let Err(error) = git::stdout(parent, &["switch", "--no-guess", "--", branch]) {
        git::stdout(child, &["switch", "--no-guess", "--", branch])
            .map_err(|rollback| format!("{error}; could not restore task branch: {rollback}"))?;
        return Err(error);
    }
    Ok(replacement)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transfers_only_a_clean_task_branch() {
        let repo = git::tests::temp_repository("transfer-task");
        let parent = repo.to_str().unwrap();
        let path = repo.with_extension("task");
        git::add_worktree(parent, &path, "feature").unwrap();
        let child = path.to_str().unwrap();
        assert!(transfer(parent, child, "main").is_err());
        std::fs::write(path.join("pending"), "work").unwrap();
        assert!(transfer(parent, child, "feature").is_err());
        assert_eq!(git::current_branch(child).as_deref(), Some("feature"));
        std::fs::remove_file(path.join("pending")).unwrap();
        let replacement = transfer(parent, child, "feature").unwrap();
        assert_eq!(git::current_branch(parent).as_deref(), Some("feature"));
        assert_eq!(git::current_branch(child), Some(replacement));
        git::remove_worktree(parent, child).unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }
}
