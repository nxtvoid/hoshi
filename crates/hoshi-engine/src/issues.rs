//! The issues threads work on, read from the tracker the user connected.

use crate::{Engine, Notification, State, forge_error, internal, lock, secrets};
use hoshi_core::{
    CommandError, Issue, IssueAction, IssueAttachment, IssueDetail, IssuePerson, IssueWatch,
    TrackerAccount, issue_key_in,
};
use hoshi_forge::{
    ForgeError, IssueTracker, Jira, JiraCredentials, parse_issue_url, place_pictures,
};
use secrets::SecretKey;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const FRESH_FOR: Duration = Duration::from_secs(60);
const KEPT_ISSUES: usize = 200;
const SHOWN_PICTURE_BYTES: u64 = 10 * 1024 * 1024;
const FILES_KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
const FILE_NAME_CHARS: usize = 80;

/// The user's Jira account, through the API token kept in the system's credential store.
pub fn default_issue_tracker() -> Arc<dyn IssueTracker> {
    Arc::new(Jira::new(|| {
        JiraCredentials::decode(&secrets::read(SecretKey::Jira)?)
    }))
}

/// When the icons that couldn't be brought were last asked for, by where they go.
type Missed = Mutex<HashMap<PathBuf, Instant>>;

pub(crate) struct Issues {
    pub tracker: Option<Arc<dyn IssueTracker>>,
    /// The site and key of the issue each thread was started on or told about, by thread id.
    pub links: HashMap<String, (String, String)>,
    /// The issue each thread's agent waits for comments on, by thread id.
    pub watches: HashMap<String, IssueWatch>,
    /// The site and key of those an agent deleted, which branches can still name.
    deleted: HashSet<(String, String)>,
    /// When each watched issue is next read, by thread id; at once without it.
    pub next_reads: HashMap<String, Instant>,
    /// As last read, by key.
    read: HashMap<String, (Instant, IssueDetail)>,
    /// Counts the changes of account, so an answer for the previous one is let go.
    pub(crate) account: u64,
    /// Counts the changes made from here, so a read they overtook is made again.
    changes: u64,
    files: PathBuf,
    /// Held while the account changes, so the one stored last is the one that stays.
    changing: Arc<Mutex<()>>,
    /// Held while a picture downloads, so two reads of an issue don't both bring it.
    bringing: Arc<Mutex<()>>,
    missed: Arc<Missed>,
}

impl Issues {
    pub fn new(
        links: HashMap<String, (String, String)>,
        watches: HashMap<String, IssueWatch>,
        deleted: HashSet<(String, String)>,
        files: PathBuf,
    ) -> Self {
        Self {
            tracker: None,
            links,
            watches,
            next_reads: HashMap::new(),
            deleted,
            read: HashMap::new(),
            account: 0,
            changes: 0,
            files,
            changing: Arc::default(),
            bringing: Arc::default(),
            missed: Arc::default(),
        }
    }

    pub fn account(&self) -> Option<TrackerAccount> {
        self.tracker.as_ref()?.account()
    }

    /// The issue the thread was linked to, while its site is the one connected.
    fn linked(&self, thread_id: &str) -> Option<&str> {
        let (site, key) = self.links.get(thread_id)?;
        (self.account()?.site == *site).then_some(key.as_str())
    }

    fn keep(&mut self, detail: IssueDetail) {
        if self.read.len() >= KEPT_ISSUES {
            self.read.retain(|_, (at, _)| at.elapsed() < FRESH_FOR);
        }
        self.read
            .insert(detail.issue.key.clone(), (Instant::now(), detail));
    }
}

/// The site an issue is on, which gives the ids of what it has their meaning.
pub(crate) fn site_of(issue: &Issue) -> &str {
    issue
        .url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default()
}

