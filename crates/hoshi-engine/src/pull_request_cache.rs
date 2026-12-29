//! What the side panel last read of each thread's pull request. It answers at once with
//! what it has, and says when that is old enough to read again in the background
//! (stale-while-revalidate), so opening a pull request never waits on the network twice.

use hoshi_core::{ChecksState, PullRequest, PullRequestAction, PullRequestDetail};
use hoshi_forge::PullRequestFile;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// How long a detail read stays fresh.
const DETAIL_FRESH_FOR: Duration = Duration::from_secs(60);
/// Shorter while a check runs, so its result shows up soon.
const DETAIL_FRESH_FOR_PENDING_CHECKS: Duration = Duration::from_secs(15);

/// Which read of a pull request a cached value belongs to: its number, and the
/// `updated_at` the background sync last saw. Any change to it makes the value stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub number: u32,
    pub updated_at: String,
    /// The overall state of the checks, which changes without `updated_at`. Only a detail has
    /// it: the files don't depend on it.
    pub checks: Option<ChecksState>,
}

impl Version {
    pub fn of_files(pull_request: &PullRequest) -> Self {
        Self {
            number: pull_request.number,
            updated_at: pull_request.updated_at.clone(),
            checks: None,
        }
    }

    pub fn of_detail(pull_request: &PullRequest) -> Self {
        Self {
            checks: pull_request.checks,
            ..Self::of_files(pull_request)
        }
    }
}

struct Entry<T> {
    version: Version,
    /// `None` when loaded from disk: shown at once, but read again.
    read_at: Option<Instant>,
    value: T,
}

/// Values by thread, plus the threads being read now so a read is never started twice.
struct Cache<T> {
    entries: HashMap<String, Entry<T>>,
    reading: HashSet<String>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            reading: HashSet::new(),
        }
    }
}

impl<T> Cache<T> {
    /// The cached value for this pull request (`None` if there is none or it belongs to
    /// another pull request), and whether to read it again.
    fn get(
        &self,
        thread_id: &str,
        version: &Version,
        fresh_for: impl Fn(&T) -> Duration,
        now: Instant,
    ) -> (Option<&T>, bool) {
        let Some(entry) = self
            .entries
            .get(thread_id)
            .filter(|entry| entry.version.number == version.number)
        else {
            return (None, true);
        };
        let fresh = entry.version == *version
            && entry
                .read_at
                .is_some_and(|read_at| now.duration_since(read_at) < fresh_for(&entry.value));
        (Some(&entry.value), !fresh)
    }

    /// Marks the thread as being read. `false` when a read is already on its way.
    fn start_reading(&mut self, thread_id: &str) -> bool {
        self.reading.insert(thread_id.to_owned())
    }

    fn finish_reading(&mut self, thread_id: &str, read: Option<(Version, T)>, now: Instant) {
        self.reading.remove(thread_id);
        if let Some((version, value)) = read {
            let entry = Entry {
                version,
                read_at: Some(now),
                value,
            };
            self.entries.insert(thread_id.to_owned(), entry);
        }
    }

    /// Keeps the value to show, but makes the next request read it again.
    fn invalidate(&mut self, thread_id: &str) {
        if let Some(entry) = self.entries.get_mut(thread_id) {
            entry.read_at = None;
        }
    }

    fn forget(&mut self, thread_id: &str) {
        self.entries.remove(thread_id);
        self.reading.remove(thread_id);
    }
}

fn detail_fresh_for(detail: &PullRequestDetail) -> Duration {
    let pending = detail
        .checks
        .iter()
        .any(|check| check.state == ChecksState::Pending);
    if pending {
        DETAIL_FRESH_FOR_PENDING_CHECKS
    } else {
        DETAIL_FRESH_FOR
    }
}

/// A change asked for from hoshi, shown on the detail until a read has it.
struct Change {
    id: u64,
    /// The pull request it was asked on, as a thread can move to another.
    number: u32,
    action: PullRequestAction,
    viewer: Option<String>,
    at: String,
    /// The generation the forge took it at; `None` while it is still asked.
    taken: Option<u64>,
}

