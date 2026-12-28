use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// Quiet time after the last change before reacting; a checkout writes several files.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// Upper bound on coalescing continuous events so sustained git activity never starves refreshes.
const MAX_DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectGitChange {
    pub project_id: String,
    pub config_changed: bool,
}

/// Watches each project's `.git` folder and reports projects whose checked-out
/// branch or remote branches may have changed, whoever changed them: hoshi, an agent
/// or a terminal. A push moves a remote branch, which can mean a new pull request.
pub struct GitWatcher {
    /// Adding a watch walks the folder on Linux and holds this meanwhile, so the engine's lock
    /// never waits for it.
    watching: Arc<Mutex<Watching>>,
    /// The watched `.git` folder of each project.
    git_dirs: Arc<Mutex<HashMap<String, PathBuf>>>,
    /// Projects whose `.git` folder is actively registered with the platform watcher.
    registered: Arc<Mutex<HashSet<String>>>,
}

struct Watching {
    watcher: RecommendedWatcher,
    /// Each folder once, however many projects share it.
    dirs: HashSet<PathBuf>,
}

impl GitWatcher {
    pub fn new(on_change: impl Fn(Vec<ProjectGitChange>) + Send + 'static) -> notify::Result<Self> {
        let git_dirs = Arc::new(Mutex::new(HashMap::<String, PathBuf>::new()));
        let (sender, receiver) = mpsc::channel::<(PathBuf, bool)>();
        let watch_dirs = git_dirs.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else { return };
            if event.kind.is_access() {
                return;
            }
            let dirs = lock_dirs(&watch_dirs);
            if event.need_rescan() {
                for git_dir in dirs.values() {
                    let _ = sender.send((git_dir.clone(), true));
                }
                return;
            }
            for path in event.paths {
                let mut relevant = false;
                let mut config_changed = false;
                for git_dir in dirs.values() {
                    if is_relevant_in_git_dir(git_dir, &path) {
                        relevant = true;
                        if is_config_in_git_dir(git_dir, &path) {
                            config_changed = true;
                        }
                    }
                }
                if relevant {
                    let _ = sender.send((path, config_changed));
                }
            }
        })?;
        let lookup = git_dirs.clone();
        thread::spawn(move || {
            while let Ok(first) = receiver.recv() {
                let mut changed = vec![first];
                let deadline = Instant::now() + MAX_DEBOUNCE;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match receiver.recv_timeout(DEBOUNCE.min(remaining)) {
                        Ok(item) => changed.push(item),
                        Err(_) => break,
                    }
                }
                let changes: Vec<ProjectGitChange> = lock_dirs(&lookup)
                    .iter()
                    .filter_map(|(project_id, git_dir)| {
                        let mut matched = false;
                        let mut config_changed = false;
                        for (path, is_config) in &changed {
                            if path.starts_with(git_dir) {
                                matched = true;
                                config_changed |= *is_config;
                            }
                        }
                        matched.then(|| ProjectGitChange {
                            project_id: project_id.clone(),
                            config_changed,
                        })
                    })
                    .collect();
                if !changes.is_empty() {
                    on_change(changes);
                }
            }
        });
        Ok(Self {
            watching: Arc::new(Mutex::new(Watching {
                watcher,
                dirs: HashSet::new(),
            })),
            git_dirs,
            registered: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn is_watching(&self, project_id: &str) -> bool {
        hold(&self.registered).contains(project_id)
    }

    /// The `.git` folder watched for the project, or about to be.
    pub fn watched_dir(&self, project_id: &str) -> Option<PathBuf> {
        lock_dirs(&self.git_dirs).get(project_id).cloned()
    }

    /// Events name the real path, as macOS gives `/private/var` for `/var`.
    /// Returns `true` when the folder is actively watched for `project_id`.
    pub fn watch(&self, project_id: &str, git_dir: PathBuf) -> bool {
        let git_dir = dunce::canonicalize(&git_dir).unwrap_or(git_dir);
        lock_dirs(&self.git_dirs).insert(project_id.to_owned(), git_dir.clone());
        let mut watching = hold(&self.watching);
        let active = if watching.dirs.contains(&git_dir) {
            true
        } else {
            match watching.watcher.watch(&git_dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    watching.dirs.insert(git_dir.clone());
                    true
                }
                Err(error) => {
                    eprintln!("hoshi: can't watch {}: {error}", git_dir.display());
                    let mut git_dirs = lock_dirs(&self.git_dirs);
                    if git_dirs.get(project_id) == Some(&git_dir) {
                        git_dirs.remove(project_id);
                    }
                    false
                }
            }
        };
        drop(watching);
        if active && lock_dirs(&self.git_dirs).get(project_id) == Some(&git_dir) {
            hold(&self.registered).insert(project_id.to_owned());
            true
        } else {
            false
        }
    }

    /// Never waits for a watch being added: the folder is let go once that one is done.
    pub fn unwatch(&self, project_id: &str) {
        hold(&self.registered).remove(project_id);
        let Some(git_dir) = lock_dirs(&self.git_dirs).remove(project_id) else {
            return;
        };
        match self.watching.try_lock() {
            Ok(mut watching) => release(&mut watching, &self.git_dirs, &git_dir),
            Err(TryLockError::Poisoned(poisoned)) => {
                release(&mut poisoned.into_inner(), &self.git_dirs, &git_dir)
            }
            Err(TryLockError::WouldBlock) => {
                let (watching, git_dirs) = (self.watching.clone(), self.git_dirs.clone());
                thread::spawn(move || release(&mut hold(&watching), &git_dirs, &git_dir));
            }
        }
    }
}

