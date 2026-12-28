use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const BRANCH_READ_ATTEMPTS: usize = 3;
const BRANCH_READ_RETRY_DELAY: Duration = Duration::from_millis(25);
const WORKTREE_LIST_ATTEMPTS: usize = 3;
const WORKTREE_LIST_RETRY_DELAY: Duration = Duration::from_millis(25);
#[cfg(windows)]
const REMOVE_WORKTREE_RETRIES: u32 = 5;
#[cfg(windows)]
const REMOVE_WORKTREE_RETRY_STEP: Duration = Duration::from_millis(50);

/// The branch checked out in `dir`, or `None` outside a repository or on a detached HEAD.
pub fn current_branch(dir: &str) -> Option<String> {
    read_current_branch(dir).ok().flatten()
}

/// The branch checked out in `dir`: `Ok(Some(branch))` when attached, `Ok(None)` on a detached
/// HEAD or outside a repository, or `Err` when git failed to read it.
pub fn read_current_branch(dir: &str) -> Result<Option<String>, String> {
    let mut last_error = String::new();
    for attempt in 0..BRANCH_READ_ATTEMPTS {
        let mut command = command(dir, &["branch", "--show-current"]);
        command.env("LC_ALL", "C");
        match execute(command, Pace::Quick, None) {
            Ok(output) if output.status.success() => {
                let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                return Ok((!branch.is_empty()).then_some(branch));
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                if stderr
                    .to_ascii_lowercase()
                    .contains("not a git repository (or any ")
                    && !Path::new(dir).join(".git").exists()
                {
                    return Ok(None);
                }
                last_error = if stderr.is_empty() {
                    format!("git branch failed with {}", output.status)
                } else {
                    stderr
                };
            }
            Err(error) => {
                let stop = matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::WouldBlock
                );
                last_error = error.to_string();
                if stop {
                    return Err(last_error);
                }
            }
        }
        if attempt + 1 < BRANCH_READ_ATTEMPTS && Path::new(dir).is_dir() {
            thread::sleep(BRANCH_READ_RETRY_DELAY);
        } else {
            break;
        }
    }
    Err(last_error)
}

pub fn is_repository(dir: &str) -> bool {
    git(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|output| output.status.success())
}

/// Creates `branch` from the repository's current HEAD, checked out at `path`.
pub fn add_worktree(repository: &str, path: &Path, branch: &str) -> Result<(), String> {
    add_worktree_from(repository, path, branch, "HEAD")
}

/// Creates `branch` from `start`, a branch or commit, checked out at `path`.
pub fn add_worktree_from(
    repository: &str,
    path: &Path,
    branch: &str,
    start: &str,
) -> Result<(), String> {
    let path = path.to_string_lossy();
    slow(repository, &["worktree", "add", "-b", branch, &path, start]).map(|_| ())
}

/// Checks out an existing `branch` in a new worktree at `path`: the local branch when there
/// is one, otherwise origin's, fetched first and tracked.
pub fn add_branch_worktree(repository: &str, path: &Path, branch: &str) -> Result<(), String> {
    let path = path.to_string_lossy();
    let _ = stdout(repository, &["worktree", "prune"]);
    let local = format!("refs/heads/{branch}");
    if stdout(repository, &["rev-parse", "--verify", "--quiet", &local]).is_ok() {
        return slow(repository, &["worktree", "add", &path, branch]).map(|_| ());
    }
    let remote = format!("refs/remotes/origin/{branch}");
    slow(
        repository,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+refs/heads/{branch}:{remote}"),
        ],
    )?;
    slow(
        repository,
        &["worktree", "add", "--track", "-b", branch, &path, &remote],
    )
    .map(|_| ())
}

/// Removes a worktree that has no uncommitted changes. Git refuses otherwise,
/// which keeps unsaved work; the branch always stays.
pub fn remove_worktree(repository: &str, path: &str) -> Result<(), String> {
    let exclusive = reserve_removal(path)?;
    #[cfg(windows)]
    let normalized = normalize(path);
    #[cfg(windows)]
    let registered =
        worktrees(repository).is_some_and(|list| list.iter().any(|p| dir_key(p) == exclusive.key));
    let removed = slow(repository, &["worktree", "remove", path]).map(|_| ());
    #[cfg(windows)]
    if removed.is_err()
        && registered
        && finish_deregistered_worktree_removal(repository, &normalized, &exclusive.key)
    {
        return Ok(());
    }
    drop(exclusive);
    removed
}