/// Where an attachment of an issue on `site` goes, whether it is there yet or not.
pub(crate) fn file_of(folder: &Path, site: &str, attachment: &IssueAttachment) -> PathBuf {
    let plain = |text: &str| -> Vec<char> {
        text.chars()
            .map(|c| match c {
                c if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') => c,
                _ => '-',
            })
            .collect()
    };
    let site: String = plain(site).into_iter().collect();
    let id: String = plain(&attachment.id).into_iter().collect();
    let name = plain(&attachment.name);
    // The end has the extension.
    let name: String = name[name.len().saturating_sub(FILE_NAME_CHARS)..]
        .iter()
        .collect();
    folder.join(format!("{site}-{id}-{}", name.trim_end_matches('.')))
}

fn is_picture(attachment: &IssueAttachment) -> bool {
    matches!(
        attachment.mime_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp"
    )
}

/// Drops the files [`bring`] wasn't asked for in a month.
pub(crate) fn sweep(folder: &Path) {
    let old = |entry: &std::fs::DirEntry| {
        entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > FILES_KEPT_FOR)
            })
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten().filter(old) {
        let _ = std::fs::remove_file(entry.path());
    }
}

/// The attachment's file, brought here unless it already is, and kept for another month.
pub(crate) fn bring(
    tracker: &dyn IssueTracker,
    folder: &Path,
    site: &str,
    attachment: &IssueAttachment,
    limit: u64,
) -> Result<PathBuf, ForgeError> {
    let path = file_of(folder, site, attachment);
    bring_to(path, folder, || tracker.attachment(&attachment.id, limit))
}

fn bring_to(
    path: PathBuf,
    folder: &Path,
    read: impl FnOnce() -> Result<Vec<u8>, ForgeError>,
) -> Result<PathBuf, ForgeError> {
    if path.is_file() {
        let _ = std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()));
        return Ok(path);
    }
    let bytes = read()?;
    let failed = |error: std::io::Error| ForgeError::Unexpected(error.to_string());
    std::fs::create_dir_all(folder).map_err(failed)?;
    let partial = folder.join(format!("{}.part", crate::delegation::new_id()));
    std::fs::write(&partial, bytes).map_err(failed)?;
    std::fs::rename(&partial, &path)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })
        .map_err(failed)?;
    Ok(path)
}

/// Where the picture of a kind of issue goes. Its id is only known to its site.
fn icon_file(folder: &Path, site: &str, id: &str) -> PathBuf {
    let plain = |text: &str| text.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "-");
    folder.join(format!("kind-{}-{}", plain(site), plain(id)))
}

fn missed_lately(missed: &Missed, path: &Path) -> bool {
    crate::hold(missed)
        .get(path)
        .is_some_and(|at| at.elapsed() < RETRY_AFTER)
}

/// Brings the pictures of the kinds of `issues` that aren't here yet; without one, an issue
/// shows no picture. One that failed isn't asked for again in a while.
fn bring_icons<'a>(
    tracker: &dyn IssueTracker,
    folder: &Path,
    missed: &Missed,
    issues: impl IntoIterator<Item = &'a Issue>,
) {
    let Some(site) = tracker.account().map(|account| account.site) else {
        return;
    };
    let ids: HashSet<&str> = issues
        .into_iter()
        .filter_map(|issue| issue.kind_icon.as_deref())
        .collect();
    thread::scope(|scope| {
        for id in ids {
            let path = icon_file(folder, &site, id);
            if missed_lately(missed, &path) {
                continue;
            }
            scope.spawn(move || {
                if let Err(error) = bring_to(path.clone(), folder, || tracker.kind_icon(id)) {
                    crate::hold(missed).insert(path, Instant::now());
                    eprintln!("hoshi: didn't bring the icon of a kind of issue: {error:?}");
                }
            });
        }
    });
}

/// `issue` with the picture of its kind at its file, or without one until it is there.
fn with_icon(mut issue: Issue, folder: &Path) -> Issue {
    let icon = issue.kind_icon.take();
    issue.kind_icon = icon
        .map(|id| icon_file(folder, site_of(&issue), &id))
        .filter(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned());
    issue
}