#[cfg(test)]
impl GitWatcher {
    pub(crate) fn watches_any(&self) -> bool {
        !hold(&self.watching).dirs.is_empty()
    }
}

/// Stops watching `git_dir` unless a project still has it.
fn release(watching: &mut Watching, git_dirs: &Mutex<HashMap<String, PathBuf>>, git_dir: &Path) {
    if lock_dirs(git_dirs).values().any(|dir| dir == git_dir) {
        return;
    }
    if watching.dirs.remove(git_dir) {
        let _ = watching.watcher.unwatch(git_dir);
    }
}

fn lock_dirs(
    git_dirs: &Mutex<HashMap<String, PathBuf>>,
) -> MutexGuard<'_, HashMap<String, PathBuf>> {
    hold(git_dirs)
}

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A `HEAD` file names the checked-out branch of the main worktree or of a linked one;
/// `config` holds the remotes; `refs/remotes` and `packed-refs` hold the remote branches.
/// Copies under `logs` are history. A linked worktree's folder counts as it comes and goes:
/// on Linux the watch on a new folder starts after git already wrote the `HEAD` in it.
fn is_relevant_in_git_dir(git_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(git_dir) else {
        return false;
    };
    is_relevant_relative(relative)
}

fn is_config_in_git_dir(git_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(git_dir) else {
        return false;
    };
    let parts: Vec<&std::ffi::OsStr> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    matches!(parts.as_slice(), [name] if *name == "config")
}

