use crate::{checkpoint, git};
use hoshi_core::{BranchChanges, ChangesSummary, DiffFile, DiffFileStatus, DiffScope, FileDiff};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Longer diffs are cut so a huge file can't flood the UI.
const MAX_DIFF_LINES: usize = 3000;
/// Untracked files bigger than this are not read to count their lines.
const MAX_COUNTED_BYTES: u64 = 1_000_000;
/// Git's empty tree, the base of a repository without commits.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const DEFAULT_BRANCHES: [&str; 4] = ["origin/main", "origin/master", "main", "master"];

/// How long the default branch of a repository is trusted before it is looked up again.
const DEFAULT_BRANCH_TTL: Duration = Duration::from_secs(300);

/// Changed files, and what was compared to find them, for reading their diffs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
    pub base: String,
    /// The commit compared with `base`; `None` for the working tree.
    pub tip: Option<String>,
    pub files: Vec<DiffFile>,
}

static DEFAULT_BRANCHES_SEEN: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

/// What a folder's branch last changed, locked while it is compared.
type LastComparison = Arc<Mutex<Option<BranchComparison>>>;

static BRANCHES_COMPARED: Mutex<Option<HashMap<String, LastComparison>>> = Mutex::new(None);

/// What a branch changed between two commits, which never varies.
#[derive(Clone, Debug)]
struct BranchComparison {
    head: String,
    /// The commit of the ref it is compared with.
    against: String,
    merge_base: String,
    files: Arc<Vec<DiffFile>>,
}

/// What is checked out in a folder.
struct Checkout {
    head: String,
    /// `None` on a detached HEAD.
    branch: Option<String>,
}

/// A branch to compare with, by the name to show and the commit it is at.
struct Base {
    name: String,
    commit: String,
}

/// Every changed file at `dir` in `scope`, sorted by path.
pub fn files(dir: &str, scope: DiffScope) -> Result<Changes, String> {
    match scope {
        DiffScope::Uncommitted => uncommitted_files(dir),
        DiffScope::Branch => branch_files(dir),
    }
}

fn branch_files(dir: &str) -> Result<Changes, String> {
    let Some(checkout) = checkout(dir)? else {
        return Ok(Changes {
            base: EMPTY_TREE.to_owned(),
            tip: None,
            files: Vec::new(),
        });
    };
    let base =
        branch_base(dir, &checkout)?.ok_or_else(|| "no branch to compare with".to_owned())?;
    let compared = compare_branch(dir, &checkout, &base)?;
    Ok(Changes {
        base: compared.merge_base,
        tip: Some(compared.head),
        files: compared.files.to_vec(),
    })
}

/// What the branch at `dir` adds up to; `None` before its first commit or with no branch to
/// compare it with.
pub fn branch_changes(dir: &str) -> Result<Option<BranchChanges>, String> {
    let Some(checkout) = checkout(dir)? else {
        return Ok(None);
    };
    let Some(base) = branch_base(dir, &checkout)? else {
        return Ok(None);
    };
    let compared = compare_branch(dir, &checkout, &base)?;
    Ok(Some(BranchChanges {
        branch: checkout.branch,
        base: base.name,
        head: compared.head,
        summary: summarize(&compared.files),
    }))
}

/// Reads the same two commits only once, even when asked twice at the same time, since a huge
/// branch takes seconds.
fn compare_branch(dir: &str, checkout: &Checkout, base: &Base) -> Result<BranchComparison, String> {
    let last = BRANCHES_COMPARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .entry(dir.to_owned())
        .or_default()
        .clone();
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(compared) = last.as_ref()
        && compared.head == checkout.head
        && compared.against == base.commit
    {
        return Ok(compared.clone());
    }
    let merge_base = git::stdout(dir, &["merge-base", &checkout.head, &base.commit])?
        .trim()
        .to_owned();
    let mut files = checkpoint::diff_tree(dir, &merge_base, &checkout.head)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let compared = BranchComparison {
        head: checkout.head.clone(),
        against: base.commit.clone(),
        merge_base,
        files: Arc::new(files),
    };
    *last = Some(compared.clone());
    Ok(compared)
}