/// The detail and the changed files of each thread's pull request. The detail shown is the
/// last read with the changes hoshi asked for since laid over it, in the order asked.
#[derive(Default)]
pub struct PullRequestCache {
    identities: HashMap<String, std::sync::Arc<()>>,
    details: Cache<PullRequestDetail>,
    files: Cache<Vec<PullRequestFile>>,
    changes: HashMap<String, Vec<Change>>,
    /// The generation each thread's detail read started at.
    read_from: HashMap<String, u64>,
    /// The threads whose detail changed elsewhere while it was being read.
    outdated: HashSet<String>,
    /// Counts the changes the forge took: a read started at it or later has them all.
    generation: u64,
    next_change: u64,
}

impl PullRequestCache {
    /// Adds details saved by an earlier run; they show at once and are read again. A
    /// detail read in this run already is kept.
    pub fn restore_details(
        &mut self,
        saved: impl IntoIterator<Item = (String, Version, PullRequestDetail)>,
    ) {
        for (thread_id, version, detail) in saved {
            self.details.entries.entry(thread_id).or_insert(Entry {
                version,
                read_at: None,
                value: detail,
            });
        }
    }

    /// The detail to show now, and whether to start reading it again.
    pub fn detail(
        &mut self,
        thread_id: &str,
        version: &Version,
        now: Instant,
    ) -> (Option<PullRequestDetail>, bool) {
        let (detail, stale) = self.details.get(thread_id, version, detail_fresh_for, now);
        let detail = detail.map(|detail| self.shown(thread_id, version.number, detail));
        let start = stale && self.details.start_reading(thread_id);
        if start {
            self.read_from.insert(thread_id.to_owned(), self.generation);
        }
        (detail, start)
    }

    /// Keeps the detail read and lets go of the changes it has: the detail to show now, and
    /// whether to read again, when the forge took a change after this read started.
    pub fn finish_detail(
        &mut self,
        thread_id: &str,
        read: Option<(Version, PullRequestDetail)>,
        now: Instant,
    ) -> (Option<PullRequestDetail>, bool) {
        let from = self.read_from.remove(thread_id).unwrap_or(self.generation);
        let outdated = self.outdated.remove(thread_id);
        let landed = read.is_some();
        self.details.finish_reading(thread_id, read, now);
        let mut again = landed && outdated;
        if landed && let Some(changes) = self.changes.get_mut(thread_id) {
            changes.retain(|change| change.taken.is_none_or(|taken| taken > from));
            again |= changes.iter().any(|change| change.taken.is_some());
        }
        if again {
            self.details.invalidate(thread_id);
            self.details.start_reading(thread_id);
            self.read_from.insert(thread_id.to_owned(), self.generation);
        }
        (self.current(thread_id), again)
    }

    /// Shows `action` on the detail while the forge is asked; the change's id and the
    /// detail to show now.
    pub fn ask(
        &mut self,
        thread_id: &str,
        number: u32,
        action: &PullRequestAction,
        viewer: Option<&str>,
        at: &str,
    ) -> (u64, Option<PullRequestDetail>) {
        self.next_change += 1;
        let id = self.next_change;
        self.changes
            .entry(thread_id.to_owned())
            .or_default()
            .push(Change {
                id,
                number,
                action: action.clone(),
                viewer: viewer.map(str::to_owned),
                at: at.to_owned(),
                taken: None,
            });
        (id, self.current(thread_id))
    }

    /// The forge took change `id`, or refused it and it no longer shows; the next read is
    /// due at once. The detail to show now.
    pub fn answer(&mut self, thread_id: &str, id: u64, taken: bool) -> Option<PullRequestDetail> {
        self.generation += 1;
        let generation = self.generation;
        if let Some(changes) = self.changes.get_mut(thread_id) {
            if taken {
                if let Some(change) = changes.iter_mut().find(|change| change.id == id) {
                    change.taken = Some(generation);
                }
            } else {
                changes.retain(|change| change.id != id);
            }
        }
        self.details.invalidate(thread_id);
        self.current(thread_id)
    }