/// The path as a markdown link takes it.
fn link_to(path: &Path) -> String {
    let path = path.to_string_lossy();
    let mut link = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'\\' if cfg!(windows) => link.push('/'),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b':' | b'-' | b'_' | b'.' => {
                link.push(char::from(byte))
            }
            byte => link.push_str(&format!("%{byte:02X}")),
        }
    }
    link
}

/// `detail` with its pictures pointing at the files brought so far.
pub(crate) fn placed(mut detail: IssueDetail, folder: &Path) -> IssueDetail {
    let site = site_of(&detail.issue).to_owned();
    let at = |attachment: &IssueAttachment| {
        let path = Some(file_of(folder, &site, attachment))
            .filter(|path| is_picture(attachment) && path.is_file())?;
        Some(link_to(&path))
    };
    detail.description = place_pictures(&detail.description, &detail.attachments, at);
    for comment in &mut detail.comments {
        comment.body = place_pictures(&comment.body, &detail.attachments, at);
    }
    detail.issue = with_icon(detail.issue, folder);
    detail
}

/// An issue, and which of the accounts connected since hoshi started read it.
pub(crate) struct Read {
    pub detail: IssueDetail,
    account: u64,
}

/// Reads an issue, or gives it as last read when that is recent and `fresh` isn't asked.
pub(crate) fn read(shared: &Mutex<State>, key: &str, fresh: bool) -> Result<Read, ForgeError> {
    loop {
        let (tracker, asked_at) = {
            let state = lock(shared);
            if !fresh
                && let Some((at, detail)) = state.issues.read.get(key)
                && at.elapsed() < FRESH_FOR
            {
                return Ok(Read {
                    detail: detail.clone(),
                    account: state.issues.account,
                });
            }
            let issues = &state.issues;
            (state.issue_tracker()?, (issues.account, issues.changes))
        };
        let detail = tracker.issue(key)?;
        let mut state = lock(shared);
        if (state.issues.account, state.issues.changes) == asked_at {
            state.issues.keep(detail.clone());
            return Ok(Read {
                detail,
                account: asked_at.0,
            });
        }
    }
}

/// Tells the UI what an issue is now, and again once its pictures are here. Nothing is told
/// of what an account that is gone read.
pub(crate) fn show(weak: &Weak<Mutex<State>>, read: Read) -> IssueDetail {
    let Read { detail, account } = read;
    let Some(shared) = weak.upgrade() else {
        return detail;
    };
    let (folder, tracker, bringing, missed) = {
        let state = lock(&shared);
        (
            state.issues.files.clone(),
            // Another account's would bring other files under the same ids.
            state
                .issues
                .tracker
                .clone()
                .filter(|_| state.issues.account == account),
            state.issues.bringing.clone(),
            state.issues.missed.clone(),
        )
    };
    let pictures: Vec<IssueAttachment> = detail
        .attachments
        .iter()
        .filter(|each| is_picture(each) && each.bytes <= SHOWN_PICTURE_BYTES)
        .cloned()
        .collect();
    let shown = placed(detail.clone(), &folder);
    let site = site_of(&detail.issue).to_owned();
    let missing = pictures
        .iter()
        .any(|each| !file_of(&folder, &site, each).is_file())
        || shown.issue.kind_icon.is_none() && detail.issue.kind_icon.is_some();
    {
        let state = lock(&shared);
        if state.issues.account != account {
            return shown;
        }
        (state.notify)(Notification::Issue {
            account,
            detail: Box::new(shown.clone()),
        });
    }
    if let Some(tracker) = tracker.filter(|_| missing) {
        let weak = weak.clone();
        thread::spawn(move || {
            bring_icons(&*tracker, &folder, &missed, [&detail.issue]);
            for attachment in &pictures {
                let _one = crate::hold(&bringing);
                let path = file_of(&folder, &site, attachment);
                if missed_lately(&missed, &path) {
                    continue;
                }
                let brought = bring(&*tracker, &folder, &site, attachment, SHOWN_PICTURE_BYTES);
                if let Err(error) = brought {
                    crate::hold(&missed).insert(path, Instant::now());
                    eprintln!("hoshi: didn't bring an issue's picture: {error:?}");
                }
            }
            sweep(&folder);
            let Some(shared) = weak.upgrade() else {
                return;
            };
            // The issue may have changed meanwhile, and what is told last is what shows.
            let state = lock(&shared);
            if state.issues.account == account {
                let latest = state.issues.read.get(&detail.issue.key);
                let latest = latest.map_or(detail, |(_, latest)| latest.clone());
                (state.notify)(Notification::Issue {
                    account,
                    detail: Box::new(placed(latest, &folder)),
                });
            }
        });
    }
    shown
}