pub fn summarize(files: &[DiffFile]) -> ChangesSummary {
    ChangesSummary {
        files: files.len() as u32,
        additions: files.iter().filter_map(|file| file.additions).sum(),
        deletions: files.iter().filter_map(|file| file.deletions).sum(),
    }
}

/// Plumbing (`diff-index`) rather than `git diff`, which rewrites the index to refresh it
/// and so races the agent's own `git add` for `index.lock`.
fn uncommitted_files(dir: &str) -> Result<Changes, String> {
    let compare = |base: String| {
        let output = git::stdout(
            dir,
            &["diff-index", "-M", "--raw", "--numstat", "-z", &base, "--"],
        )?;
        Ok::<_, String>((base, parse_changes(&output)))
    };
    // Each git process takes a while to start on Windows, so the commit of HEAD is asked for
    // while comparing with it.
    let (likely, untracked) = thread::scope(|threads| {
        let untracked = threads
            .spawn(|| git::stdout(dir, &["ls-files", "--others", "--exclude-standard", "-z"]));
        let head = threads.spawn(|| checkout(dir));
        let compared = compare("HEAD".to_owned());
        let head = head
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let likely = compared
            .ok()
            .and_then(|(_, files)| Some((head.ok()??.head, files)));
        let untracked = untracked
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (likely, untracked)
    });
    let untracked = untracked?;
    let (base, mut files) = match likely {
        Some(compared) => compared,
        None => compare(checkout(dir)?.map_or_else(|| EMPTY_TREE.to_owned(), |at| at.head))?,
    };
    files.extend(
        untracked
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(|path| DiffFile {
                path: path.to_owned(),
                old_path: None,
                status: DiffFileStatus::Untracked,
                additions: count_lines(&Path::new(dir).join(path)),
                deletions: Some(0),
            }),
    );
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Changes {
        base,
        tip: None,
        files,
    })
}

/// The unified diff of one file listed by [`files`], between the `base` and `tip` it was
/// listed with.
pub fn file(dir: &str, base: &str, tip: Option<&str>, file: &DiffFile) -> Result<FileDiff, String> {
    if let Some(tip) = tip {
        return checkpoint::file_diff(dir, base, tip, file);
    }
    let text = if file.status == DiffFileStatus::Untracked {
        git::stdout_allowing_differences(
            dir,
            &[
                "diff",
                "--no-color",
                "--no-index",
                "--",
                "/dev/null",
                &file.path,
            ],
        )?
    } else {
        let mut args = vec![
            "diff-index",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "-M",
            base,
            "--",
        ];
        let paths = tracked_paths(file);
        args.extend(paths.iter().map(String::as_str));
        git::stdout(dir, &args)?
    };
    Ok(truncate(&text))
}

/// The paths of a listed file as git takes them: from the repository's root, as they are listed,
/// even when `dir` is a folder in it, and with no character standing for others.
pub(crate) fn tracked_paths(file: &DiffFile) -> Vec<String> {
    file.old_path
        .iter()
        .chain([&file.path])
        .map(|path| format!(":(top,literal){path}"))
        .collect()
}