    fn current(&self, thread_id: &str) -> Option<PullRequestDetail> {
        let entry = self.details.entries.get(thread_id)?;
        Some(self.shown(thread_id, entry.version.number, &entry.value))
    }

    fn shown(&self, thread_id: &str, number: u32, read: &PullRequestDetail) -> PullRequestDetail {
        let mut detail = read.clone();
        let changes = self.changes.get(thread_id).into_iter().flatten();
        for change in changes.filter(|change| change.number == number) {
            detail.expect(&change.action, change.viewer.as_deref(), &change.at);
        }
        detail.keep_blockers(read);
        detail
    }

    /// The files to show now, if they are current; whether to start reading them.
    pub fn files(
        &mut self,
        thread_id: &str,
        version: &Version,
        now: Instant,
    ) -> (Option<&Vec<PullRequestFile>>, bool) {
        let (files, stale) = self.files.get(thread_id, version, |_| Duration::MAX, now);
        let current = files.filter(|_| !stale);
        if current.is_some() {
            return (self.current_files(thread_id), false);
        }
        let start = self.files.start_reading(thread_id);
        (None, start)
    }

    pub fn finish_files(
        &mut self,
        thread_id: &str,
        read: Option<(Version, Vec<PullRequestFile>)>,
        now: Instant,
    ) {
        self.files.finish_reading(thread_id, read, now);
    }

    /// The files of the last read, whatever their version, to look up one patch.
    pub fn current_files(&self, thread_id: &str) -> Option<&Vec<PullRequestFile>> {
        self.files.entries.get(thread_id).map(|entry| &entry.value)
    }

    /// Makes the next look at the detail read it again, as when it changed elsewhere.
    pub fn outdate(&mut self, thread_id: &str) {
        self.details.invalidate(thread_id);
        if self.details.reading.contains(thread_id) {
            self.outdated.insert(thread_id.to_owned());
        }
    }

    pub fn identity(&mut self, id: &str) -> std::sync::Arc<()> {
        self.identities.entry(id.into()).or_default().clone()
    }