/// Changes an issue and reads it again, unless the account is no longer the one of number
/// `asked_under`; `None` when the change was made and that read failed,
/// as making it again would say everything twice.
pub(crate) fn act(
    shared: &Mutex<State>,
    key: &str,
    action: &IssueAction,
    asked_under: Option<u64>,
) -> Result<Option<Read>, ForgeError> {
    let tracker = {
        let state = lock(shared);
        if asked_under.is_some_and(|account| account != state.issues.account) {
            return Err(ForgeError::Conflict(
                "the Jira account changed meanwhile".into(),
            ));
        }
        state.issue_tracker()?
    };
    let done = tracker.act(key, action);
    {
        let issues = &mut lock(shared).issues;
        issues.changes += 1;
        issues.read.remove(key);
    }
    done?;
    Ok(read(shared, key, true)
        .inspect_err(|error| eprintln!("hoshi: didn't read {key} after changing it: {error:?}"))
        .ok())
}

/// The issue a thread works on: the one it was started on or told about, else the one its
/// branch names, else the one its pull request's title does.
pub(crate) fn of_thread(
    shared: &Mutex<State>,
    thread_id: &str,
) -> Result<Option<String>, ForgeError> {
    let (tracker, names) = {
        let state = lock(shared);
        if state.issues.account().is_none() {
            return Ok(None);
        }
        // One linked on another site has a branch named after that site's issue.
        if state.issues.links.contains_key(thread_id) {
            return Ok(state.issues.linked(thread_id).map(str::to_owned));
        }
        let branch = state
            .model
            .thread(thread_id)
            .and_then(|thread| thread.branch.clone());
        let title = state
            .pull_requests
            .get(thread_id)
            .map(|pull_request| pull_request.title.clone());
        (state.issue_tracker()?, [branch, title])
    };
    // Most branches name no issue, and then the tracker needn't be asked.
    let numbered = |name: &&String| {
        name.as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'-' && pair[1].is_ascii_digit())
    };
    let names: Vec<&String> = names.iter().flatten().filter(numbered).collect();
    if names.is_empty() {
        return Ok(None);
    }
    let projects = tracker.projects()?;
    let Some(site) = tracker.account().map(|account| account.site) else {
        return Ok(None);
    };
    let state = lock(shared);
    Ok(names
        .into_iter()
        .filter_map(|name| issue_key_in(name, &projects))
        .find(|key| !state.issues.deleted.contains(&(site.clone(), key.clone()))))
}

impl State {
    /// Lets go of what threads had of an issue that is no more.
    pub(crate) fn forget_issue(&mut self, site: &str, key: &str) {
        self.issues.read.remove(key);
        self.issues.changes += 1;
        self.issues
            .deleted
            .insert((site.to_owned(), key.to_owned()));
        if let Err(error) = self.store.save_deleted_issue(site, key) {
            eprintln!("hoshi: failed to keep that an issue was deleted: {error}");
        }
        let linked: Vec<String> = self
            .issues
            .links
            .iter()
            .filter(|(_, (on, linked))| on == site && linked == key)
            .map(|(thread_id, _)| thread_id.clone())
            .collect();
        for thread_id in linked {
            if let Err(error) = self.link_issue(&thread_id, None) {
                eprintln!("hoshi: kept a deleted issue on its thread: {error:?}");
            }
        }
        let projects: Vec<String> = key
            .rsplit_once('-')
            .map(|(project, _)| project.to_owned())
            .into_iter()
            .collect();
        let names_it = |name: &str| issue_key_in(name, &projects).as_deref() == Some(key);
        for thread in self.model.threads() {
            let title = self.pull_requests.get(&thread.id).map(|each| &each.title);
            let mut names = thread.branch.iter().chain(title);
            if names.any(|name| names_it(name)) {
                (self.notify)(Notification::ThreadIssue(thread.id.clone()));
            }
        }
    }