/// What is checked out at `dir`; `None` before the first commit.
fn checkout(dir: &str) -> Result<Option<Checkout>, String> {
    let printed = match git::stdout(dir, &["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"]) {
        Ok(printed) => printed,
        Err(_) if is_unborn(dir) => return Ok(None),
        Err(detail) => return Err(detail),
    };
    let mut lines = printed.lines().map(str::trim);
    let head = lines.next().unwrap_or_default().to_owned();
    let name = match lines.next() {
        Some(name) => name.to_owned(),
        // Left out when a tag is named HEAD too.
        None => git::stdout(dir, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_default(),
    };
    let branch = name.trim().strip_prefix("refs/heads/").map(str::to_owned);
    Ok(Some(Checkout { head, branch }))
}

/// Whether HEAD names a branch that has no commit yet.
fn is_unborn(dir: &str) -> bool {
    git::stdout(dir, &["symbolic-ref", "--quiet", "HEAD"])
        .and_then(|name| git::stdout(dir, &["for-each-ref", name.trim()]))
        .is_ok_and(|found| found.trim().is_empty())
}

/// The branch hoshi made this one from, else the default one; `None` without either. Origin's
/// copy wins, as the one a pull request targets.
fn branch_base(dir: &str, checkout: &Checkout) -> Result<Option<Base>, String> {
    let recorded = checkout
        .branch
        .as_deref()
        .and_then(|branch| git::branch_config(dir, branch, git::BASE_CONFIG));
    if let Some(name) = recorded
        && let Some(base) = find_branch(
            dir,
            &[
                (
                    format!("origin/{name}"),
                    format!("refs/remotes/origin/{name}"),
                ),
                (name.clone(), format!("refs/heads/{name}")),
            ],
        )?
    {
        return Ok(Some(base));
    }
    let Some(name) = find_default_branch(dir)? else {
        return Ok(None);
    };
    if let Some(base) = find_branch(dir, &[default_reference(name)])? {
        return Ok(Some(base));
    }
    forget_default_branch(dir);
    match find_default_branch(dir)? {
        Some(name) => find_branch(dir, &[default_reference(name)]),
        None => Ok(None),
    }
}

/// The default branch with its full ref: origin's, unless it only exists here.
fn default_reference(name: String) -> (String, String) {
    let reference = if name.starts_with("origin/") {
        format!("refs/remotes/{name}")
    } else {
        format!("refs/heads/{name}")
    };
    (name, reference)
}

/// The first of `candidates`, each a name and its full ref, that exists. A tag may share a
/// branch's name, so the name alone won't do.
fn find_branch(dir: &str, candidates: &[(String, String)]) -> Result<Option<Base>, String> {
    let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
    args.extend(candidates.iter().map(|(_, reference)| reference.as_str()));
    let found = git::stdout(dir, &args)?;
    let commits: HashMap<&str, &str> = found
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .collect();
    Ok(candidates.iter().find_map(|(name, reference)| {
        commits.get(reference.as_str()).map(|commit| Base {
            name: name.clone(),
            commit: (*commit).to_owned(),
        })
    }))
}

fn forget_default_branch(dir: &str) {
    DEFAULT_BRANCHES_SEEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .remove(dir);
}

/// The branch a feature branch is compared with: origin's default, else the first that
/// exists of the usual names. Remembered for a while, since it almost never changes.
pub(crate) fn default_branch(dir: &str) -> Result<String, String> {
    find_default_branch(dir)?.ok_or_else(|| "no default branch to compare with".to_owned())
}

fn find_default_branch(dir: &str) -> Result<Option<String>, String> {
    let seen = || {
        DEFAULT_BRANCHES_SEEN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    };
    if let Some((branch, at)) = seen().get_or_insert_with(HashMap::new).get(dir)
        && at.elapsed() < DEFAULT_BRANCH_TTL
    {
        return Ok(Some(branch.clone()));
    }
    let remote_default = git::stdout(
        dir,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|name| name.trim().strip_prefix("refs/remotes/").map(str::to_owned));
    let candidates: Vec<_> = remote_default
        .into_iter()
        .chain(DEFAULT_BRANCHES.map(str::to_owned))
        .map(default_reference)
        .collect();
    let Some(found) = find_branch(dir, &candidates)? else {
        return Ok(None);
    };
    seen()
        .get_or_insert_with(HashMap::new)
        .insert(dir.to_owned(), (found.name.clone(), Instant::now()));
    Ok(Some(found.name))
}

/// One `diff-index --raw` entry: its status letter, paths, and whether the mode changed.
struct RawChange {
    kind: char,
    path: String,
    old_path: Option<String>,
    mode_changed: bool,
}

/// `git diff-index --raw --numstat -z`: the raw entries, then the counts.
///
/// Without a refreshed index, a file only touched is listed as modified in the raw
/// entries but has no count; those are dropped.
pub(crate) fn parse_changes(output: &str) -> Vec<DiffFile> {
    let mut tokens = output.split('\0').filter(|token| !token.is_empty());
    let mut changes = Vec::new();
    let mut counts = HashMap::new();
    while let Some(token) = tokens.next() {
        if let Some(meta) = token.strip_prefix(':') {
            let fields: Vec<&str> = meta.split_whitespace().collect();
            let kind = fields
                .get(4)
                .and_then(|status| status.chars().next())
                .unwrap_or('M');
            let mode_changed = fields.first() != fields.get(1);
            let (old_path, path) = if matches!(kind, 'R' | 'C') {
                let (Some(old_path), Some(path)) = (tokens.next(), tokens.next()) else {
                    break;
                };
                (Some(old_path.to_owned()), path)
            } else {
                let Some(path) = tokens.next() else { break };
                (None, path)
            };
            changes.push(RawChange {
                kind,
                path: path.to_owned(),
                old_path,
                mode_changed,
            });
            continue;
        }
        let mut fields = token.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            let _old_path = tokens.next();
            match tokens.next() {
                Some(path) => path,
                None => break,
            }
        } else {
            path
        };
        counts.insert(
            path.to_owned(),
            (added.parse::<u32>().ok(), deleted.parse::<u32>().ok()),
        );
    }
    changes
        .into_iter()
        .filter(|change| {
            change.kind != 'M' || change.mode_changed || counts.contains_key(&change.path)
        })
        .map(|change| {
            let (additions, deletions) = counts.get(&change.path).copied().unwrap_or((None, None));
            let status = match change.kind {
                'R' => DiffFileStatus::Renamed,
                'A' | 'C' => DiffFileStatus::Added,
                'D' => DiffFileStatus::Deleted,
                _ => DiffFileStatus::Modified,
            };
            DiffFile {
                path: change.path,
                old_path: change.old_path,
                status,
                additions,
                deletions,
            }
        })
        .collect()
}

