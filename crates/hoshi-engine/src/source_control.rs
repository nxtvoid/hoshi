//! The git behind the thread's commit, push and pull request actions.

use crate::{diff, git, pull_request_link};
use hoshi_core::GitStatus;
use hoshi_forge::RepositoryRef;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const RECENT_SUBJECTS: &str = "20";
const TEMPLATES: [&str; 4] = [
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    "PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.md",
];

/// What `dir`'s checkout allows.
pub fn status(dir: &str) -> Result<GitStatus, String> {
    let output = git::stdout(
        dir,
        &[
            "status",
            "--porcelain=2",
            "--branch",
            "-z",
            "--untracked-files=normal",
        ],
    )?;
    let mut status = parse_status(&output);
    let origin = git::origin_url(dir);
    status.has_remote = origin.is_some();
    status.forge = origin
        .as_deref()
        .and_then(hoshi_forge::parse_remote)
        .map(|repository| repository.forge);
    if let Some(branch) = status.branch.clone() {
        let base = base_branch(dir, &branch);
        status.default_branch = base.as_ref().map(|(name, _)| name.clone());
        if let Some((name, reference)) = base
            && name != branch
        {
            status.ahead_of_default =
                git::stdout(dir, &["rev-list", "--count", &format!("{reference}..HEAD")])
                    .ok()
                    .and_then(|count| count.trim().parse().ok())
                    .unwrap_or(0);
        }
    }
    Ok(status)
}

/// `git status --porcelain=2 --branch -z`.
fn parse_status(output: &str) -> GitStatus {
    let mut status = GitStatus::default();
    for entry in output.split('\0') {
        if let Some(head) = entry.strip_prefix("# branch.head ") {
            status.branch = (head != "(detached)").then(|| head.to_owned());
        } else if entry.starts_with("# branch.upstream ") {
            status.has_upstream = true;
        } else if let Some(counts) = entry.strip_prefix("# branch.ab ") {
            let mut counts = counts.split_whitespace();
            let count = |text: Option<&str>| {
                text.map(|text| text.trim_start_matches(['+', '-']))
                    .and_then(|text| text.parse().ok())
                    .unwrap_or(0)
            };
            status.ahead = count(counts.next());
            status.behind = count(counts.next());
        } else if ["1 ", "2 ", "u ", "? "]
            .iter()
            .any(|kind| entry.starts_with(kind))
        {
            status.has_changes = true;
        }
    }
    status
}

/// The branch `branch` goes back into, by name and by the ref to compare with: the base
/// hoshi recorded for it, else the repository's default branch. Origin's copy wins, as
/// the one a pull request targets.
pub fn base_branch(dir: &str, branch: &str) -> Option<(String, String)> {
    let name = match git::branch_config(dir, branch, git::BASE_CONFIG) {
        Some(base) => base,
        None => {
            let default = diff::default_branch(dir).ok()?;
            default
                .strip_prefix("origin/")
                .unwrap_or(&default)
                .to_owned()
        }
    };
    let reference = [format!("origin/{name}"), name.clone()]
        .into_iter()
        .find(|reference| {
            git::stdout(dir, &["rev-parse", "--verify", "--quiet", reference]).is_ok()
        })?;
    Some((name, reference))
}

/// What a commit of `paths` (every change when `None`) would hold, read from a copy of the
/// index so the user's own stays as it is.
pub struct Staged {
    /// `git diff --cached --name-status`.
    pub files: String,
    pub patch: String,
}