    pub(crate) fn issue_tracker(&self) -> Result<Arc<dyn IssueTracker>, ForgeError> {
        self.issues.tracker.clone().ok_or(ForgeError::Unauthorized)
    }

    pub(crate) fn issue_files(&self) -> PathBuf {
        self.issues.files.clone()
    }

    pub(crate) fn link_issue(
        &mut self,
        thread_id: &str,
        key: Option<&str>,
    ) -> Result<(), CommandError> {
        if self.model.thread(thread_id).is_none() {
            return Err(CommandError::ThreadNotFound {
                thread_id: thread_id.to_owned(),
            });
        }
        let site = self.issues.account().map(|account| account.site);
        let issue = match key {
            Some(key) => Some((site.ok_or(CommandError::ForgeUnavailable)?, key.to_owned())),
            None => None,
        };
        self.store
            .link_issue(
                thread_id,
                issue
                    .as_ref()
                    .map(|(site, key)| (site.as_str(), key.as_str())),
            )
            .map_err(internal)?;
        match issue {
            Some(issue) => self.issues.links.insert(thread_id.into(), issue),
            None => self.issues.links.remove(thread_id),
        };
        (self.notify)(Notification::ThreadIssue(thread_id.to_owned()));
        Ok(())
    }

    /// Takes the issue whose page a message links to as its thread's, when it has none.
    pub(crate) fn link_issue_named_in(&self, thread_id: &str, text: &str) {
        let Some((host, key)) = text
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | '"'))
            .find_map(parse_issue_url)
        else {
            return;
        };
        let connected = move |state: &State| {
            let account = state.issues.account();
            account.is_some_and(|account| account.site == host)
        };
        if self.issues.linked(thread_id).is_some() || !connected(self) {
            return;
        }
        let weak = self.this.clone();
        let thread_id = thread_id.to_owned();
        thread::spawn(move || {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            if of_thread(&shared, &thread_id) != Ok(None) {
                return;
            }
            // Another message, or another account, may have been first.
            let mut state = lock(&shared);
            if state.issues.linked(&thread_id).is_none()
                && connected(&state)
                && let Err(error) = state.link_issue(&thread_id, Some(&key))
            {
                eprintln!("hoshi: didn't link {key} to its thread: {error:?}");
            }
        });
    }
}

impl Engine {
    pub fn set_issue_tracker(&self, tracker: Arc<dyn IssueTracker>) {
        lock(&self.state).issues.tracker = Some(tracker);
    }

    /// The account issues are read with, `None` when none is connected, and its number: each
    /// one connected since hoshi started has a higher one.
    pub fn issue_account(&self) -> (u64, Option<TrackerAccount>) {
        let (number, tracker) = {
            let issues = &lock(&self.state).issues;
            (issues.account, issues.tracker.clone())
        };
        (number, tracker.and_then(|tracker| tracker.account()))
    }

    /// Checks the token with the site, then keeps it in the system's credential store.
    pub fn connect_jira(
        &self,
        site: &str,
        email: &str,
        token: &str,
    ) -> Result<TrackerAccount, CommandError> {
        let credentials =
            JiraCredentials::new(site, email, token).ok_or(CommandError::ForgeUnavailable)?;
        let credentials = Jira::connect(credentials).map_err(forge_error)?;
        secrets::write(SecretKey::Jira, &credentials.encode())
            .map_err(|detail| CommandError::Internal { detail })?;
        self.issue_account_changed();
        Ok(credentials.account())
    }

