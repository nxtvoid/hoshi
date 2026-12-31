use crate::diff::Changes;
use crate::{diff, git};
use hoshi_core::{DiffFile, FileDiff};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

/// Hoshi's own index, next to the repository's: unchanged files keep their stat data
/// from one checkpoint to the next, so only what changed is hashed again.
const INDEX_NAME: &str = "hoshi-checkpoint-index";
const REFS: &str = "refs/hoshi/checkpoints";
const WORKERS: usize = 4;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

const FOLDER_LINE: &str = "folder: ";

#[derive(Clone, Copy)]
pub enum Moment {
    Before,
    After,
    /// The turn's `n`th arrival in another folder, where its changes are read from then on.
    Arrived(usize),
}

/// The commit holding a turn's working tree as it was before it started or after it ended.
pub fn reference(thread_id: &str, turn_id: &str, moment: Moment) -> String {
    let moment = match moment {
        Moment::Before => "before".to_owned(),
        Moment::After => "after".to_owned(),
        Moment::Arrived(count) => format!("arrived-{count}"),
    };
    format!("{REFS}/{thread_id}/{turn_id}/{moment}")
}

/// Records the working tree at `dir`, untracked files included, as a commit on `reference`
/// whose parent is `HEAD`. The repository's own index is never written.
pub fn capture(dir: &str, reference: &str) -> Result<(), String> {
    let paths = git::stdout(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
            "--git-path",
            INDEX_NAME,
        ],
    )?;
    let mut paths = paths.lines();
    let (Some(user_index), Some(own_index)) = (paths.next(), paths.next()) else {
        return Err("git named no index".to_owned());
    };
    let own_index = PathBuf::from(own_index);
    let index_lock = index_lock(&own_index);
    let _held = index_lock.lock().unwrap_or_else(PoisonError::into_inner);
    if !own_index.exists() {
        seed(Path::new(user_index), &own_index);
    }
    let tree = match stage(dir, &own_index) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = std::fs::remove_file(&own_index);
            stage(dir, &own_index)?
        }
    };
    let head = git::stdout(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).ok();
    commit(dir, &tree, head.as_deref().map(str::trim), reference)
}

/// Records the clean tree a worktree was checked out with, before anything worked in it.
/// Without a reflog to tell that commit, the tree as it is now stands in.
pub fn capture_created(dir: &str, reference: &str) -> Result<(), String> {
    let first = git::stdout(dir, &["reflog", "show", "--format=%H", "HEAD"])
        .ok()
        .and_then(|log| {
            log.lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
                .map(str::to_owned)
        });
    let Some(first) = first else {
        return capture(dir, reference);
    };
    let tree = git::stdout(dir, &["rev-parse", &format!("{first}^{{tree}}")])?;
    commit(dir, tree.trim(), Some(&first), reference)
}

/// Commits `tree` on `reference`, naming the folder it was read in.
fn commit(dir: &str, tree: &str, parent: Option<&str>, reference: &str) -> Result<(), String> {
    let message = format!("hoshi checkpoint\n\n{FOLDER_LINE}{dir}");
    let mut args = vec!["commit-tree", "--no-gpg-sign", "-m", &message];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    args.push(tree);
    let author = [
        ("GIT_AUTHOR_NAME", OsStr::new("hoshi")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("hoshi@localhost")),
        ("GIT_COMMITTER_NAME", OsStr::new("hoshi")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("hoshi@localhost")),
    ];
    let commit = git::stdout_with_env(dir, &args, &author)?;
    git::stdout(dir, &["update-ref", reference, commit.trim()]).map(|_| ())
}

/// Stages the whole working tree into `index` and returns its tree.
fn stage(dir: &str, index: &Path) -> Result<String, String> {
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    git::stdout_with_env(
        dir,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.splitIndex=false",
            "-c",
            "core.safecrlf=false",
            "add",
            "--all",
        ],
        &env,
    )?;
    git::stdout_with_env(dir, &["write-tree"], &env).map(|tree| tree.trim().to_owned())
}

/// Starts hoshi's index as a copy of the repository's, which already knows which files
/// are unchanged. Made a second older, so files changed just before it was written are
/// still hashed rather than trusted.
fn seed(user_index: &Path, own_index: &Path) {
    let Ok(modified) = std::fs::metadata(user_index).and_then(|metadata| metadata.modified())
    else {
        return;
    };
    if std::fs::copy(user_index, own_index).is_err() {
        return;
    }
    let older = modified
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(modified);
    if let Ok(file) = std::fs::File::options().write(true).open(own_index) {
        let _ = file.set_modified(older);
    }
}

fn index_lock(index: &Path) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<PathBuf, Arc<Mutex<()>>>>> = Mutex::new(None);
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks
        .get_or_insert_with(HashMap::new)
        .entry(index.to_path_buf())
        .or_default()
        .clone()
}

