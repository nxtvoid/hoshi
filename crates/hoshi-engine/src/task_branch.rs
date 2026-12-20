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
            || state.answers_again(task)
            || state
                .lingering
                .get(task)
                .is_some_and(|work| work.has_work_ahead())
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
        let parent_path = git::normalize(&parent);
        let child_path = git::normalize(&child);
        if parent_path == child_path
            || state.model.threads().any(|t| {
                t.id != caller
                    && t.id != task
                    && t.worktree_path.as_ref().is_some_and(|p| {
                        let path = git::normalize(p);
                        path == child_path || path == parent_path
                    })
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
    let original = git::current_branch(parent).ok_or("expected an attached parent branch")?;
    let current = git::current_branch(child).ok_or("expected an attached task branch")?;
    let tip = git::branch_tip(parent, branch).ok_or("task branch is missing")?;
    if !git::is_clean(parent)? || !git::is_clean(child)? {
        return Err("both worktrees must be clean before adopting a branch".into());
    }
    let replacement = move_branch(parent, child, branch, &original, &current, &tip)?;
    for (dir, expected) in [(parent, branch), (child, replacement.as_str())] {
        if git::current_branch(dir).as_deref() != Some(expected)
            || git::branch_tip(dir, expected).as_ref() != Some(&tip)
        {
            let error = format!(
                "Branch changed during transfer. Inspect {branch} and {replacement}; expected {tip}"
            );
            if original != branch
                && git::current_branch(parent).as_deref() == Some(branch)
                && git::is_clean(parent)?
            {
                let rollback = switch(parent, &original);
                if git::current_branch(parent).as_deref() != Some(&original) {
                    return Err(format!(
                        "{error}. Failed to restore {original}: {rollback:?}"
                    ));
                }
                if git::branch_tip(child, &replacement).as_ref() == Some(&tip) {
                    return restore(parent, child, &original, branch, &replacement, error);
                }
            }
            return Err(error);
        }
    }
    if !git::is_clean(parent)? || !git::is_clean(child)? {
        return Err(
            "A worktree changed during transfer. Inspect both worktrees before retrying adoption."
                .into(),
        );
    }
    finish(child, &replacement);
    Ok(replacement)
}

fn move_branch(
    parent: &str,
    child: &str,
    branch: &str,
    original: &str,
    current: &str,
    tip: &str,
) -> Result<String, String> {
    let marker = json!([parent, child, original, branch, tip]).to_string();
    let replacement = if current == branch {
        let name = format!("hoshi/{}", delegation::new_id());
        git::stdout(child, &["branch", &name, tip])?;
        git::set_branch_config(child, &name, "hoshi-transfer", &marker)?;
        if let Err(error) = switch(child, &name) {
            return restore(parent, child, original, branch, &name, error);
        }
        name
    } else if current.starts_with("hoshi/")
        && git::branch_tip(child, current).as_deref() == Some(tip)
    {
        let pending = git::branch_config(child, current, "hoshi-transfer");
        if original == branch {
            let completed = git::branch_config(child, current, "hoshi-adopted");
            let matches = pending
                .as_ref()
                .or(completed.as_ref())
                .and_then(|value| serde_json::from_str::<[String; 5]>(value).ok())
                .is_some_and(|[from, to, _, target, sha]| {
                    from == parent && to == child && target == branch && sha == tip
                });
            if matches {
                return Ok(current.to_owned());
            }
        }
        if pending.as_deref() != Some(&marker) {
            return Err("expected a matching interrupted task transfer".into());
        }
        current.to_owned()
    } else {
        return Err("expected the task's current local branch".into());
    };
    if let Err(error) = switch(parent, branch) {
        return restore(parent, child, original, branch, &replacement, error);
    }
    Ok(replacement)
}

fn finish(child: &str, replacement: &str) {
    let Some(marker) = git::branch_config(child, replacement, "hoshi-transfer") else {
        return;
    };
    if git::set_branch_config(child, replacement, "hoshi-adopted", &marker).is_err() {
        return;
    }
    clear_pending(child, replacement);
}

fn clear_pending(child: &str, replacement: &str) {
    let key = format!("branch.{replacement}.hoshi-transfer");
    let _ = git::stdout(child, &["config", "--unset", &key]);
}

fn switch(dir: &str, branch: &str) -> Result<(), String> {
    git::stdout(dir, &["switch", "--no-guess", "--", branch]).map(|_| ())
}

fn restore(
    parent: &str,
    child: &str,
    original: &str,
    branch: &str,
    replacement: &str,
    error: String,
) -> Result<String, String> {
    let owner = git::current_branch(parent);
    let task = git::current_branch(child);
    if task.as_deref() == Some(replacement)
        && owner.as_deref() == Some(original)
        && git::is_clean(child)?
    {
        let rollback = switch(child, branch);
        if git::current_branch(child).as_deref() != Some(branch) {
            return Err(format!(
                "{error}; could not restore task branch: {rollback:?}. Retry adoption to resume"
            ));
        }
    }
    if git::current_branch(child).as_deref() == Some(branch) {
        clear_pending(child, replacement);
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resumes_an_interrupted_transfer_and_checks_failed_switches() {
        let repo = git::tests::temp_repository("resume-task");
        let parent = repo.to_str().unwrap();
        let path = repo.with_extension("task");
        git::add_worktree(parent, &path, "feature").unwrap();
        let child = path.to_str().unwrap();
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(transfer(parent, child, "feature").is_err());
        assert_eq!(git::current_branch(child).as_deref(), Some("feature"));
        let name = "hoshi/recovery";
        let tip = git::branch_tip(parent, "feature").unwrap();
        let marker = json!([parent, child, "main", "feature", tip]).to_string();
        assert!(git::stdout(child, &["switch", "-c", name]).is_err());
        git::set_branch_config(child, name, "hoshi-transfer", &marker).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nprintf dirty > dirty.txt\nexit 1\n").unwrap();
        assert!(transfer(parent, child, "feature").is_err());
        assert_eq!(git::current_branch(parent).as_deref(), Some("feature"));
        assert!(git::branch_config(child, name, "hoshi-adopted").is_none());
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty.txt")).unwrap(),
            "dirty"
        );
        std::fs::remove_file(&hook).unwrap();
        std::fs::remove_file(repo.join("dirty.txt")).unwrap();
        assert_eq!(transfer(parent, child, "feature").unwrap(), name);
        assert_eq!(transfer(parent, child, "feature").unwrap(), name);
        git::set_branch_config(child, name, "hoshi-transfer", &marker).unwrap();
        assert_eq!(transfer(parent, child, "feature").unwrap(), name);
        assert!(git::branch_config(child, name, "hoshi-transfer").is_none());
        assert_eq!(git::current_branch(parent).as_deref(), Some("feature"));
        git::remove_worktree(parent, child).unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn rejects_a_task_tip_moved_during_the_parent_switch() {
        let repo = git::tests::temp_repository("transfer-race");
        let parent = repo.to_str().unwrap();
        let path = repo.with_extension("task");
        git::add_worktree(parent, &path, "feature").unwrap();
        let child = path.to_str().unwrap();
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            r#"#!/bin/sh
if test "$(git branch --show-current)" = feature; then
    rm "$0"
    git commit --allow-empty -m moved
fi
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(
            transfer(parent, child, "feature")
                .unwrap_err()
                .contains("changed during transfer")
        );
        assert_eq!(git::current_branch(parent).as_deref(), Some("main"));
        assert_eq!(git::current_branch(child).as_deref(), Some("feature"));
        let moved = git::branch_tip(child, "feature").unwrap();
        assert_ne!(git::branch_tip(parent, "main").unwrap(), moved);
        let replacement = transfer(parent, child, "feature").unwrap();
        assert_eq!(git::branch_tip(child, &replacement), Some(moved));
        git::remove_worktree(parent, child).unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }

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