    pub fn disconnect_jira(&self) -> Result<(), CommandError> {
        secrets::delete(SecretKey::Jira).map_err(|detail| CommandError::Internal { detail })?;
        self.issue_account_changed();
        Ok(())
    }

    pub(crate) fn issue_account_changed(&self) {
        let changing = lock(&self.state).issues.changing.clone();
        let _one = crate::hold(&changing);
        let tracker = lock(&self.state).issues.tracker.clone();
        let tracker = tracker.map(|tracker| tracker.renewed());
        // The credential store can be slow, and the state is asked for the account while held.
        if let Some(tracker) = &tracker {
            tracker.account();
        }
        let mut state = lock(&self.state);
        state.issues.tracker = tracker;
        state.issues.account += 1;
        state.issues.read.clear();
        state.issues.next_reads.clear();
        crate::hold(&state.issues.missed).clear();
        (state.notify)(Notification::IssueAccount);
    }

    /// The key of the issue a thread works on. Can ask the tracker.
    pub fn thread_issue(&self, thread_id: &str) -> Result<Option<String>, CommandError> {
        of_thread(&self.state, thread_id).map_err(forge_error)
    }

    /// Asks the tracker unless the issue was read in the last minute. Its pictures arrive
    /// later, as a [`Notification::Issue`].
    pub fn issue(&self, key: &str, fresh: bool) -> Result<IssueDetail, CommandError> {
        read(&self.state, key, fresh)
            .map(|read| show(&Arc::downgrade(&self.state), read))
            .map_err(forge_error)
    }

    /// Where an attachment of an issue is kept once brought.
    pub fn issue_file(&self, issue: &Issue, attachment: &IssueAttachment) -> PathBuf {
        let folder = lock(&self.state).issue_files();
        file_of(&folder, site_of(issue), attachment)
    }

    /// Changes an issue and gives it as it is after; `None` when the tracker took the change
    /// but couldn't be read again.
    pub fn act_on_issue(
        &self,
        key: &str,
        action: &IssueAction,
    ) -> Result<Option<IssueDetail>, CommandError> {
        act(&self.state, key, action, None)
            .map(|read| read.map(|read| show(&Arc::downgrade(&self.state), read)))
            .map_err(forge_error)
    }

    pub fn issue_people(&self, key: &str, query: &str) -> Result<Vec<IssuePerson>, CommandError> {
        let tracker = lock(&self.state).issue_tracker().map_err(forge_error)?;
        tracker.people(key, query).map_err(forge_error)
    }

    pub fn search_issues(&self, query: &str) -> Result<Vec<Issue>, CommandError> {
        let tracker = lock(&self.state).issue_tracker().map_err(forge_error)?;
        let (folder, missed) = {
            let state = lock(&self.state);
            (state.issue_files(), state.issues.missed.clone())
        };
        let found = tracker.search(query).map_err(forge_error)?;
        bring_icons(&*tracker, &folder, &missed, &found);
        Ok(found
            .into_iter()
            .map(|issue| with_icon(issue, &folder))
            .collect())
    }

    /// The project's thread already on an issue, linked to it or on a branch named after it.
    pub fn thread_on_issue(&self, project_id: &str, key: &str) -> Option<String> {
        let project = [key.split_once('-')?.0.to_owned()];
        let state = lock(&self.state);
        state
            .model
            .threads()
            .find(|thread| {
                thread.project_id.as_deref() == Some(project_id)
                    && !thread.archived
                    && thread.parent_thread_id.is_none()
                    && match state.issues.links.contains_key(&thread.id) {
                        true => state.issues.linked(&thread.id) == Some(key),
                        false => thread
                            .branch
                            .as_deref()
                            .and_then(|branch| issue_key_in(branch, &project))
                            .is_some_and(|named| named == key),
                    }
            })
            .map(|thread| thread.id.clone())
    }

    pub fn link_issue(&self, thread_id: &str, key: Option<&str>) -> Result<(), CommandError> {
        lock(&self.state).link_issue(thread_id, key)
    }
}