/// What moves `HEAD` to commits the turn didn't write, as its reflog names them.
const BROUGHT_BY: [&str; 5] = [
    "checkout: moving",
    "pull",
    "merge",
    "rebase",
    "reset: moving",
];

/// The commit `HEAD` was last moved to between the two checkpoints by something other than
/// a commit of the turn's own, such as another branch being checked out; `None` when it
/// stayed, or moved only to where it already was.
fn moved_to(dir: &str, from: &str, to: &str) -> Option<String> {
    let parent = |reference: &str| {
        git::stdout(
            dir,
            &["rev-parse", "--verify", "--quiet", &format!("{reference}^")],
        )
        .ok()
        .map(|commit| commit.trim().to_owned())
    };
    let (before, after) = (parent(from)?, parent(to)?);
    if before == after {
        return None;
    }
    let since: u64 = git::stdout(dir, &["log", "-1", "--format=%ct", from, "--"])
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let log = git::stdout(
        dir,
        &[
            "reflog",
            "show",
            "--date=unix",
            "--format=%H%x09%gd%x09%gs",
            "HEAD",
        ],
    )
    .ok()?;
    let arrived = log.lines().find_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let (commit, selector, subject) = (fields.next()?, fields.next()?, fields.next()?);
        let at: u64 = selector
            .split_once("@{")?
            .1
            .trim_end_matches('}')
            .parse()
            .ok()?;
        (at >= since && BROUGHT_BY.iter().any(|kind| subject.starts_with(kind)))
            .then(|| commit.to_owned())
    })?;
    (arrived != before).then_some(arrived)
}

/// What changed between two commits. A huge change takes seconds, so it holds back no quick read.
pub(crate) fn diff_tree(dir: &str, from: &str, to: &str) -> Result<Vec<DiffFile>, String> {
    let output = git::slow_stdout(
        dir,
        &[
            "diff-tree",
            "-r",
            "-M",
            "--raw",
            "--numstat",
            "-z",
            from,
            to,
            "--",
        ],
    )?;
    Ok(diff::parse_changes(&output))
}

/// The files the turn changed between its two checkpoints. What a checkout, pull or reset
/// brought meanwhile is left out: the files are counted from the commit it arrived at, and
/// only those that also differ from how the turn found them.
pub fn changes(dir: &str, from: &str, to: &str) -> Result<Changes, String> {
    let since = diff_tree(dir, from, to)?;
    let Some(arrived) = moved_to(dir, from, to) else {
        return Ok(Changes {
            base: from.to_owned(),
            tip: Some(to.to_owned()),
            files: since,
        });
    };
    let changed: std::collections::HashSet<String> =
        since.into_iter().map(|file| file.path).collect();
    let files = diff_tree(dir, &arrived, to)?
        .into_iter()
        .filter(|file| changed.contains(&file.path))
        .collect();
    Ok(Changes {
        base: arrived,
        tip: Some(to.to_owned()),
        files,
    })
}

/// The unified diff of one file listed by [`changes`], from the base it was listed with.
pub fn file_diff(dir: &str, base: &str, to: &str, file: &DiffFile) -> Result<FileDiff, String> {
    let mut args = vec![
        "--literal-pathspecs",
        "diff-tree",
        "-r",
        "--patch",
        "--no-color",
        "--no-ext-diff",
        "-M",
        base,
        to,
        "--",
    ];
    if let Some(old_path) = &file.old_path {
        args.push(old_path);
    }
    args.push(&file.path);
    git::stdout(dir, &args).map(|text| diff::truncate(&text))
}

/// Points `to` at the checkpoint `from` holds, which then goes.
pub fn rename(dir: &str, from: &str, to: &str) -> Result<(), String> {
    let commit = git::stdout(
        dir,
        &["rev-parse", "--verify", &format!("{from}^{{commit}}")],
    )?;
    git::stdout(dir, &["update-ref", to, commit.trim()])?;
    git::stdout(dir, &["update-ref", "-d", from]).map(|_| ())
}

/// Whether the checkpoint was read in `dir`; one older than the folder it names is
/// trusted to be.
pub fn taken_in(dir: &str, reference: &str) -> bool {
    let Ok(message) = git::stdout(dir, &["log", "-1", "--format=%B", reference, "--"]) else {
        return false;
    };
    message
        .lines()
        .find_map(|line| line.strip_prefix(FOLDER_LINE))
        .is_none_or(|folder| git::normalize(folder.trim()) == git::normalize(dir))
}