fn is_relevant_relative(relative: &Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    match parts.as_slice() {
        [name] => {
            *name == "HEAD" || *name == "config" || *name == "packed-refs" || *name == "worktrees"
        }
        [first, second, ..] if *first == "refs" && *second == "remotes" => true,
        [first, _] if *first == "worktrees" => true,
        [first, _, name] if *first == "worktrees" => *name == "HEAD" || *name == "locked",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_and_remote_branches_count_outside_logs() {
        let git_dir = Path::new("/repo/.git");
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/HEAD")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/config")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix/HEAD")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/logs/HEAD")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/logs/locked")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/refs/remotes/origin/fix")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/packed-refs")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix")
        ));
        assert!(is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix/locked")
        ));
        assert!(is_relevant_in_git_dir(
            Path::new("/home/dev/logs/project/.git"),
            Path::new("/home/dev/logs/project/.git/worktrees/fix/locked")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix/index")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix/nested/locked")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/logs/HEAD")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/logs/worktrees/fix/locked")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/worktrees/fix/logs/HEAD")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/logs/refs/remotes/origin/fix")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/FETCH_HEAD")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/HEAD.lock")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/config.lock")
        ));
        assert!(!is_relevant_in_git_dir(
            git_dir,
            Path::new("/repo/.git/objects/ab/cdef")
        ));
    }

    #[test]
    fn reading_head_is_no_change_but_writing_it_is() {
        let dir = std::env::temp_dir().join(format!("hoshi-watch-{}", std::process::id()));
        let git_dir = dir.join(".git");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let (sender, changes) = mpsc::channel();
        let watcher = GitWatcher::new(move |project_ids| {
            let _ = sender.send(project_ids);
        })
        .unwrap();
        watcher.watch("p", git_dir.clone());
        // macOS can still report writing HEAD above, from just before the watch.
        while changes.recv_timeout(DEBOUNCE * 3).is_ok() {}

        std::fs::read_to_string(git_dir.join("HEAD")).unwrap();
        let read = changes.recv_timeout(DEBOUNCE * 3);
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/fix\n").unwrap();
        let written = changes.recv_timeout(Duration::from_secs(5));
        std::fs::write(git_dir.join("config"), "[core]\n").unwrap();
        let config_written = changes.recv_timeout(Duration::from_secs(5));

        let _ = std::fs::remove_dir_all(&dir);
        assert!(read.is_err(), "a read counted as a change: {read:?}");
        assert_eq!(
            written.unwrap(),
            vec![ProjectGitChange {
                project_id: "p".to_owned(),
                config_changed: false,
            }]
        );
        assert_eq!(
            config_written.unwrap(),
            vec![ProjectGitChange {
                project_id: "p".to_owned(),
                config_changed: true,
            }]
        );
    }

    #[test]
    fn a_new_linked_worktree_is_a_change() {
        let dir = std::env::temp_dir().join(format!("hoshi-new-worktree-{}", std::process::id()));
        let git_dir = dir.join(".git");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&git_dir).unwrap();
        let (sender, changes) = mpsc::channel();
        let watcher = GitWatcher::new(move |project_ids| {
            let _ = sender.send(project_ids);
        })
        .unwrap();
        watcher.watch("p", git_dir.clone());

        let linked = git_dir.join("worktrees").join("fix");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join("HEAD"), "ref: refs/heads/fix\n").unwrap();
        let reported = changes.recv_timeout(Duration::from_secs(5));

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            reported.unwrap(),
            vec![ProjectGitChange {
                project_id: "p".to_owned(),
                config_changed: false,
            }]
        );
    }

    #[test]
    fn unwatching_waits_for_no_watch_being_added_and_keeps_a_shared_folder() {
        let dir = std::env::temp_dir().join(format!("hoshi-unwatch-{}", std::process::id()));
        let git_dir = dir.join(".git");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let (sender, changes) = mpsc::channel();
        let watcher = GitWatcher::new(move |project_ids| {
            let _ = sender.send(project_ids);
        })
        .unwrap();
        watcher.watch("p", git_dir.clone());
        watcher.watch("q", git_dir.clone());
        while changes.recv_timeout(DEBOUNCE * 3).is_ok() {}

        let adding = hold(&watcher.watching);
        let (done, unwatched) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                watcher.unwatch("p");
                let _ = done.send(());
            });
            let returned = unwatched.recv_timeout(Duration::from_secs(2));
            drop(adding);
            assert!(returned.is_ok(), "unwatching waited for the watcher");
        });
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/fix\n").unwrap();
        let written = changes.recv_timeout(Duration::from_secs(5));

        watcher.unwatch("q");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !hold(&watcher.watching).dirs.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the folder stayed watched"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            written.unwrap(),
            vec![ProjectGitChange {
                project_id: "q".to_owned(),
                config_changed: false,
            }]
        );
    }
}