    pub fn is_current(&self, id: &str, identity: &std::sync::Arc<()>) -> bool {
        self.identities
            .get(id)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, identity))
    }

    pub fn forget(&mut self, thread_id: &str) {
        self.identities.remove(thread_id);
        self.details.forget(thread_id);
        self.files.forget(thread_id);
        self.changes.remove(thread_id);
        self.read_from.remove(thread_id);
        self.outdated.remove(thread_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoshi_core::{Mergeability, PullRequestCheck};

    fn version(number: u32, updated_at: &str) -> Version {
        Version {
            number,
            updated_at: updated_at.into(),
            checks: None,
        }
    }

    #[test]
    fn checks_that_change_make_the_detail_stale_but_not_the_files() {
        let read = |checks| PullRequest {
            forge: hoshi_core::ForgeKind::Github,
            number: 3,
            title: "Fix login".into(),
            url: "https://forge/pr/3".into(),
            author: None,
            head_branch: "fix/login".into(),
            head_sha: None,
            base_branch: "main".into(),
            state: hoshi_core::PullRequestState::Open,
            checks,
            unresolved_comments: 0,
            open_tasks: 0,
            changes_requested: false,
            turn: None,
            conflicts: false,
            additions: 1,
            deletions: 0,
            updated_at: "a".into(),
        };
        let before = read(Some(ChecksState::Passing));
        let running = read(Some(ChecksState::Pending));
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let passed = (Version::of_detail(&before), detail(false));
        cache.finish_detail("t", Some(passed), now);
        cache.finish_files("t", Some((Version::of_files(&before), Vec::new())), now);

        assert!(!cache.detail("t", &Version::of_detail(&before), now).1);
        assert!(cache.detail("t", &Version::of_detail(&running), now).1);
        assert!(!cache.files("t", &Version::of_files(&running), now).1);
    }

    #[test]
    fn relinking_invalidates_in_flight_reads_even_when_returning_to_the_same_pr() {
        let mut cache = PullRequestCache::default();
        let old = cache.identity("t");
        cache.forget("t");
        let current = cache.identity("t");
        assert!(!cache.is_current("t", &old));
        assert!(cache.is_current("t", &current));
    }

    fn detail(pending: bool) -> PullRequestDetail {
        PullRequestDetail {
            supports: hoshi_core::PullRequestSupport::github(),
            forge_id: "PR_1".into(),
            repository: "o/r".into(),
            mergeability: Mergeability::Mergeable,
            merge_methods: Vec::new(),
            can_edit: true,
            body: String::new(),
            changed_files: 1,
            reviewers: Vec::new(),
            voters: Vec::new(),
            labels: Vec::new(),
            checks: vec![PullRequestCheck {
                name: "build".into(),
                state: if pending {
                    ChecksState::Pending
                } else {
                    ChecksState::Passing
                },
                skipped: false,
                url: None,
            }],
            review_threads: Vec::new(),
            tasks: Vec::new(),
            pending_comments: Vec::new(),
            merge_blockers: Vec::new(),
            timeline: Vec::new(),
        }
    }

    #[test]
    fn nothing_cached_reads_once_until_the_read_finishes() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let v1 = version(3, "a");

        assert_eq!(cache.detail("t", &v1, now), (None, true));
        assert_eq!(cache.detail("t", &v1, now), (None, false));

        cache.finish_detail("t", Some((v1.clone(), detail(false))), now);
        assert_eq!(cache.detail("t", &v1, now), (Some(detail(false)), false));
    }

    #[test]
    fn a_stale_detail_still_shows_while_it_is_read_again() {
        let mut cache = PullRequestCache::default();
        let start = Instant::now();
        cache.finish_detail("t", Some((version(3, "a"), detail(false))), start);

        let later = start + DETAIL_FRESH_FOR + Duration::from_secs(1);
        assert_eq!(
            cache.detail("t", &version(3, "a"), later),
            (Some(detail(false)), true)
        );
        assert_eq!(
            cache.detail("t", &version(3, "b"), start),
            (Some(detail(false)), false),
            "already being read"
        );
    }

    #[test]
    fn a_newer_summary_or_running_checks_make_it_stale_sooner() {
        let mut cache = PullRequestCache::default();
        let start = Instant::now();
        cache.finish_detail("t", Some((version(3, "a"), detail(true))), start);
        cache.finish_detail("u", Some((version(4, "a"), detail(false))), start);
        let soon = start + DETAIL_FRESH_FOR_PENDING_CHECKS + Duration::from_secs(1);

        assert!(cache.detail("t", &version(3, "a"), soon).1);
        assert!(cache.detail("u", &version(4, "b"), start).1);
        assert!(!cache.detail("u", &version(4, "a"), soon).1);
    }

    #[test]
    fn another_pull_request_on_the_thread_shows_nothing_old() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        cache.finish_detail("t", Some((version(3, "a"), detail(false))), now);

        assert_eq!(cache.detail("t", &version(9, "a"), now), (None, true));
    }

    #[test]
    fn saved_details_show_at_once_but_are_read_again() {
        let saved = [("t".to_owned(), version(3, "a"), detail(false))];
        let mut cache = PullRequestCache::default();
        cache.restore_details(saved);

        assert_eq!(
            cache.detail("t", &version(3, "a"), Instant::now()),
            (Some(detail(false)), true)
        );
    }

    #[test]
    fn saved_details_never_replace_a_fresh_read() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        cache.finish_detail("t", Some((version(3, "b"), detail(true))), now);
        cache.restore_details([("t".to_owned(), version(3, "a"), detail(false))]);

        assert_eq!(
            cache.detail("t", &version(3, "b"), now),
            (Some(detail(true)), false)
        );
    }

    fn approve(approved: bool) -> PullRequestAction {
        PullRequestAction::SetApproved { approved }
    }

    fn approved(detail: Option<PullRequestDetail>) -> bool {
        detail.is_some_and(|detail| {
            detail
                .votes()
                .any(|vote| vote.state == hoshi_core::ReviewState::Approved)
        })
    }

    #[test]
    fn a_change_shows_until_a_read_started_after_the_forge_took_it() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let v1 = version(3, "a");
        cache.finish_detail("t", Some((v1.clone(), detail(false))), now);

        let (id, shown) = cache.ask("t", 3, &approve(true), Some("ana"), "now");
        assert!(approved(shown));
        let later = now + DETAIL_FRESH_FOR + Duration::from_secs(1);
        assert!(
            cache.detail("t", &v1, later).1,
            "a read starts before the forge answers"
        );
        assert!(approved(cache.answer("t", id, true)));
        let (shown, again) = cache.finish_detail("t", Some((v1.clone(), detail(false))), now);
        assert!(
            approved(shown) && again,
            "a read from before the answer still shows the change, and reads again"
        );
        assert!(!cache.detail("t", &v1, now).1, "already being read");
        let (shown, again) = cache.finish_detail("t", Some((v1.clone(), detail(false))), now);
        assert!(
            !approved(shown) && !again,
            "a read from after the answer is the forge's word"
        );
    }

    #[test]
    fn a_detail_that_changes_elsewhere_while_it_is_read_is_read_again() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let v1 = version(3, "a");
        let read = || Some((v1.clone(), detail(false)));
        assert!(cache.detail("t", &v1, now).1);
        cache.outdate("t");
        assert!(!cache.detail("t", &v1, now).1, "already being read");
        assert!(cache.finish_detail("t", read(), now).1);
        assert!(!cache.finish_detail("t", read(), now).1);
        assert!(!cache.detail("t", &v1, now).1);
    }

    #[test]
    fn a_refused_change_stops_showing_and_the_others_stay_in_order() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let toggle = PullRequestAction::SetTaskResolved {
            task_id: "7".into(),
            resolved: true,
        };
        assert_eq!(cache.ask("t", 3, &toggle, Some("ana"), "now").1, None);
        cache.finish_detail("t", Some((version(3, "a"), detail(false))), now);
        let (first, _) = cache.ask("t", 3, &approve(true), Some("ana"), "now");
        let (second, shown) = cache.ask("t", 3, &approve(false), Some("ana"), "now");
        assert!(!approved(shown), "the later change wins");
        assert!(approved(cache.answer("t", second, false)));
        assert!(!approved(cache.answer("t", first, false)));
    }

    #[test]
    fn a_failed_read_keeps_a_taken_change_showing_without_reading_in_a_loop() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        let v1 = version(3, "a");
        cache.finish_detail("t", Some((v1.clone(), detail(false))), now);
        let (id, _) = cache.ask("t", 3, &approve(true), Some("ana"), "now");
        assert!(approved(cache.answer("t", id, true)));
        assert!(cache.detail("t", &v1, now).1, "an answer is read at once");

        let (shown, again) = cache.finish_detail("t", None, now);
        assert!(approved(shown) && !again, "a failed read says nothing new");
        assert!(
            cache.detail("t", &v1, now).1,
            "the next look reads it again"
        );
        let (shown, again) = cache.finish_detail("t", Some((v1.clone(), detail(false))), now);
        assert!(!approved(shown) && !again);
    }

    #[test]
    fn a_change_stays_on_the_pull_request_it_was_asked_on() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        cache.finish_detail("t", Some((version(3, "a"), detail(false))), now);
        assert!(approved(
            cache.ask("t", 3, &approve(true), Some("ana"), "now").1
        ));

        let (shown, _) = cache.finish_detail("t", Some((version(4, "a"), detail(false))), now);
        assert!(!approved(shown), "the thread moved to another pull request");
    }

    #[test]
    fn files_are_kept_until_the_pull_request_changes() {
        let mut cache = PullRequestCache::default();
        let now = Instant::now();
        assert_eq!(cache.files("t", &version(3, "a"), now), (None, true));
        cache.finish_files("t", Some((version(3, "a"), Vec::new())), now);

        let far = now + Duration::from_secs(3600);
        assert_eq!(
            cache.files("t", &version(3, "a"), far),
            (Some(&Vec::new()), false)
        );
        assert_eq!(cache.files("t", &version(3, "b"), now), (None, true));
        cache.finish_files("t", Some((version(3, "b"), Vec::new())), now);
        assert_eq!(
            cache.files("t", &version(3, "b"), now),
            (Some(&Vec::new()), false)
        );
    }
}