fn count_lines(path: &Path) -> Option<u32> {
    if std::fs::metadata(path).ok()?.len() > MAX_COUNTED_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.iter().take(8000).any(|byte| *byte == 0) {
        return None;
    }
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    let unterminated = bytes.last().is_some_and(|byte| *byte != b'\n');
    Some((newlines + usize::from(unterminated)) as u32)
}

pub(crate) fn truncate(text: &str) -> FileDiff {
    match text.match_indices('\n').nth(MAX_DIFF_LINES - 1) {
        Some((index, _)) => FileDiff {
            text: text[..=index].to_owned(),
            truncated: true,
        },
        None => FileDiff {
            text: text.to_owned(),
            truncated: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repository(name: &str) -> (PathBuf, String) {
        let repo = git::tests::temp_repository(name);
        let dir = repo.to_string_lossy().into_owned();
        (repo, dir)
    }

    fn commit(repo: &Path, name: &str, text: &str) {
        let dir = repo.to_string_lossy();
        std::fs::write(repo.join(name), text).unwrap();
        git::stdout(&dir, &["add", "."]).unwrap();
        git::stdout(&dir, &["commit", "-m", name]).unwrap();
    }

    #[test]
    fn reads_raw_entries_with_their_counts() {
        let raw = |modes: &str, status: &str| format!(":{modes} 1111111 0000000 {status}");
        let output = [
            raw("100644 100644", "M"),
            "src/a.rs".into(),
            raw("100644 100644", "R087"),
            "old/b.rs".into(),
            "new/b.rs".into(),
            raw("000000 100644", "A"),
            "c.txt".into(),
            raw("100644 000000", "D"),
            "gone.rs".into(),
            raw("100644 100644", "M"),
            "image.png".into(),
            raw("100644 100644", "M"),
            "touched.rs".into(),
            raw("100644 100755", "M"),
            "run.sh".into(),
            "3\t1\tsrc/a.rs".into(),
            "4\t0\t".into(),
            "old/b.rs".into(),
            "new/b.rs".into(),
            "1\t0\tc.txt".into(),
            "0\t2\tgone.rs".into(),
            "-\t-\timage.png".into(),
            String::new(),
        ]
        .join("\0");

        let files: Vec<_> = parse_changes(&output)
            .into_iter()
            .map(|file| {
                (
                    file.path,
                    file.old_path,
                    file.status,
                    file.additions,
                    file.deletions,
                )
            })
            .collect();

        assert_eq!(
            files,
            [
                (
                    "src/a.rs".into(),
                    None,
                    DiffFileStatus::Modified,
                    Some(3),
                    Some(1)
                ),
                (
                    "new/b.rs".into(),
                    Some("old/b.rs".into()),
                    DiffFileStatus::Renamed,
                    Some(4),
                    Some(0)
                ),
                (
                    "c.txt".into(),
                    None,
                    DiffFileStatus::Added,
                    Some(1),
                    Some(0)
                ),
                (
                    "gone.rs".into(),
                    None,
                    DiffFileStatus::Deleted,
                    Some(0),
                    Some(2)
                ),
                (
                    "image.png".into(),
                    None,
                    DiffFileStatus::Modified,
                    None,
                    None
                ),
                ("run.sh".into(), None, DiffFileStatus::Modified, None, None),
            ]
        );
    }

    #[test]
    fn long_diffs_are_cut() {
        let long = "line\n".repeat(MAX_DIFF_LINES + 10);

        let diff = truncate(&long);

        assert!(diff.truncated);
        assert_eq!(diff.text.lines().count(), MAX_DIFF_LINES);
        assert!(!truncate("a\nb\n").truncated);
    }

    #[test]
    fn a_branch_compares_with_the_base_it_was_made_from() {
        let repo = git::tests::temp_repository("diff-base");
        let dir = repo.to_string_lossy().into_owned();
        let commit = |name: &str| {
            std::fs::write(repo.join(name), "x").unwrap();
            git::stdout(&dir, &["add", name]).unwrap();
            git::stdout(&dir, &["commit", "-m", name]).unwrap();
        };
        git::stdout(&dir, &["switch", "-c", "dev"]).unwrap();
        commit("dev.txt");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit("feature.txt");
        let paths = || {
            files(&dir, DiffScope::Branch)
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(), ["dev.txt", "feature.txt"]);

        git::set_branch_config(&dir, "feature", git::BASE_CONFIG, "dev").unwrap();

        assert_eq!(paths(), ["feature.txt"]);

        git::stdout(&dir, &["update-ref", "refs/remotes/origin/dev", "dev"]).unwrap();
        git::stdout(&dir, &["branch", "-D", "dev"]).unwrap();

        assert_eq!(paths(), ["feature.txt"], "only origin has the base now");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_file_of_a_branch_shows_its_changes_since_the_base_it_was_listed_with() {
        let repo = git::tests::temp_repository("diff-file-base");
        let dir = repo.to_string_lossy().into_owned();
        let commit = |text: &str| {
            std::fs::write(repo.join("notes.txt"), text).unwrap();
            git::stdout(&dir, &["add", "."]).unwrap();
            git::stdout(&dir, &["commit", "-m", "notes"]).unwrap();
        };
        commit("one\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit("one\ntwo\n");
        std::fs::write(repo.join("notes.txt"), "one\ntwo\nthree\n").unwrap();

        let added = |scope| {
            let changes = files(&dir, scope).unwrap();
            let diff = file(
                &dir,
                &changes.base,
                changes.tip.as_deref(),
                &changes.files[0],
            )
            .unwrap();
            let added = |line: &&str| line.starts_with('+') && !line.starts_with("+++");
            diff.text
                .lines()
                .filter(added)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };

        assert_eq!(added(DiffScope::Uncommitted), ["+three"]);
        assert_eq!(added(DiffScope::Branch), ["+two"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_branch_adds_up_what_it_committed_against_origins_copy_of_its_base() {
        let repo = git::tests::temp_repository("diff-branch-total");
        let dir = repo.to_string_lossy().into_owned();
        let commit = |text: &str| {
            std::fs::write(repo.join("notes.txt"), text).unwrap();
            git::stdout(&dir, &["add", "."]).unwrap();
            git::stdout(&dir, &["commit", "-m", "notes"]).unwrap();
        };
        let total = || {
            let changes = branch_changes(&dir).unwrap().unwrap();
            let summary = changes.summary;
            (
                changes.base,
                summary.files,
                summary.additions,
                summary.deletions,
            )
        };
        let expected =
            |files, additions, deletions| ("origin/main".to_owned(), files, additions, deletions);
        commit("one\n");
        git::stdout(&dir, &["update-ref", "refs/remotes/origin/main", "main"]).unwrap();
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        git::set_branch_config(&dir, "feature", git::BASE_CONFIG, "main").unwrap();
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
        assert_eq!(total(), expected(0, 0, 0), "nothing is committed yet");

        commit("one\ntwo\n");
        assert_eq!(total(), expected(1, 1, 0));

        commit("two\nthree\n");
        assert_eq!(total(), expected(1, 2, 1), "a new commit counts again");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_branch_file_shows_the_commit_it_was_listed_at() {
        let (repo, dir) = repository("diff-branch-moved");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit(&repo, "notes.txt", "one\ntwo\n");
        let listed = files(&dir, DiffScope::Branch).unwrap();
        commit(&repo, "notes.txt", "one\nthree\n");

        let diff = file(&dir, &listed.base, listed.tip.as_deref(), &listed.files[0]).unwrap();

        assert!(diff.text.ends_with("+two\n"), "{:?}", diff.text);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_base_that_shares_no_history_is_not_replaced_by_another() {
        let (repo, dir) = repository("diff-unrelated-base");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["switch", "--orphan", "other"]).unwrap();
        commit(&repo, "other.txt", "x\n");
        git::stdout(&dir, &["update-ref", "refs/remotes/origin/dev", "HEAD"]).unwrap();
        git::stdout(&dir, &["switch", "main"]).unwrap();
        git::stdout(&dir, &["branch", "dev"]).unwrap();
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        git::set_branch_config(&dir, "feature", git::BASE_CONFIG, "dev").unwrap();

        assert!(branch_changes(&dir).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_local_base_named_like_one_of_origin_is_found() {
        let (repo, dir) = repository("diff-origin-like-base");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["switch", "-c", "origin/dev"]).unwrap();
        commit(&repo, "base.txt", "x\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit(&repo, "feature.txt", "x\n");
        git::set_branch_config(&dir, "feature", git::BASE_CONFIG, "origin/dev").unwrap();

        let changes = branch_changes(&dir).unwrap().unwrap();

        assert_eq!(
            (changes.base.as_str(), changes.summary.files),
            ("origin/dev", 1)
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn comparisons_asked_at_the_same_time_share_one_read() {
        let (repo, dir) = repository("diff-shared-read");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit(&repo, "notes.txt", "two\n");
        let at = checkout(&dir).unwrap().unwrap();
        let base = branch_base(&dir, &at).unwrap().unwrap();
        let start = std::sync::Barrier::new(2);
        let read = || {
            start.wait();
            compare_branch(&dir, &at, &base).unwrap().files
        };

        let (first, second) = thread::scope(|threads| {
            let first = threads.spawn(read);
            (read(), first.join().unwrap())
        });

        assert!(Arc::ptr_eq(&first, &second));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_tag_named_as_the_base_is_not_taken_for_it() {
        let (repo, dir) = repository("diff-tagged-base");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["tag", "main"]).unwrap();
        commit(&repo, "notes.txt", "one\ntwo\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();

        let changes = branch_changes(&dir).unwrap().unwrap();

        assert_eq!((changes.base.as_str(), changes.summary.files), ("main", 0));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_tag_named_as_a_usual_default_does_not_hide_the_real_one() {
        let (repo, dir) = repository("diff-tagged-default");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["branch", "-m", "master"]).unwrap();
        git::stdout(&dir, &["tag", "main"]).unwrap();
        assert_eq!(branch_changes(&dir).unwrap().unwrap().base, "master");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn origins_default_is_found_beside_a_tag_and_a_branch_of_its_name() {
        let (repo, dir) = repository("diff-ambiguous-default");
        commit(&repo, "notes.txt", "one\n");
        let set = |args: &[&str]| git::stdout(&dir, args).unwrap();
        set(&["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
        set(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        set(&["tag", "origin/trunk"]);
        set(&["branch", "origin/trunk"]);
        set(&["switch", "-c", "feature"]);
        commit(&repo, "notes.txt", "two\n");

        let changes = branch_changes(&dir).unwrap().unwrap();

        assert_eq!(
            (changes.base.as_str(), changes.summary.files),
            ("origin/trunk", 1)
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_tag_named_head_does_not_detach_the_branch() {
        let (repo, dir) = repository("diff-tagged-head");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["update-ref", "refs/tags/HEAD", "HEAD"]).unwrap();
        let changes = branch_changes(&dir).unwrap().unwrap();
        assert_eq!(changes.branch.as_deref(), Some("main"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_folder_of_a_repository_shows_each_file_its_own_changes() {
        let (repo, dir) = repository("diff-subfolder");
        let folder = repo.join("app");
        std::fs::create_dir_all(&folder).unwrap();
        commit(&repo, "app/notes.txt", "one\n");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        commit(&repo, "app/notes.txt", "inner\n");
        commit(&repo, "notes.txt", "outer\n");
        std::fs::write(repo.join("app/notes.txt"), "inner again\n").unwrap();
        std::fs::write(repo.join("notes.txt"), "outer again\n").unwrap();
        let folder = folder.to_string_lossy();
        for (scope, inner, outer) in [
            (DiffScope::Branch, "+inner\n", "+outer\n"),
            (DiffScope::Uncommitted, "+inner again\n", "+outer again\n"),
        ] {
            let listed = files(&folder, scope).unwrap();
            let paths: Vec<_> = listed.files.iter().map(|file| file.path.as_str()).collect();
            assert_eq!(paths, ["app/notes.txt", "notes.txt"]);
            for (at, added) in [(0, inner), (1, outer)] {
                let tip = listed.tip.as_deref();
                let diff = file(&folder, &listed.base, tip, &listed.files[at]).unwrap();
                assert!(diff.text.ends_with(added), "{scope:?} {:?}", diff.text);
            }
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_default_branch_that_went_away_is_looked_up_again() {
        let (repo, dir) = repository("diff-default-gone");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["update-ref", "refs/remotes/origin/main", "main"]).unwrap();
        let base = || branch_changes(&dir).unwrap().unwrap().base;
        assert_eq!(base(), "origin/main");

        git::stdout(&dir, &["update-ref", "-d", "refs/remotes/origin/main"]).unwrap();

        assert_eq!(base(), "main");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn nothing_to_compare_with_is_told_from_a_failure() {
        let (repo, dir) = repository("diff-no-base");
        commit(&repo, "notes.txt", "one\n");
        git::stdout(&dir, &["branch", "-m", "trunk"]).unwrap();
        assert_eq!(branch_changes(&dir), Ok(None));

        let elsewhere = repo.join("missing").to_string_lossy().into_owned();
        assert!(branch_changes(&elsewhere).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_name_with_pattern_characters_shows_only_its_own_changes() {
        let (repo, dir) = repository("diff-literal-paths");
        for name in ["[id].txt", "i.txt"] {
            commit(&repo, name, "one\n");
        }
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        for name in ["[id].txt", "i.txt"] {
            commit(&repo, name, "one\ntwo\n");
        }
        for name in ["[id].txt", "i.txt"] {
            std::fs::write(repo.join(name), "three\n").unwrap();
        }
        for scope in [DiffScope::Branch, DiffScope::Uncommitted] {
            let listed = files(&dir, scope).unwrap();
            assert_eq!(listed.files[0].path, "[id].txt");
            let diff = file(&dir, &listed.base, listed.tip.as_deref(), &listed.files[0]).unwrap();
            assert_eq!(diff.text.matches("diff --git").count(), 1, "{scope:?}");
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_listed_file_keeps_its_changes_when_they_are_committed_before_it_is_read() {
        let repo = git::tests::temp_repository("diff-committed-meanwhile");
        let dir = repo.to_string_lossy().into_owned();
        let commit = || {
            git::stdout(&dir, &["add", "."]).unwrap();
            git::stdout(&dir, &["commit", "-m", "notes"]).unwrap();
        };
        std::fs::write(repo.join("notes.txt"), "one\n").unwrap();
        commit();
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();

        let changes = files(&dir, DiffScope::Uncommitted).unwrap();
        commit();
        let diff = file(&dir, &changes.base, None, &changes.files[0]).unwrap();

        assert!(diff.text.ends_with("+two\n"), "{:?}", diff.text);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn before_the_first_commit_what_is_staged_counts_as_added() {
        let repo = std::env::temp_dir().join(format!("hoshi-diff-unborn-{}", std::process::id()));
        std::fs::create_dir_all(&repo).unwrap();
        let dir = repo.to_string_lossy().into_owned();
        git::init(&dir).unwrap();
        std::fs::write(repo.join("first.txt"), "one\n").unwrap();
        git::stdout(&dir, &["add", "."]).unwrap();

        let changes = files(&dir, DiffScope::Uncommitted).unwrap();

        assert_eq!(changes.files[0].status, DiffFileStatus::Added);
        let diff = file(&dir, &changes.base, None, &changes.files[0]).unwrap();
        assert!(diff.text.contains("+one"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn lists_changes_of_a_real_repository() {
        let repo = git::tests::temp_repository("diff");
        let dir = repo.to_string_lossy().into_owned();
        std::fs::write(repo.join("tracked.txt"), "one\n").unwrap();
        std::fs::write(repo.join("touched.txt"), "same\n").unwrap();
        git::stdout(&dir, &["add", "tracked.txt", "touched.txt"]).unwrap();
        git::stdout(&dir, &["commit", "-m", "add"]).unwrap();
        std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(repo.join("touched.txt"), "same\n").unwrap();
        std::fs::write(repo.join("new.txt"), "a\nb\nc").unwrap();

        let Changes { base, files, .. } = files(&dir, DiffScope::Uncommitted).unwrap();

        let summary: Vec<_> = files
            .iter()
            .map(|file| (file.path.as_str(), file.status, file.additions))
            .collect();
        assert_eq!(
            summary,
            [
                ("new.txt", DiffFileStatus::Untracked, Some(3)),
                ("tracked.txt", DiffFileStatus::Modified, Some(1)),
            ]
        );
        let tracked = file(&dir, &base, None, &files[1]).unwrap();
        assert!(tracked.text.contains("+two"));
        let untracked = file(&dir, &base, None, &files[0]).unwrap();
        assert!(untracked.text.contains("+c"));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