pub fn preview(dir: &str, paths: Option<&[String]>) -> Result<Staged, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let index = git::stdout(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    let index = PathBuf::from(index.trim());
    let copy = index.with_file_name(format!(
        "hoshi-commit-index-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    copy_index(&index, &copy);
    let staged = (|| {
        let env = [("GIT_INDEX_FILE", copy.as_os_str())];
        git::stdout_with_env(dir, &add_args(paths), &env)?;
        let files = cached(dir, &env, &["--name-status"])?;
        let patch = cached(dir, &env, &["--patch", "--minimal", "--no-color"])?;
        Ok(Staged { files, patch })
    })();
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(copy.with_extension("lock"));
    staged
}

fn cached(dir: &str, env: &[(&str, &OsStr)], args: &[&str]) -> Result<String, String> {
    let mut all = vec!["diff", "--cached", "--no-ext-diff"];
    all.extend_from_slice(args);
    git::stdout_with_env(dir, &all, env)
}

/// A copy older by a second, so files changed just before are hashed again.
fn copy_index(index: &Path, copy: &Path) {
    let Ok(modified) = std::fs::metadata(index).and_then(|metadata| metadata.modified()) else {
        return;
    };
    if std::fs::copy(index, copy).is_err() {
        return;
    }
    let older = modified
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(modified);
    if let Ok(file) = std::fs::File::options().write(true).open(copy) {
        let _ = file.set_modified(older);
    }
}

fn add_args(paths: Option<&[String]>) -> Vec<&str> {
    let mut args = vec!["add", "--all"];
    if let Some(paths) = paths {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    args
}

/// The repository's latest commit subjects, newest first.
pub fn recent_subjects(dir: &str) -> Vec<String> {
    git::stdout(dir, &["log", "-n", RECENT_SUBJECTS, "--format=%s"])
        .map(|log| log.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Stages `paths` (every change when `None`) and commits them. `None` when nothing was
/// staged; otherwise the commit's short hash.
pub fn commit(
    dir: &str,
    paths: Option<&[String]>,
    subject: &str,
    body: &str,
) -> Result<Option<String>, String> {
    git::stdout(dir, &add_args(paths))?;
    if git::stdout(dir, &["diff", "--cached", "--name-only"])?
        .trim()
        .is_empty()
    {
        return Ok(None);
    }
    let mut args = vec!["commit", "--quiet", "-m", subject];
    if !body.trim().is_empty() {
        args.extend(["-m", body]);
    }
    git::slow_stdout(dir, &args)?;
    git::stdout(dir, &["rev-parse", "--short", "HEAD"]).map(|hash| Some(hash.trim().to_owned()))
}

/// Starts `branch` where the checkout is, keeping its changes, and switches to it.
pub fn create_branch(dir: &str, branch: &str) -> Result<(), String> {
    git::stdout(dir, &["switch", "-c", branch]).map(|_| ())
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushFailure {
    /// The remote has commits the branch lacks.
    Behind,
    /// Git reported a push destination that does not match the verified repository.
    WrongDestination,
    Other(String),
}

/// Pushes `branch` to `origin` and tracks it there. Returns `true` when commits or refs were
/// actually pushed, and `false` when the remote was already up to date.
pub fn push(dir: &str, branch: &str) -> Result<bool, PushFailure> {
    let output = git::slow_output(
        dir,
        &["push", "--porcelain", "--set-upstream", "origin", branch],
    )
    .map_err(PushFailure::Other)?;
    parse_push_output(
        output.status.success(),
        &output.stdout,
        &output.stderr,
        None,
    )
}

/// Where a push goes and how, read at once so neither follows a later change of `origin`.
pub(crate) struct PushTarget {
    /// The URL `origin` pushes to, with git's rewrites applied. Only [`push_to`] reaches it
    /// as is.
    pub url: String,
    /// See [`origin_push_settings`].
    settings: Vec<(String, String)>,
}

/// What [`push_to`] left on the remote.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Pushed {
    /// The commit the remote's branch is at.
    pub tip: String,
    /// Whether the remote lacked it.
    pub updated: bool,
    /// Where `origin` had the branch before the push, as last known here.
    tracked: Option<String>,
}

/// Pushes `branch` to the verified `target` and nowhere else, whatever `url.*.insteadOf` and
/// `url.*.pushInsteadOf` rules git reads when it starts. Git rewrites a URL once, by the rule
/// with the longest match, and a rule in a config file wins a tie against one on the command
/// line. So it is handed a random alias no config can name, with rules that turn the whole of
/// it into its URL. The alias is an `https` URL, as Git LFS refuses other names, on a host that
/// never resolves. Its config goes in the environment, as other accounts may read the
/// arguments of a process and a URL may hold a password.
pub(crate) fn push_to(
    dir: &str,
    target: &PushTarget,
    expected: &RepositoryRef,
    branch: &str,
) -> Result<Pushed, PushFailure> {
    let head = format!("refs/heads/{branch}");
    let tip = git::stdout(dir, &["rev-parse", "--verify", &head])
        .map_err(PushFailure::Other)?
        .trim()
        .to_owned();
    let tracked = git::stdout(
        dir,
        &["rev-parse", "--verify", "--quiet", &tracking_ref(branch)],
    )
    .ok()
    .map(|tracked| tracked.trim().to_owned());
    let PushTarget { url, settings } = target;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|error| PushFailure::Other(error.to_string()))?;
    let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let alias = format!("https://hoshi-push-{nonce}.invalid/");
    let mut config = vec![
        (format!("url.{url}.insteadOf"), alias.clone()),
        (format!("url.{url}.pushInsteadOf"), alias.clone()),
        // Git moves the refs of `origin` itself after a push to its URL, over what a fetch
        // recorded meanwhile, unless the name it pushes to has settings of its own.
        (format!("remote.{alias}.skipDefaultUpdate"), "true".into()),
    ];
    config.extend(
        settings
            .iter()
            .map(|(name, value)| (format!("remote.{alias}.{name}"), value.clone())),
    );
    let refspec = format!("{tip}:{head}");
    let output = git::slow_output_with_config(
        dir,
        &["push", "--porcelain", "--", &alias, &refspec],
        &config,
    )
    .map_err(PushFailure::Other)?;
    let updated = parse_push_output(
        output.status.success(),
        &output.stdout,
        &output.stderr,
        Some(expected),
    )?;
    Ok(Pushed {
        tip,
        updated,
        tracked,
    })
}

/// The settings of `origin` that a push by URL would miss, by name and value: how to reach
/// the repository and where Git LFS uploads, never which repository it is. Those in the
/// config come last, as they win over the repository's `.lfsconfig`.
fn origin_push_settings(dir: &str) -> Vec<(String, String)> {
    const PREFIX: &str = "remote.origin.";
    let read = |file: &[&str], names: &str| {
        let pattern = format!(r"^remote\.origin\.({names})$");
        let mut args = vec!["config", "-z"];
        args.extend_from_slice(file);
        args.extend(["--get-regexp", &pattern]);
        git::stdout(dir, &args).unwrap_or_default()
    };
    let file = git::stdout(dir, &["rev-parse", "--show-toplevel"])
        .map(|root| format!("{}/.lfsconfig", root.trim_end_matches(['\r', '\n'])))
        .ok()
        .filter(|path| Path::new(path).exists());
    // As Git LFS looks for it: the file, else the index's, else the last commit's.
    let lfs_config = match &file {
        Some(path) => read(&["--file", path], "lfsurl"),
        None => [":.lfsconfig", "HEAD:.lfsconfig"]
            .into_iter()
            .find(|blob| git::stdout(dir, &["rev-parse", "--verify", "--quiet", blob]).is_ok())
            .map(|blob| read(&["--blob", blob], "lfsurl"))
            .unwrap_or_default(),
    };
    let config = read(&[], "lfsurl|lfspushurl|proxy|proxyauthmethod|receivepack");
    lfs_config
        .split('\0')
        .chain(config.split('\0'))
        .filter_map(|entry| {
            let (key, value) = entry.split_once('\n')?;
            Some((key.strip_prefix(PREFIX)?.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Where and how `origin` pushes, once [`verified_push_url`] knows it. `None` too when the
/// settings change while the URL is read, as they may be another `origin`'s.
pub(crate) fn verified_push_target(dir: &str, expected: &RepositoryRef) -> Option<PushTarget> {
    let settings = origin_push_settings(dir);
    let url = verified_push_url(dir, expected)?;
    (origin_push_settings(dir) == settings).then_some(PushTarget { url, settings })
}

/// The URL `origin` pushes to, once both its fetch and push destinations are known to be
/// `expected`.
pub(crate) fn verified_push_url(dir: &str, expected: &RepositoryRef) -> Option<String> {
    let fetch_url = git::read_origin_url(dir).ok().flatten()?;
    let fetch_repo = hoshi_forge::parse_remote(&fetch_url)?;
    if !pull_request_link::same_repository(&fetch_repo, expected) {
        return None;
    }
    let push_urls = git::read_origin_push_urls(dir).ok()?;
    if push_urls.is_empty() {
        return None;
    }
    for push_url in &push_urls {
        let actual = hoshi_forge::parse_remote(push_url)?;
        if !pull_request_link::same_repository(&actual, expected) {
            return None;
        }
    }
    push_urls.into_iter().next()
}

fn tracking_ref(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// Records where `origin` has `branch` after a push, as pushing to it by name does, unless a
/// fetch recorded it meanwhile. With `set_upstream`, `branch` tracks it from then on.
pub(crate) fn record_origin_tracking(dir: &str, branch: &str, pushed: &Pushed, set_upstream: bool) {
    let before = pushed.tracked.as_deref().unwrap_or_default();
    let tracking = tracking_ref(branch);
    let recorded = git::stdout(dir, &["update-ref", &tracking, &pushed.tip, before]).is_ok();
    let tracked = || git::stdout(dir, &["rev-parse", "--verify", "--quiet", &tracking]).is_ok();
    if !set_upstream || !(recorded || tracked()) {
        return;
    }
    let previous = git::branch_config(dir, branch, "remote");
    if git::set_branch_config(dir, branch, "remote", "origin").is_err()
        || git::set_branch_config(dir, branch, "merge", &format!("refs/heads/{branch}")).is_ok()
    {
        return;
    }
    // Half an upstream would name a branch nobody chose.
    let _ = match previous {
        Some(previous) => git::set_branch_config(dir, branch, "remote", &previous),
        None => git::stdout(
            dir,
            &["config", "--unset", &format!("branch.{branch}.remote")],
        )
        .map(|_| ()),
    };
}

fn parse_push_output(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
    expected: Option<&RepositoryRef>,
) -> Result<bool, PushFailure> {
    let stdout = String::from_utf8_lossy(stdout);
    if !success {
        let stderr = String::from_utf8_lossy(stderr).trim().to_owned();
        let behind = ["non-fast-forward", "fetch first", "[rejected]"]
            .iter()
            .any(|sign| stdout.contains(sign) || stderr.contains(sign));
        if behind {
            return Err(PushFailure::Behind);
        }
        let rejected: Vec<&str> = stdout
            .lines()
            .filter(|line| line.starts_with("!\t"))
            .collect();
        let detail = match (rejected.is_empty(), stderr.is_empty()) {
            (true, true) => stdout.trim().to_owned(),
            (true, false) => stderr,
            (false, true) => rejected.join("\n"),
            (false, false) => format!("{stderr}\n{}", rejected.join("\n")),
        };
        return Err(PushFailure::Other(detail));
    }
    if let Some(expected) = expected {
        let destination = stdout
            .lines()
            .find_map(|line| line.strip_prefix("To "))
            .map(str::trim);
        let matches = destination
            .and_then(hoshi_forge::parse_remote)
            .is_some_and(|actual| pull_request_link::same_repository(&actual, expected));
        if !matches {
            return Err(PushFailure::WrongDestination);
        }
    }
    let updated = stdout.lines().any(|line| {
        matches!(
            line.as_bytes().get(..2),
            Some([b' ' | b'+' | b'*' | b'-', b'\t'])
        )
    });
    Ok(updated)
}

/// Brings in the upstream's commits when that needs no merge.
pub fn pull(dir: &str) -> Result<(), String> {
    git::slow_stdout(dir, &["pull", "--ff-only"]).map(|_| ())
}

/// What a pull request from HEAD into `base` holds: its commits, a stat and the patch.
pub struct Range {
    pub commits: String,
    pub stat: String,
    pub patch: String,
}

pub fn range(dir: &str, base: &str) -> Result<Range, String> {
    let commits = git::stdout(dir, &["log", "--oneline", &format!("{base}..HEAD")])?;
    let diff = format!("{base}...HEAD");
    let stat = git::stdout(dir, &["diff", "--no-color", "--stat", &diff])?;
    let patch = git::stdout(dir, &["diff", "--no-color", "--no-ext-diff", &diff])?;
    Ok(Range {
        commits,
        stat,
        patch,
    })
}

/// The repository's pull request template, when it has one.
pub fn template(dir: &str) -> Option<String> {
    TEMPLATES
        .iter()
        .find_map(|path| std::fs::read_to_string(Path::new(dir).join(path)).ok())
        .filter(|text| !text.trim().is_empty())
}

/// The subject and body of a message the user wrote: its first line, then the rest.
pub fn split_message(message: &str) -> Option<(String, String)> {
    let message = message.trim();
    let (subject, body) = message.split_once('\n').unwrap_or((message, ""));
    let subject = subject.trim();
    (!subject.is_empty()).then(|| (subject.to_owned(), body.trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_tells_the_forge_origin_is_on() {
        let repo = git::tests::temp_repository("forge");
        let dir = repo.to_string_lossy().into_owned();
        let forge = |url: Option<&str>| {
            let _ = git::stdout(&dir, &["remote", "remove", "origin"]);
            if let Some(url) = url {
                git::stdout(&dir, &["remote", "add", "origin", url]).unwrap();
            }
            let status = status(&dir).unwrap();
            (status.has_remote, status.forge)
        };

        assert_eq!(forge(None), (false, None));
        assert_eq!(
            forge(Some("git@github.com:acme/shop.git")),
            (true, Some(hoshi_core::ForgeKind::Github))
        );
        assert_eq!(
            forge(Some("https://bitbucket.org/acme/shop.git")),
            (true, Some(hoshi_core::ForgeKind::Bitbucket))
        );
        assert_eq!(
            forge(Some("https://git.example.com/acme/shop.git")),
            (true, None)
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn reads_the_branch_its_counts_and_whether_anything_changed() {
        let clean = "# branch.oid abc\0# branch.head feat/x\0# branch.upstream origin/feat/x\0# branch.ab +2 -1\0";
        let dirty = "# branch.oid abc\0# branch.head (detached)\0? new.txt\0";

        let clean = parse_status(clean);
        let dirty = parse_status(dirty);

        assert_eq!(clean.branch.as_deref(), Some("feat/x"));
        assert!(clean.has_upstream && !clean.has_changes);
        assert_eq!((clean.ahead, clean.behind), (2, 1));
        assert_eq!(dirty.branch, None);
        assert!(dirty.has_changes && !dirty.has_upstream);
    }

    #[test]
    fn a_message_splits_into_its_subject_and_body() {
        assert_eq!(
            split_message("  fix: stop the loop\n\n- keep the token\n"),
            Some(("fix: stop the loop".into(), "- keep the token".into()))
        );
        assert_eq!(
            split_message("feat: export"),
            Some(("feat: export".into(), String::new()))
        );
        assert_eq!(split_message("  \n"), None);
    }

    #[test]
    fn a_preview_leaves_the_index_alone_and_a_commit_then_a_push_reach_origin() {
        let origin = git::tests::temp_repository("sc-origin");
        let origin_dir = origin.to_string_lossy().into_owned();
        git::stdout(
            &origin_dir,
            &["config", "receive.denyCurrentBranch", "ignore"],
        )
        .unwrap();
        let repo = origin.with_extension("clone");
        let _ = std::fs::remove_dir_all(&repo);
        git::clone(&origin_dir, &repo).unwrap();
        let dir = repo.to_string_lossy().into_owned();
        for (key, value) in [("user.email", "hoshi@example.com"), ("user.name", "hoshi")] {
            git::stdout(&dir, &["config", key, value]).unwrap();
        }
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join("b.txt"), "two\n").unwrap();

        let staged = preview(&dir, Some(&["a.txt".to_owned()])).unwrap();
        assert!(staged.files.contains("a.txt") && !staged.files.contains("b.txt"));
        assert!(staged.patch.contains("+one"));
        let index = git::stdout(&dir, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(index.trim().is_empty());
        let before = status(&dir).unwrap();
        assert!(before.has_changes && before.has_remote && !before.has_upstream);

        let hash = commit(&dir, Some(&["a.txt".to_owned()]), "feat: add a", "- one")
            .unwrap()
            .unwrap();
        assert!(!hash.is_empty());
        assert!(
            commit(&dir, Some(&["a.txt".to_owned()]), "again", "")
                .unwrap()
                .is_none()
        );
        assert_eq!(push(&dir, "feature"), Ok(true));
        assert_eq!(push(&dir, "feature"), Ok(false));

        let after = status(&dir).unwrap();
        assert!(after.has_upstream && after.has_changes);
        assert_eq!(
            (after.ahead, after.behind, after.ahead_of_default),
            (0, 0, 1)
        );
        assert_eq!(after.default_branch.as_deref(), Some("main"));
        let (base, reference) = base_branch(&dir, "feature").unwrap();
        assert_eq!((base.as_str(), reference.as_str()), ("main", "origin/main"));
        let range = range(&dir, &reference).unwrap();
        assert!(range.commits.contains("feat: add a"));
        assert!(range.patch.contains("+one"));
        assert_eq!(recent_subjects(&dir)[0], "feat: add a");

        let other = origin.with_extension("other");
        let _ = std::fs::remove_dir_all(&other);
        git::clone(&origin_dir, &other).unwrap();
        let other_dir = other.to_string_lossy().into_owned();
        for (key, value) in [("user.email", "hoshi@example.com"), ("user.name", "hoshi")] {
            git::stdout(&other_dir, &["config", key, value]).unwrap();
        }
        git::stdout(&other_dir, &["checkout", "feature"]).unwrap();
        std::fs::write(other.join("a.txt"), "remote\n").unwrap();
        commit(&other_dir, Some(&["a.txt".to_owned()]), "feat: remote", "").unwrap();
        assert_eq!(push(&other_dir, "feature"), Ok(true));
        assert_eq!(push(&dir, "feature"), Err(PushFailure::Behind));

        for dir in [other, repo, origin] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn tracking_follows_the_pushed_commit_and_keeps_an_upstream_whole() {
        let repo = git::tests::temp_repository("sc-tracking");
        let dir = repo.to_string_lossy().into_owned();
        let config = |key: &str| git::branch_config(&dir, "feature", key);
        let origin_tip = || {
            git::stdout(&dir, &["rev-parse", "refs/remotes/origin/feature"])
                .unwrap()
                .trim()
                .to_owned()
        };
        git::stdout(&dir, &["switch", "-c", "feature"]).unwrap();
        let tip = git::branch_tip(&dir, "feature").unwrap();
        let after = |tracked: Option<&str>| Pushed {
            tip: tip.clone(),
            updated: true,
            tracked: tracked.map(str::to_owned),
        };
        git::stdout(&dir, &["commit", "--allow-empty", "-m", "later"]).unwrap();
        git::set_branch_config(&dir, "feature", "remote", "fork").unwrap();
        git::set_branch_config(&dir, "feature", "merge", "refs/heads/other").unwrap();

        record_origin_tracking(&dir, "feature", &after(None), false);
        assert_eq!(origin_tip(), tip);
        assert_eq!(config("remote").as_deref(), Some("fork"));
        assert_eq!(config("merge").as_deref(), Some("refs/heads/other"));

        let merge = "branch.feature.merge";
        git::stdout(&dir, &["config", "--add", merge, "refs/heads/more"]).unwrap();
        record_origin_tracking(&dir, "feature", &after(Some(&tip)), true);
        assert_eq!(config("remote").as_deref(), Some("fork"));

        git::stdout(&dir, &["config", "--unset-all", merge]).unwrap();
        record_origin_tracking(&dir, "feature", &after(Some(&tip)), true);
        assert_eq!(config("remote").as_deref(), Some("origin"));
        assert_eq!(config("merge").as_deref(), Some("refs/heads/feature"));

        let fetched = git::branch_tip(&dir, "feature").unwrap();
        git::stdout(&dir, &["update-ref", &tracking_ref("feature"), &fetched]).unwrap();
        for before in [None, Some(tip.as_str())] {
            record_origin_tracking(&dir, "feature", &after(before), true);
            assert_eq!(origin_tip(), fetched);
        }

        git::stdout(&dir, &["update-ref", "-d", &tracking_ref("feature")]).unwrap();
        git::set_branch_config(&dir, "feature", "remote", "fork").unwrap();
        record_origin_tracking(&dir, "feature", &after(Some(&tip)), true);
        assert_eq!(config("remote").as_deref(), Some("fork"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_push_by_alias_leaves_what_a_fetch_recorded_and_shows_no_setting() {
        let repo = git::tests::temp_repository("sc-alias-push");
        let dir = repo.to_string_lossy().into_owned();
        let run = |args: &[&str]| git::stdout(&dir, args).unwrap().trim().to_owned();
        let origin = repo.with_extension("origin");
        let _ = std::fs::remove_dir_all(&origin);
        let target = origin.to_string_lossy().replace('\\', "/");
        run(&["init", "--bare", &target]);
        run(&["push", &target, "main"]);
        let ssh = format!("sh -c 'exec git-receive-pack \"{target}\"' _");
        run(&["config", "core.sshCommand", &ssh]);
        let url = "ssh://git@bitbucket.org/acme/shop.git";
        run(&["remote", "add", "origin", url]);
        let secret = "https://dev:secret@lfs.example.com/shop";
        run(&["config", "remote.origin.lfsurl", secret]);
        let (tip, fetched) = {
            let tip = run(&["rev-parse", "main"]);
            let fetched = run(&["commit-tree", "-p", &tip, "-m", "fetched", "main^{tree}"]);
            (tip, fetched)
        };
        let hooks = repo.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-push");
        let script = format!(
            "#!/bin/sh\ngit update-ref refs/remotes/origin/main {fetched}\necho \"$GIT_CONFIG_PARAMETERS\" > .git/arguments\ngit config \"remote.$1.lfsurl\" > .git/lfsurl\nexit 0\n"
        );
        std::fs::write(&hook, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let expected = hoshi_forge::parse_remote(url).unwrap();

        for settings in [true, false] {
            if !settings {
                run(&["config", "--unset", "remote.origin.lfsurl"]);
            }
            run(&["update-ref", "refs/remotes/origin/main", &tip]);
            let push_target = verified_push_target(&dir, &expected).unwrap();
            let pushed = push_to(&dir, &push_target, &expected, "main").unwrap();
            assert!(!pushed.updated);
            record_origin_tracking(&dir, "main", &pushed, false);
            assert_eq!(run(&["rev-parse", "refs/remotes/origin/main"]), fetched);
            let written = |name: &str| std::fs::read_to_string(repo.join(".git").join(name));
            assert!(!written("arguments").unwrap().contains("secret"));
            assert_eq!(written("lfsurl").unwrap().contains(secret), settings);
        }
        for dir in [repo, origin] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn porcelain_push_error_preserves_stdout_rejection_reason() {
        let stdout = b"To https://example.com/acme/shop.git\n!\trefs/heads/feat:refs/heads/feat\t[remote rejected] (pre-receive hook declined)\nDone\n";
        let stderr = b"error: failed to push some refs to 'https://example.com/acme/shop.git'\n";
        let Err(PushFailure::Other(detail)) = parse_push_output(false, stdout, stderr, None) else {
            panic!("expected PushFailure::Other");
        };
        assert!(detail.contains("pre-receive hook declined"), "{detail}");
        assert!(detail.contains("failed to push some refs"), "{detail}");
    }
}