pub fn exists(dir: &str, reference: &str) -> bool {
    git::stdout(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .is_ok()
}

/// Puts the working tree at `dir` back as the checkpoint `reference` holds it: changed and
/// deleted files come back and files added since go, ignored ones aside. The index is left
/// matching `HEAD`.
pub fn restore(dir: &str, reference: &str) -> Result<(), String> {
    let source = format!("--source={reference}");
    git::stdout(
        dir,
        &["restore", &source, "--staged", "--worktree", "--", "."],
    )?;
    // Removing a file can show others it ignored, such as a deleted `.gitignore`'s.
    for _ in 0..4 {
        if git::stdout(dir, &["clean", "-fd", "--", "."])?
            .trim()
            .is_empty()
        {
            break;
        }
    }
    if git::stdout(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok() {
        git::stdout(dir, &["reset", "--quiet", "--", "."])?;
    }
    Ok(())
}

/// Deletes every checkpoint of a thread, so git can collect what only they held.
pub fn forget(dir: &str, thread_id: &str) -> Result<(), String> {
    let prefix = format!("{REFS}/{thread_id}/");
    let listing = git::stdout(dir, &["for-each-ref", "--format=%(refname)", &prefix])?;
    let deletions: String = listing
        .lines()
        .filter(|reference| !reference.is_empty())
        .map(|reference| format!("delete {reference}\n"))
        .collect();
    if deletions.is_empty() {
        return Ok(());
    }
    git::stdout_with_input(dir, &["update-ref", "--stdin"], deletions).map(|_| ())
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs checkpoint work off the engine's lock. Jobs for one folder run in the order they
/// were queued, so a turn's tree after it ended is read before the next turn's before.
pub struct Checkpointer {
    workers: Vec<mpsc::Sender<Job>>,
}

impl Checkpointer {
    pub fn new() -> Self {
        let workers = (0..WORKERS)
            .map(|_| {
                let (sender, receiver) = mpsc::channel::<Job>();
                thread::spawn(move || {
                    for job in receiver {
                        job();
                    }
                });
                sender
            })
            .collect();
        Self { workers }
    }

    /// Jobs must not take the engine's lock, which [`Checkpointer::settle`] may hold.
    pub fn queue(&self, dir: &str, job: impl FnOnce() + Send + 'static) {
        let mut hasher = DefaultHasher::new();
        dir.hash(&mut hasher);
        let worker = (hasher.finish() % self.workers.len() as u64) as usize;
        let _ = self.workers[worker].send(Box::new(job));
    }

    /// Waits for the jobs queued for `dir` so far, as before removing it: on Windows a
    /// folder some git process runs in can't be deleted.
    pub fn settle(&self, dir: &str) {
        let (done, settled) = mpsc::channel();
        self.queue(dir, move || {
            let _ = done.send(());
        });
        let _ = settled.recv_timeout(SETTLE_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoshi_core::DiffFileStatus;

    #[test]
    fn a_turn_s_changes_come_from_its_checkpoints_without_touching_the_index() {
        let repo = git::tests::temp_repository("checkpoint");
        let dir = repo.to_string_lossy().into_owned();
        std::fs::write(repo.join("kept.txt"), "one\n").unwrap();
        std::fs::write(repo.join("gone.txt"), "bye\n").unwrap();
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", "files"]).unwrap();
        std::fs::write(repo.join("staged.txt"), "staged\n").unwrap();
        git::stdout(&dir, &["add", "staged.txt"]).unwrap();
        let index_before = git::stdout(&dir, &["ls-files", "--stage"]).unwrap();
        let before = reference("t", "m1", Moment::Before);
        let after = reference("t", "m1", Moment::After);

        capture(&dir, &before).unwrap();
        std::fs::write(repo.join("kept.txt"), "one\ntwo\n").unwrap();
        std::fs::remove_file(repo.join("gone.txt")).unwrap();
        std::fs::write(repo.join("new.txt"), "a\nb\n").unwrap();
        capture(&dir, &after).unwrap();

        let files: Vec<_> = changes(&dir, &before, &after)
            .unwrap()
            .files
            .into_iter()
            .map(|file| (file.path, file.status, file.additions, file.deletions))
            .collect();
        assert_eq!(
            files,
            [
                ("gone.txt".into(), DiffFileStatus::Deleted, Some(0), Some(1)),
                (
                    "kept.txt".into(),
                    DiffFileStatus::Modified,
                    Some(1),
                    Some(0)
                ),
                ("new.txt".into(), DiffFileStatus::Added, Some(2), Some(0)),
            ]
        );
        let kept = changes(&dir, &before, &after).unwrap().files.remove(1);
        assert!(
            file_diff(&dir, &before, &after, &kept)
                .unwrap()
                .text
                .contains("+two")
        );
        assert_eq!(
            git::stdout(&dir, &["ls-files", "--stage"]).unwrap(),
            index_before
        );
        let head = git::stdout(&dir, &["rev-parse", "HEAD"]).unwrap();
        let parent = git::stdout(&dir, &["rev-parse", &format!("{after}^")]).unwrap();
        assert_eq!(parent, head);

        forget(&dir, "t").unwrap();
        let left = git::stdout(&dir, &["for-each-ref", REFS]).unwrap();
        assert!(left.trim().is_empty());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_branch_checked_out_during_the_turn_is_not_the_turn_s_change() {
        let repo = git::tests::temp_repository("checkpoint-switch");
        let dir = repo.to_string_lossy().into_owned();
        let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
        write(
            "shared.txt",
            "one
",
        );
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", "base"]).unwrap();
        git::stdout(&dir, &["checkout", "-q", "-b", "other"]).unwrap();
        write(
            "theirs-1.txt",
            "a
",
        );
        write(
            "theirs-2.txt",
            "b
",
        );
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", "other"]).unwrap();
        git::stdout(&dir, &["checkout", "-q", "-"]).unwrap();
        write(
            "draft.txt",
            "mine
",
        );
        let before = reference("t", "m1", Moment::Before);
        let after = reference("t", "m1", Moment::After);

        capture(&dir, &before).unwrap();
        git::stdout(&dir, &["checkout", "-q", "other"]).unwrap();
        write(
            "shared.txt",
            "one
agent
",
        );
        write(
            "committed.txt",
            "kept
",
        );
        git::stdout(&dir, &["add", "committed.txt"]).unwrap();
        git::stdout(&dir, &["commit", "-m", "by the agent"]).unwrap();
        capture(&dir, &after).unwrap();

        let Changes { base, files, .. } = changes(&dir, &before, &after).unwrap();
        let listed: Vec<_> = files
            .iter()
            .map(|file| (file.path.as_str(), file.additions))
            .collect();
        assert_eq!(
            listed,
            [("committed.txt", Some(1)), ("shared.txt", Some(1))]
        );
        let shared = files.into_iter().nth(1).unwrap();
        let patch = file_diff(&dir, &base, &after, &shared).unwrap().text;
        assert!(patch.contains("+agent"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_branch_made_where_the_turn_started_brings_nothing() {
        let repo = git::tests::temp_repository("branch-off");
        let dir = repo.to_string_lossy().into_owned();
        let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
        write("kept.txt", "one");
        write("other.txt", "one");
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", "base"]).unwrap();
        write("kept.txt", "mine");
        let before = reference("t", "m1", Moment::Before);
        let after = reference("t", "m1", Moment::After);

        capture(&dir, &before).unwrap();
        git::stdout(&dir, &["checkout", "-q", "-b", "work"]).unwrap();
        write("other.txt", "agent");
        capture(&dir, &after).unwrap();

        let paths: Vec<_> = changes(&dir, &before, &after)
            .unwrap()
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(paths, ["other.txt"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn restoring_puts_the_tree_back_as_the_checkpoint_holds_it() {
        let repo = git::tests::temp_repository("restore");
        let dir = repo.to_string_lossy().into_owned();
        let write = |name: &str, text: &str| {
            let path = repo.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(".gitignore", "build/\n");
        write("kept.txt", "one\n");
        write("gone.txt", "bye\n");
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", "files"]).unwrap();
        write("draft.txt", "mine\n");
        let before = reference("t", "m1", Moment::Before);
        capture(&dir, &before).unwrap();

        write("kept.txt", "changed\n");
        std::fs::remove_file(repo.join("gone.txt")).unwrap();
        std::fs::remove_file(repo.join("draft.txt")).unwrap();
        write("src/new/added.rs", "fn x() {}\n");
        write("build/out.bin", "out");
        git::stdout(&dir, &["add", "kept.txt"]).unwrap();
        assert!(exists(&dir, &before));
        restore(&dir, &before).unwrap();

        let read = |name: &str| {
            std::fs::read_to_string(repo.join(name))
                .unwrap()
                .replace("\r\n", "\n")
        };
        assert_eq!(read("kept.txt"), "one\n");
        assert_eq!(read("gone.txt"), "bye\n");
        assert_eq!(read("draft.txt"), "mine\n");
        assert!(!repo.join("src").exists());
        assert!(repo.join("build/out.bin").exists());
        let staged = git::stdout(&dir, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(staged.is_empty());
        assert!(!exists(&dir, &reference("t", "m9", Moment::Before)));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn jobs_for_one_folder_run_in_order() {
        let checkpointer = Checkpointer::new();
        let (sender, receiver) = mpsc::channel();
        for index in 0..20 {
            let sender = sender.clone();
            checkpointer.queue("/repo", move || {
                let _ = sender.send(index);
            });
        }
        let order: Vec<_> = (0..20).map(|_| receiver.recv().unwrap()).collect();
        assert_eq!(order, (0..20).collect::<Vec<_>>());
    }
}