#[cfg(windows)]
fn finish_deregistered_worktree_removal(repository: &str, path: &str, key: &str) -> bool {
    let dir = Path::new(path);
    if !worktrees(repository).is_some_and(|list| list.iter().all(|p| dir_key(p) != key)) {
        return false;
    }
    for attempt in 1..=REMOVE_WORKTREE_RETRIES {
        match std::fs::remove_dir(dir) {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(error)
                if (error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(32 | 33)))
                    && attempt < REMOVE_WORKTREE_RETRIES =>
            {
                thread::sleep(REMOVE_WORKTREE_RETRY_STEP * attempt);
            }
            Err(_) => return false,
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: Option<String>,
    pub prunable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeReadiness {
    Ready,
    Incomplete,
    CheckoutPending,
    Invalid,
}

/// Every worktree of the repository at `dir`, the main one included, as normalized paths.
pub fn worktrees(dir: &str) -> Option<Vec<String>> {
    Some(
        worktree_entries(dir)?
            .into_iter()
            .map(|entry| entry.path)
            .collect(),
    )
}

/// Every worktree entry of the repository at `dir`, with normalized paths.
pub fn worktree_entries(dir: &str) -> Option<Vec<WorktreeEntry>> {
    for attempt in 0..WORKTREE_LIST_ATTEMPTS {
        let mut command = command(dir, &["worktree", "list", "--porcelain"]);
        command.env("LC_ALL", "C");
        match execute(command, Pace::Quick, None) {
            Ok(output) if output.status.success() => {
                let listing = String::from_utf8_lossy(&output.stdout);
                let entries = parse_worktree_entries(&listing)
                    .into_iter()
                    .map(|mut entry| {
                        entry.path = normalize(&entry.path);
                        entry
                    })
                    .collect();
                return Some(entries);
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
                if stderr.contains("not a git repository") {
                    return None;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return None;
            }
            Err(_) => {}
        }
        if attempt + 1 < WORKTREE_LIST_ATTEMPTS && Path::new(dir).is_dir() {
            thread::sleep(WORKTREE_LIST_RETRY_DELAY);
        } else {
            break;
        }
    }
    None
}

fn parse_worktree_entries(listing: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    let finish = |entries: &mut Vec<WorktreeEntry>, current: &mut Option<WorktreeEntry>| {
        if let Some(entry) = current.take() {
            entries.push(entry);
        }
    };
    for raw in listing.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            finish(&mut entries, &mut current);
        } else if let Some(path) = line.strip_prefix("worktree ") {
            finish(&mut entries, &mut current);
            current = Some(WorktreeEntry {
                path: path.to_owned(),
                head: None,
                branch: None,
                detached: false,
                bare: false,
                locked: None,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = Some(head.to_owned());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch = Some(branch.to_owned());
            } else if line == "detached" {
                entry.detached = true;
            } else if line == "bare" {
                entry.bare = true;
            } else if line == "locked" {
                entry.locked = Some(String::new());
            } else if let Some(reason) = line.strip_prefix("locked ") {
                entry.locked = Some(reason.to_owned());
            } else if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    finish(&mut entries, &mut current);
    entries
}

pub fn worktree_readiness(repository: &str, entry: &WorktreeEntry) -> WorktreeReadiness {
    if entry.prunable || entry.bare {
        return WorktreeReadiness::Invalid;
    }
    let path = Path::new(&entry.path);
    if !path.is_dir() {
        return WorktreeReadiness::Invalid;
    }
    let dot_git = path.join(".git");
    if !dot_git.exists() {
        return WorktreeReadiness::Incomplete;
    }
    let mut admin_dir = None;
    if dot_git.is_dir() {
        if common_dir(&entry.path) != common_dir(repository) {
            return WorktreeReadiness::Invalid;
        }
    } else if dot_git.is_file() {
        let Some(gitdir) = linked_git_dir(path) else {
            return WorktreeReadiness::Incomplete;
        };
        if gitdir.is_dir() {
            let commondir_file = gitdir.join("commondir");
            if !commondir_file.exists() {
                return WorktreeReadiness::Incomplete;
            }
            let Ok(raw_common) = std::fs::read_to_string(&commondir_file) else {
                return WorktreeReadiness::Incomplete;
            };
            let raw_common = raw_common.trim();
            if raw_common.is_empty() {
                return WorktreeReadiness::Incomplete;
            }
            if let Some(repo_common) = common_dir(repository) {
                let candidate_common = PathBuf::from(raw_common);
                let candidate_common = if candidate_common.is_absolute() {
                    candidate_common
                } else {
                    gitdir.join(candidate_common)
                };
                if Path::new(&normalize(&candidate_common.to_string_lossy())) != repo_common {
                    return WorktreeReadiness::Invalid;
                }
            }
            if gitdir.join("HEAD.lock").exists() || gitdir.join("index.lock").exists() {
                return WorktreeReadiness::Incomplete;
            }
            admin_dir = Some(gitdir);
        }
    } else {
        return WorktreeReadiness::Incomplete;
    }
    let valid_head = entry.branch.is_some()
        || (entry.detached && entry.head.as_deref().is_some_and(|oid| !is_zero_oid(oid)));
    if !valid_head {
        return WorktreeReadiness::Incomplete;
    }
    if entry.locked.as_deref() == Some("initializing") {
        return WorktreeReadiness::CheckoutPending;
    }
    if entry.locked.is_some()
        && admin_dir
            .as_ref()
            .is_some_and(|dir| !dir.join("index").exists())
    {
        return WorktreeReadiness::CheckoutPending;
    }
    WorktreeReadiness::Ready
}

fn linked_git_dir(worktree_path: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(worktree_path.join(".git")).ok()?;
    let target = content.trim().strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let target = PathBuf::from(target);
    Some(if target.is_absolute() {
        target
    } else {
        worktree_path.join(target)
    })
}

fn is_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|byte| byte == b'0')
}

/// Checks out an existing `branch` in a new worktree at `path`, as it was before it was
/// removed.
pub fn restore_worktree(repository: &str, path: &str, branch: &str) -> Result<(), String> {
    // A folder deleted by hand leaves an entry that would block the path.
    let _ = stdout(repository, &["worktree", "prune"]);
    slow(repository, &["worktree", "add", path, branch]).map(|_| ())
}

/// Why the worktree at `path` is locked: `Some` with git's reason (maybe empty) when it is.
pub fn lock_reason(repository: &str, path: &str) -> Option<String> {
    let wanted = normalize(path);
    worktree_entries(repository)?
        .into_iter()
        .find(|entry| entry.path == wanted)
        .and_then(|entry| entry.locked)
}

pub fn unlock_worktree(repository: &str, path: &str) -> Result<(), String> {
    stdout(repository, &["worktree", "unlock", path]).map(|_| ())
}

/// Forgets worktrees whose folder is gone.
pub fn prune_worktrees(repository: &str) {
    let _ = stdout(repository, &["worktree", "prune"]);
}

/// Whether `dir` has no uncommitted changes and no untracked files.
pub fn is_clean(dir: &str) -> Result<bool, String> {
    stdout(dir, &["status", "--porcelain", "--untracked-files=normal"])
        .map(|output| output.trim().is_empty())
}

/// The commit a local branch points to; `None` when there is no such branch.
pub fn branch_tip(repository: &str, branch: &str) -> Option<String> {
    let reference = format!("refs/heads/{branch}");
    stdout(
        repository,
        &["rev-parse", "--verify", "--quiet", &reference],
    )
    .ok()
    .map(|output| output.trim().to_owned())
    .filter(|sha| !sha.is_empty())
}

pub fn branch_missing(repository: &str, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    git(repository, &["show-ref", "--verify", "--quiet", &reference])
        .is_ok_and(|out| out.status.code() == Some(1))
}

/// Whether some remote-tracking branch already holds `commit`.
pub fn on_a_remote(repository: &str, commit: &str) -> bool {
    stdout(repository, &["branch", "--remotes", "--contains", commit])
        .is_ok_and(|output| !output.trim().is_empty())
}

/// Whether `ancestor` is `descendant` or one of its parents. False when either is unknown here.
pub fn is_ancestor(repository: &str, ancestor: &str, descendant: &str) -> bool {
    stdout(
        repository,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .is_ok()
}

/// The branch a worktree hoshi made came from, kept in `branch.<branch>.hoshi-base`.
pub const BASE_CONFIG: &str = "hoshi-base";

/// `branch.<branch>.<key>` in the repository's config; `None` when unset.
pub fn branch_config(dir: &str, branch: &str, key: &str) -> Option<String> {
    let name = format!("branch.{branch}.{key}");
    stdout(dir, &["config", "--get", &name])
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `branch.<branch>.<key>` of every branch that has it set.
pub fn branches_config(dir: &str, key: &str) -> HashMap<String, String> {
    let pattern = format!(r"^branch\..*\.{key}$");
    let output = stdout(dir, &["config", "-z", "--get-regexp", &pattern]).unwrap_or_default();
    output
        .split('\0')
        .filter_map(|entry| {
            let (name, value) = entry.split_once('\n')?;
            let branch = name.strip_prefix("branch.")?.strip_suffix(key)?;
            let branch = branch.strip_suffix('.')?;
            let value = value.trim();
            (!value.is_empty()).then(|| (branch.to_owned(), value.to_owned()))
        })
        .collect()
}

pub fn set_branch_config(dir: &str, branch: &str, key: &str, value: &str) -> Result<(), String> {
    let name = format!("branch.{branch}.{key}");
    stdout(dir, &["config", &name, value]).map(|_| ())
}

/// Renames a local branch, its config and upstream with it, wherever it is checked out.
pub fn rename_branch(dir: &str, old: &str, new: &str) -> Result<(), String> {
    stdout(dir, &["branch", "-m", old, new]).map(|_| ())
}

/// Deletes a local branch, merged or not. Remote branches are never touched.
pub fn delete_branch(repository: &str, branch: &str) -> Result<(), String> {
    stdout(repository, &["branch", "-D", "--", branch]).map(|_| ())
}

/// Checks out `branch` in `dir`; git refuses when uncommitted changes would be lost.
pub fn switch(dir: &str, branch: &str) -> Result<(), String> {
    stdout(dir, &["switch", branch]).map(|_| ())
}

/// Where `origin` points, as configured. `Ok(None)` when `origin` is absent; `Err` when git
/// failed to read the repository's config.
pub fn read_origin_url(dir: &str) -> Result<Option<String>, String> {
    let mut command = command(dir, &["remote", "get-url", "origin"]);
    command.env("LC_ALL", "C");
    let output = execute(command, Pace::Quick, None).map_err(|error| error.to_string())?;
    if output.status.success() {
        let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok((!url.is_empty()).then_some(url));
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.code() == Some(2) || stderr.to_ascii_lowercase().contains("no such remote") {
        return Ok(None);
    }
    if stderr.is_empty() {
        Err(format!(
            "git remote get-url origin failed with {}",
            output.status
        ))
    } else {
        Err(stderr)
    }
}

/// The files whose change may change the config git reads for the checkout at `layout`: those it
/// reads, those it is told to include and the user's own, there or not, and `HEAD` when an
/// include depends on the branch.
pub fn config_files(dir: &str, layout: &Layout) -> Result<Vec<PathBuf>, String> {
    let listed = stdout(dir, &["config", "--list", "--show-origin", "-z"])?;
    let homes: Vec<PathBuf> = std::env::home_dir()
        .into_iter()
        .chain(std::env::var_os("HOME").map(PathBuf::from))
        .collect();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut add = |file: PathBuf| {
        if !files.contains(&file) {
            files.push(file);
        }
    };
    for home in &homes {
        add(home.join(".gitconfig"));
        add(home.join(".config").join("git").join("config"));
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        add(PathBuf::from(config).join("git").join("config"));
    }
    let mut entries = listed.split('\0');
    while let (Some(origin), Some(entry)) = (entries.next(), entries.next()) {
        let Some(file) = origin.strip_prefix("file:") else {
            continue;
        };
        let file = layout.top.join(file);
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        if key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path")) {
            match value.strip_prefix("~/") {
                Some(rest) => homes.iter().for_each(|home| add(home.join(rest))),
                None => add(file.parent().unwrap_or(&layout.top).join(value)),
            }
            if key.starts_with("includeif.onbranch:") {
                add(layout.git_dir.join("HEAD"));
            }
        }
        add(file);
    }
    Ok(files)
}

/// Where `origin` pushes, as resolved by git (including `remote.origin.pushurl` and
/// `url.*.pushInsteadOf`). `Ok(Vec::new())` when `origin` is absent.
pub fn read_origin_push_urls(dir: &str) -> Result<Vec<String>, String> {
    let mut command = command(dir, &["remote", "get-url", "--push", "--all", "origin"]);
    command.env("LC_ALL", "C");
    let output = execute(command, Pace::Quick, None).map_err(|error| error.to_string())?;
    if output.status.success() {
        let urls = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        return Ok(urls);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.code() == Some(2) || stderr.to_ascii_lowercase().contains("no such remote") {
        return Ok(Vec::new());
    }
    if stderr.is_empty() {
        Err(format!(
            "git remote get-url --push --all origin failed with {}",
            output.status
        ))
    } else {
        Err(stderr)
    }
}

/// Where `origin` points, as configured.
pub fn origin_url(dir: &str) -> Option<String> {
    read_origin_url(dir).ok().flatten()
}

/// Where the repository at a folder is.
pub struct Layout {
    /// The `.git` folder all its worktrees share.
    pub common_dir: PathBuf,
    /// The checkout's own: another folder in a linked worktree.
    git_dir: PathBuf,
    /// The top of the checkout, which git names its config files from.
    top: PathBuf,
}

/// `Ok(None)` when `dir` is not in a git repository; `Err` when git failed to inspect it.
/// Requires Git 2.31+ for `--path-format=absolute`.
pub fn read_layout(dir: &str) -> Result<Option<Layout>, String> {
    let mut command = command(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
            "--show-prefix",
        ],
    );
    command.env("LC_ALL", "C");
    let output = execute(command, Pace::Quick, None).map_err(|error| error.to_string())?;
    if output.status.success() {
        let printed = String::from_utf8_lossy(&output.stdout);
        let mut lines = printed.lines();
        let mut next = || lines.next().unwrap_or_default().trim();
        let (common_dir, git_dir, prefix) = (next(), next(), next());
        if common_dir.is_empty() {
            return Ok(None);
        }
        let inside = Path::new(prefix).components().count();
        let dir = PathBuf::from(normalize(dir));
        return Ok(Some(Layout {
            common_dir: PathBuf::from(normalize(common_dir)),
            git_dir: PathBuf::from(normalize(git_dir)),
            top: dir.ancestors().nth(inside).unwrap_or(&dir).to_owned(),
        }));
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr
        .to_ascii_lowercase()
        .contains("not a git repository (or any ")
        && !Path::new(dir).join(".git").exists()
    {
        return Ok(None);
    }
    if stderr.is_empty() {
        Err(format!(
            "git rev-parse --git-common-dir failed with {}",
            output.status
        ))
    } else {
        Err(stderr)
    }
}

/// The `.git` folder shared by the repository at `dir` and all its worktrees, as
/// [`read_layout`] finds it.
pub fn read_common_dir(dir: &str) -> Result<Option<PathBuf>, String> {
    read_layout(dir).map(|layout| layout.map(|layout| layout.common_dir))
}

/// The `.git` folder shared by the repository at `dir` and all its worktrees.
pub fn common_dir(dir: &str) -> Option<PathBuf> {
    read_common_dir(dir).ok().flatten()
}

/// Git prints forward slashes on Windows; paths compare equal once canonical.
pub fn normalize(path: &str) -> String {
    dunce::canonicalize(path)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// Runs git and returns what it printed; fails with git's own message.
pub fn stdout(dir: &str, args: &[&str]) -> Result<String, String> {
    run(dir, args, &[0])
}

/// For `git diff --no-index`, which exits with 1 when the files differ.
pub fn stdout_allowing_differences(dir: &str, args: &[&str]) -> Result<String, String> {
    run(dir, args, &[0, 1])
}

fn run(dir: &str, args: &[&str], success_codes: &[i32]) -> Result<String, String> {
    let output = git(dir, args).map_err(|error| error.to_string())?;
    printed(output, success_codes)
}

/// Like [`stdout`], with extra environment variables, such as another `GIT_INDEX_FILE`.
pub fn stdout_with_env(
    dir: &str,
    args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
) -> Result<String, String> {
    let mut command = command(dir, args);
    command.envs(env.iter().copied());
    let output = execute(command, Pace::Quick, None).map_err(|error| error.to_string())?;
    printed(output, &[0])
}

/// Like [`stdout`], writing `input` to git's standard input, as `--stdin` options read it.
pub fn stdout_with_input(dir: &str, args: &[&str], input: String) -> Result<String, String> {
    let output =
        execute(command(dir, args), Pace::Quick, Some(input)).map_err(|error| error.to_string())?;
    printed(output, &[0])
}

/// Like [`stdout`], for commands that may take minutes, as a commit whose hooks run tests.
pub fn slow_stdout(dir: &str, args: &[&str]) -> Result<String, String> {
    slow(dir, args)
}

/// Runs a slow git command and returns its raw output so callers can inspect both streams.
pub fn slow_output(dir: &str, args: &[&str]) -> Result<Output, String> {
    execute(command(dir, args), Pace::Slow, None).map_err(|error| error.to_string())
}

/// For commands that talk to a remote, with `config` on top of what the files say, by key and
/// value. It goes in the environment, where a key may have any character.
pub fn slow_output_with_config(
    dir: &str,
    args: &[&str],
    config: &[(String, String)],
) -> Result<Output, String> {
    let inherited = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(0);
    let mut command = command(dir, args);
    for (at, (key, value)) in (inherited..).zip(config) {
        command.env(format!("GIT_CONFIG_KEY_{at}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{at}"), value);
    }
    command.env("GIT_CONFIG_COUNT", (inherited + config.len()).to_string());
    execute(command, Pace::Slow, None).map_err(|error| error.to_string())
}

/// For commands that copy or download a whole tree, which may take minutes.
fn slow(dir: &str, args: &[&str]) -> Result<String, String> {
    let output = slow_output(dir, args)?;
    printed(output, &[0])
}

fn printed(output: Output, success_codes: &[i32]) -> Result<String, String> {
    if output
        .status
        .code()
        .is_some_and(|code| success_codes.contains(&code))
    {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Makes `dir` a repository; a repository already there stays as it is.
pub fn init(dir: &str) -> Result<(), String> {
    stdout(dir, &["init"]).map(|_| ())
}

/// Clones `url` into `destination`, whose parent must exist. Never asks for credentials
/// on a terminal: a repository that needs them and has none fails with git's message.
pub fn clone(url: &str, destination: &Path) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("{} has no parent folder", destination.display()))?;
    let mut command = command(&parent.to_string_lossy(), &["clone", "--", url]);
    command.arg(destination);
    let output = execute(command, Pace::Slow, None).map_err(|error| error.to_string())?;
    printed(output, &[0]).map(|_| ())
}

fn git(dir: &str, args: &[&str]) -> std::io::Result<Output> {
    execute(command(dir, args), Pace::Quick, None)
}

fn command(dir: &str, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    #[cfg(windows)]
    command.args(["-c", "core.longpaths=true"]);
    command
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        // Reads must never take `index.lock` from under the agent's own git.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[derive(Clone, Copy)]
enum Pace {
    /// Reads and small writes: they share a few slots and give up after [`QUICK_TIMEOUT`].
    Quick,
    /// Clones, fetches and checkouts: they take no slot, so they never hold back reads.
    Slow,
}

const QUICK_TIMEOUT: Duration = Duration::from_secs(30);
const SLOW_TIMEOUT: Duration = Duration::from_secs(600);
/// Many threads refreshing at once must not start dozens of git processes.
const MAX_QUICK_PROCESSES: usize = 8;

static RUNNING: Mutex<usize> = Mutex::new(0);
static SLOT_FREED: Condvar = Condvar::new();
#[derive(Default)]
struct Directories {
    users: HashMap<String, usize>,
    removing: std::collections::HashSet<String>,
}

static ACTIVE_DIRS: std::sync::LazyLock<Mutex<Directories>> =
    std::sync::LazyLock::new(Default::default);
static DIR_RELEASED: Condvar = Condvar::new();

pub(crate) struct DirUse {
    key: String,
    exclusive: bool,
}

impl Drop for DirUse {
    fn drop(&mut self) {
        let mut active = ACTIVE_DIRS.lock().unwrap_or_else(PoisonError::into_inner);
        if self.exclusive {
            active.removing.remove(&self.key);
        } else if let Some(count) = active.users.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                active.users.remove(&self.key);
                DIR_RELEASED.notify_all();
            }
        }
    }
}

fn dir_key(dir: &str) -> String {
    dir_key_normalized(&normalize(dir))
}

fn dir_key_normalized(normalized: &str) -> String {
    #[cfg(windows)]
    {
        normalized
            .strip_prefix(r"\\?\")
            .unwrap_or(normalized)
            .replace('/', "\\")
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized.to_owned()
    }
}

pub(crate) fn use_dir(dir: &str) -> std::io::Result<DirUse> {
    use_dir_key(dir_key(dir))
}

pub(crate) fn use_normalized_dir(normalized: &str) -> std::io::Result<DirUse> {
    use_dir_key(dir_key_normalized(normalized))
}

fn use_dir_key(key: String) -> std::io::Result<DirUse> {
    let mut active = ACTIVE_DIRS.lock().unwrap_or_else(PoisonError::into_inner);
    if active
        .removing
        .iter()
        .any(|root| Path::new(&key).starts_with(root))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "worktree removal in progress",
        ));
    }
    *active.users.entry(key.clone()).or_default() += 1;
    Ok(DirUse {
        key,
        exclusive: false,
    })
}

fn reserve_removal(dir: &str) -> Result<DirUse, String> {
    let key = dir_key(dir);
    let target = Path::new(&key);
    let mut active = ACTIVE_DIRS.lock().unwrap_or_else(PoisonError::into_inner);
    if active
        .removing
        .iter()
        .any(|path| target.starts_with(path) || Path::new(path).starts_with(target))
    {
        return Err("worktree removal in progress".into());
    }
    active.removing.insert(key.clone());
    while active
        .users
        .keys()
        .any(|path| Path::new(path).starts_with(target))
    {
        active = DIR_RELEASED
            .wait(active)
            .unwrap_or_else(PoisonError::into_inner);
    }
    Ok(DirUse {
        key,
        exclusive: true,
    })
}

struct Slot;

impl Slot {
    fn take() -> Self {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= MAX_QUICK_PROCESSES {
            running = SLOT_FREED
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
        Self
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        *running -= 1;
        SLOT_FREED.notify_one();
    }
}

/// Runs `command` to its end, killed once it takes longer than its pace allows.
fn execute(mut command: Command, pace: Pace, input: Option<String>) -> std::io::Result<Output> {
    let _dir_use = command
        .get_current_dir()
        .map(|dir| use_dir(&dir.to_string_lossy()))
        .transpose()?;
    let (_slot, timeout) = match pace {
        Pace::Quick => (Some(Slot::take()), QUICK_TIMEOUT),
        Pace::Slow => (None, SLOW_TIMEOUT),
    };
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    let (sender, receiver) = mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|pipe| Box::new(pipe) as _),
        child.stderr.take().map(|pipe| Box::new(pipe) as _),
    ];
    for (index, pipe) in pipes.into_iter().enumerate() {
        let sender = sender.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = match pipe {
                Some(mut pipe) => pipe.read_to_end(&mut bytes).map(|_| bytes),
                None => Ok(bytes),
            };
            let _ = sender.send((index, result));
        });
    }
    drop(sender);
    let deadline = Instant::now() + timeout;
    let mut streams = [Vec::new(), Vec::new()];
    let mut read_error = None;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(left) {
            Ok((index, Ok(bytes))) => streams[index] = bytes,
            Ok((_, Err(error))) => {
                if read_error.is_none() {
                    read_error = Some(error);
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("git took longer than {}s", timeout.as_secs()),
                ));
            }
        }
    }
    let status = child.wait()?;
    if let Some(error) = read_error {
        return Err(error);
    }
    let [stdout, stderr] = streams;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A throwaway repository on `main` with one commit.
    pub(crate) fn temp_repository(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hoshi-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().into_owned();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "hoshi@example.com"],
            &["config", "user.name", "hoshi"],
            &["commit", "--allow-empty", "-m", "init"],
        ] {
            assert!(
                git(&dir_str, args).unwrap().status.success(),
                "git {args:?}"
            );
        }
        dunce::canonicalize(dir).unwrap()
    }

    #[test]
    fn reads_the_branch_and_manages_a_worktree() {
        let repo = temp_repository("worktree");
        let repo_str = repo.to_string_lossy().into_owned();
        let worktree = repo.with_extension("wt");
        let _ = std::fs::remove_dir_all(&worktree);

        assert!(is_repository(&repo_str));
        assert_eq!(current_branch(&repo_str).as_deref(), Some("main"));
        add_worktree(&repo_str, &worktree, "hoshi/test").unwrap();
        let worktree_str = worktree.to_string_lossy().into_owned();
        assert_eq!(current_branch(&worktree_str).as_deref(), Some("hoshi/test"));
        assert_eq!(
            worktrees(&repo_str).unwrap(),
            vec![repo_str.clone(), normalize(&worktree_str)]
        );
        assert_eq!(common_dir(&worktree_str), Some(repo.join(".git")));
        remove_worktree(&repo_str, &worktree_str).unwrap();

        assert!(!worktree.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_renamed_branch_keeps_its_config() {
        let repo = temp_repository("rename");
        let dir = repo.to_string_lossy().into_owned();
        stdout(&dir, &["branch", "hoshi/abc"]).unwrap();
        set_branch_config(&dir, "hoshi/abc", BASE_CONFIG, "main").unwrap();

        rename_branch(&dir, "hoshi/abc", "hoshi/fix-login").unwrap();

        assert!(branch_tip(&dir, "hoshi/abc").is_none());
        assert_eq!(
            branch_config(&dir, "hoshi/fix-login", BASE_CONFIG).as_deref(),
            Some("main")
        );
        assert_eq!(branch_config(&dir, "hoshi/fix-login", "remote"), None);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn switches_between_branches() {
        let repo = temp_repository("switch");
        let dir = repo.to_string_lossy().into_owned();
        stdout(&dir, &["branch", "feat/x"]).unwrap();

        switch(&dir, "feat/x").unwrap();
        assert_eq!(current_branch(&dir).as_deref(), Some("feat/x"));
        assert!(switch(&dir, "missing").is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_plain_folder_has_no_branch() {
        let dir = std::env::temp_dir().join(format!("hoshi-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().into_owned();

        assert!(!is_repository(&dir_str));
        assert_eq!(current_branch(&dir_str), None);
        assert_eq!(read_current_branch(&dir_str), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_current_branch_distinguishes_detached_and_errors() {
        let repo = temp_repository("branch-read-states");
        let dir = repo.to_string_lossy().into_owned();
        let config = repo.join(".git").join("config");

        assert_eq!(read_current_branch(&dir), Ok(Some("main".into())));
        assert!(!branch_missing(&dir, "main"));
        assert!(branch_missing(&dir, "nonexistent"));

        let original_config = std::fs::read(&config).unwrap();
        std::fs::write(&config, "[broken\n").unwrap();
        assert!(read_current_branch(&dir).is_err());
        assert!(!branch_missing(&dir, "main"));
        std::fs::write(&config, &original_config).unwrap();

        let missing = repo.join("does-not-exist");
        assert!(read_current_branch(&missing.to_string_lossy()).is_err());

        let broken_repo =
            std::env::temp_dir().join(format!("hoshi-broken-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&broken_repo);
        std::fs::create_dir_all(broken_repo.join(".git")).unwrap();
        assert!(read_current_branch(&broken_repo.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&broken_repo);

        let removing = reserve_removal(&dir).unwrap();
        assert!(read_current_branch(&dir).is_err());
        drop(removing);

        stdout(&dir, &["checkout", "--detach", "HEAD"]).unwrap();
        assert_eq!(read_current_branch(&dir), Ok(None));

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn read_origin_url_and_common_dir_distinguish_absent_and_errors() {
        let repo = temp_repository("origin-read-states");
        let dir = repo.to_string_lossy().into_owned();
        let config = repo.join(".git").join("config");
        let subdir = repo.join("nested");
        std::fs::create_dir_all(&subdir).unwrap();
        let subdir_str = subdir.to_string_lossy().into_owned();

        assert!(read_common_dir(&dir).unwrap().is_some());
        assert!(read_common_dir(&subdir_str).unwrap().is_some());
        assert_eq!(read_origin_url(&dir), Ok(None));

        stdout(
            &dir,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/shop.git",
            ],
        )
        .unwrap();
        assert_eq!(
            read_origin_url(&dir),
            Ok(Some("https://github.com/acme/shop.git".into()))
        );

        let original_config = std::fs::read(&config).unwrap();
        std::fs::write(&config, "[broken\n").unwrap();
        assert!(read_origin_url(&dir).is_err());
        assert!(read_common_dir(&subdir_str).is_err());
        std::fs::write(&config, &original_config).unwrap();

        let plain = std::env::temp_dir().join(format!("hoshi-plain-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&plain);
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(read_common_dir(&plain.to_string_lossy()), Ok(None));
        let _ = std::fs::remove_dir_all(&plain);

        let missing = repo.join("does-not-exist");
        assert!(read_common_dir(&missing.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(windows)]
    #[test]
    fn deregistered_cleanup_preserves_local_files() {
        let repo = temp_repository("preserve-local");
        let path = repo.join("leftover");
        std::fs::create_dir(&path).unwrap();
        let file = path.join("draft.txt");
        std::fs::write(&file, "local").unwrap();
        let root = repo.to_str().unwrap();
        let dir = path.to_str().unwrap();
        let key = dir_key(dir);
        assert!(!finish_deregistered_worktree_removal(root, dir, &key));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "local");
        std::fs::remove_file(file).unwrap();
        assert!(remove_worktree(root, dir).is_err());
        assert!(path.exists());
        assert!(finish_deregistered_worktree_removal(root, dir, &key));
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn removing_a_directory_blocks_new_git_reads() {
        let repo = temp_repository("exclusive-removal");
        let dir = repo.to_str().unwrap();
        let guard = reserve_removal(dir).unwrap();
        assert!(use_dir(dir).is_err());
        assert!(use_dir(repo.join(".git").to_str().unwrap()).is_err());
        assert!(reserve_removal(dir).is_err());
        drop(guard);
        assert!(use_dir(dir).is_ok());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retries_a_windows_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;
        let repo = temp_repository("retry-sharing");
        let path = repo.join("leftover");
        std::fs::create_dir(&path).unwrap();
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x02000000)
            .open(&path)
            .unwrap();
        assert!(std::fs::remove_dir(&path).is_err());
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(handle);
        });
        let key = dir_key(path.to_str().unwrap());
        let clean = || {
            finish_deregistered_worktree_removal(
                repo.to_str().unwrap(),
                path.to_str().unwrap(),
                &key,
            )
        };
        assert!(clean());
        closer.join().unwrap();
        assert!(!path.exists());
        assert!(clean());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn remove_worktree_waits_for_active_dir_use() {
        let repo = temp_repository("remove-waits");
        let repo_str = repo.to_string_lossy().into_owned();
        let worktree = repo.with_extension("wt");
        let _ = std::fs::remove_dir_all(&worktree);
        add_worktree(&repo_str, &worktree, "hoshi/wait").unwrap();
        let worktree_str = worktree.to_string_lossy().into_owned();

        let guard = use_dir(&worktree_str).unwrap();
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released_in_worker = released.clone();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            released_in_worker.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(guard);
        });

        remove_worktree(&repo_str, &worktree_str).unwrap();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!worktree.exists());
        releaser.join().unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn parse_worktree_entries_preserves_structured_fields_across_crlf() {
        let listing = "\
worktree /repo\r\n\
HEAD 1111111111111111111111111111111111111111\r\n\
branch refs/heads/main\r\n\
\r\n\
worktree /wt-init\r\n\
HEAD 0000000000000000000000000000000000000000\r\n\
detached\r\n\
locked inicializando\r\n\
\r\n\
worktree /wt-user-lock\r\n\
HEAD 2222222222222222222222222222222222222222\r\n\
branch refs/heads/feat/a\r\n\
locked kept by hand\r\n\
\r\n\
worktree /wt-bare-lock\r\n\
HEAD 3333333333333333333333333333333333333333\r\n\
branch refs/heads/feat/b\r\n\
locked\r\n\
\r\n\
worktree /wt-gone\r\n\
HEAD 4444444444444444444444444444444444444444\r\n\
detached\r\n\
prunable gitdir file points to non-existent location\r\n";

        let entries = parse_worktree_entries(listing);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].path, "/repo");
        assert_eq!(entries[0].branch.as_deref(), Some("refs/heads/main"));
        assert!(!entries[0].detached && !entries[0].prunable && entries[0].locked.is_none());

        assert_eq!(entries[1].path, "/wt-init");
        assert!(entries[1].detached);
        assert_eq!(entries[1].locked.as_deref(), Some("inicializando"));
        assert!(is_zero_oid(entries[1].head.as_deref().unwrap()));

        assert_eq!(entries[2].locked.as_deref(), Some("kept by hand"));
        assert_eq!(entries[3].locked.as_deref(), Some(""));
        assert!(entries[4].prunable);
    }

    #[test]
    fn worktree_readiness_checks_structure_locks_and_repository_identity() {
        let repo = temp_repository("worktree-readiness");
        let repo_str = repo.to_string_lossy().into_owned();
        let other_repo = temp_repository("worktree-readiness-other");
        let worktree = repo.with_extension("ready-wt");
        let _ = std::fs::remove_dir_all(&worktree);
        add_worktree(&repo_str, &worktree, "hoshi/ready").unwrap();
        let worktree_str = normalize(&worktree.to_string_lossy());

        let meta_name = worktree.file_name().unwrap().to_string_lossy().into_owned();
        let admin_dir = repo.join(".git").join("worktrees").join(meta_name);
        let lock_file = admin_dir.join("locked");
        let dot_git = worktree.join(".git");
        let original_dot_git = std::fs::read(&dot_git).unwrap();

        let current_entry = || {
            worktree_entries(&repo_str)
                .unwrap()
                .into_iter()
                .find(|entry| entry.path == worktree_str)
                .unwrap()
        };

        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::Ready
        );

        std::fs::write(&lock_file, "inicializando\n").unwrap();
        std::fs::remove_file(&dot_git).unwrap();
        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::Incomplete
        );

        std::fs::write(&dot_git, &original_dot_git).unwrap();
        let index_lock = admin_dir.join("index.lock");
        std::fs::write(&index_lock, "").unwrap();
        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::Incomplete
        );
        std::fs::remove_file(&index_lock).unwrap();

        let index_file = admin_dir.join("index");
        let original_index = std::fs::read(&index_file).unwrap();
        std::fs::remove_file(&index_file).unwrap();
        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::CheckoutPending
        );
        std::fs::write(&index_file, &original_index).unwrap();
        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::Ready
        );

        std::fs::write(&lock_file, "initializing\n").unwrap();
        assert_eq!(
            worktree_readiness(&repo_str, &current_entry()),
            WorktreeReadiness::CheckoutPending
        );
        std::fs::remove_file(&lock_file).unwrap();

        let mut zero_detached = current_entry();
        zero_detached.branch = None;
        zero_detached.detached = true;
        zero_detached.head = Some("0000000000000000000000000000000000000000".into());
        assert_eq!(
            worktree_readiness(&repo_str, &zero_detached),
            WorktreeReadiness::Incomplete
        );

        let mut valid_detached = current_entry();
        valid_detached.branch = None;
        valid_detached.detached = true;
        assert_eq!(
            worktree_readiness(&repo_str, &valid_detached),
            WorktreeReadiness::Ready
        );

        let mut prunable = current_entry();
        prunable.prunable = true;
        assert_eq!(
            worktree_readiness(&repo_str, &prunable),
            WorktreeReadiness::Invalid
        );

        assert_eq!(
            worktree_readiness(&other_repo.to_string_lossy(), &current_entry()),
            WorktreeReadiness::Invalid
        );

        remove_worktree(&repo_str, &worktree_str).unwrap();
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&other_repo);
    }
}
