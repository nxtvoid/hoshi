//! What wakes an agent watching its pull request, after t3code's watch: checks that fail,
//! checks that all pass, new comments and reviews, a conflict, or the pull request closing.
//! What the agent was told is saved, so news from while hoshi was closed still wakes it.

use crate::{State, delegation, deliver_pending_wakes_after_origin_refresh, now};
use chrono::{DateTime, FixedOffset, TimeDelta};
use hoshi_core::{
    ChecksState, ForgeKind, Mergeability, PullRequest, PullRequestCheck, PullRequestDetail,
    PullRequestState, PullRequestUpdate, PullRequestWatch, TimelineItem, record_pull_request_watch,
    send_pull_request_update,
};
use hoshi_forge::RepositoryRef;
use hoshi_store::PullRequestWrite;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Comment-only updates in a row before the watch stops, so bots replying to each other
/// can't wake the agent forever. Check, conflict or push news resets the count.
const COMMENT_WAKE_LIMIT: u32 = 10;
const LISTED_CHECKS: usize = 10;
const SNIPPET_CHARS: usize = 200;
/// How long after a commit appears its passing checks may be only the first ones: those of
/// one app can end before the CI has created anything a forge could report.
const SETTLES_AFTER: TimeDelta = TimeDelta::seconds(60);
const WATCH_NEXT: &str = "End your turn; hoshi wakes you on news.";

/// A message for the agent, and what it says for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Wake {
    pub update: PullRequestUpdate,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub watch: PullRequestWatch,
    pub wake: Option<Wake>,
    /// The watch is over: merged, closed, or too many comment-only updates.
    pub stop: bool,
    /// Every check passed too soon after the commit appeared to say so: read it again shortly.
    pub unsettled: bool,
}

struct Remark {
    author: String,
    path: Option<String>,
    text: String,
    url: String,
    at: DateTime<FixedOffset>,
    stamp: String,
}

fn time(text: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(text).ok()
}

fn failing(detail: &PullRequestDetail) -> Vec<String> {
    detail
        .checks
        .iter()
        .filter(|check| check.state == ChecksState::Failing)
        .map(|check| check.name.clone())
        .collect()
}

fn all_passed(detail: &PullRequestDetail) -> bool {
    !detail.checks.is_empty()
        && detail
            .checks
            .iter()
            .all(|check| check.state == ChecksState::Passing)
}

fn all_skipped(detail: &PullRequestDetail) -> bool {
    !detail.checks.is_empty() && detail.checks.iter().all(|check| check.skipped)
}

/// Whether a commit first read at `seen_at` has had time to get its checks. Both times are
/// this computer's: the forge's clock can be apart from it by more than the wait.
fn settled(seen_at: &str, now: &str) -> bool {
    match (time(seen_at), time(now)) {
        (Some(seen), Some(now)) => !(TimeDelta::zero()..SETTLES_AFTER).contains(&(now - seen)),
        _ => true,
    }
}

/// Names what passed, as those may be only the checks of apps that test nothing. Skipped
/// ones hold nothing back but don't count: they checked nothing.
fn passed_line(checks: &[PullRequestCheck], sha: &str) -> String {
    let ran: Vec<_> = checks.iter().filter(|check| !check.skipped).collect();
    let skipped = checks.len() - ran.len();
    if ran.is_empty() {
        return format!("- No checks failed on {sha}, but all {skipped} were skipped.");
    }
    let mut names: Vec<_> = ran
        .iter()
        .take(LISTED_CHECKS)
        .map(|check| check.name.clone())
        .collect();
    if ran.len() > LISTED_CHECKS {
        names.push(format!("and {} more", ran.len() - LISTED_CHECKS));
    }
    let aside = if skipped > 0 {
        format!(" ({skipped} more skipped)")
    } else {
        String::new()
    };
    format!(
        "- All {} checks passed on {sha}{aside}: {}.",
        ran.len(),
        names.join(", ")
    )
}

/// A new watch of pull request `number`. Its commit isn't read yet, so failing checks and a
/// conflict already there are news; comments from before `now` aren't. Watching again
/// keeps what the last watch of the same pull request told about checks and conflicts.
pub(crate) fn start(number: u32, ended: Option<&PullRequestWatch>, now: &str) -> PullRequestWatch {
    let told = ended
        .filter(|watch| watch.number == number)
        .cloned()
        .unwrap_or_else(|| PullRequestWatch {
            number,
            ..PullRequestWatch::default()
        });
    PullRequestWatch {
        remarks_through: now.to_owned(),
        remark_ids: Vec::new(),
        wakes: 0,
        ..told
    }
}

pub(crate) fn repository_key(repo: &RepositoryRef) -> String {
    format!(
        "{:?}:{}/{}/{}",
        repo.forge,
        repo.host.to_ascii_lowercase(),
        repo.owner.to_ascii_lowercase(),
        repo.name.to_ascii_lowercase()
    )
}

/// A watch from before hoshi saved what it told: what is there now counts as told, and
/// comments since `since` don't.
fn resumed(
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
    since: &str,
) -> PullRequestWatch {
    PullRequestWatch {
        number: pull_request.number,
        repository: None,
        head_sha: pull_request.head_sha.clone(),
        head_seen_at: Some(since.to_owned()),
        failed_checks: failing(detail),
        passed: all_passed(detail),
        only_skipped: all_skipped(detail),
        conflicting: detail.mergeability == Mergeability::Conflicting,
        remarks_through: since.to_owned(),
        remark_ids: Vec::new(),
        wakes: 0,
    }
}

/// Comments and reviews not told yet, except those by `viewer`, the account hoshi reads
/// the forge with, whose remarks the agent made itself. Also where the told ones end now.
fn remarks(
    detail: &PullRequestDetail,
    watch: &PullRequestWatch,
    viewer: Option<&str>,
) -> (Vec<Remark>, String, Vec<String>) {
    let through = time(&watch.remarks_through);
    let mut found = Vec::new();
    let mut take =
        |author: &Option<String>, path: Option<&str>, text: String, url: &str, stamp: &str| {
            let (Some(author), Some(through), Some(at)) = (author, through, time(stamp)) else {
                return;
            };
            if viewer.is_some_and(|viewer| viewer.eq_ignore_ascii_case(author)) {
                return;
            }
            let fresh =
                at > through || (at == through && !watch.remark_ids.iter().any(|id| id == url));
            if fresh {
                found.push(Remark {
                    author: author.clone(),
                    path: path.map(str::to_owned),
                    text,
                    url: url.to_owned(),
                    at,
                    stamp: stamp.to_owned(),
                });
            }
        };
    for item in &detail.timeline {
        match item {
            TimelineItem::Comment {
                author,
                body,
                created_at,
                url,
                ..
            } => take(author, None, body.clone(), url, created_at),
            TimelineItem::Review {
                author,
                state,
                body,
                created_at,
                url,
            } => {
                let text = if body.trim().is_empty() {
                    format!("{state:?}")
                } else {
                    body.clone()
                };
                take(author, None, text, url, created_at);
            }
            TimelineItem::Commit { .. } => {}
        }
    }
    for thread in &detail.review_threads {
        let Some(path) = &thread.path else { continue };
        for comment in &thread.comments {
            take(
                &comment.author,
                Some(path),
                comment.body.clone(),
                &comment.url,
                &comment.created_at,
            );
        }
    }
    let Some(latest) = found.iter().max_by_key(|remark| remark.at) else {
        return (
            found,
            watch.remarks_through.clone(),
            watch.remark_ids.clone(),
        );
    };
    let latest_at = latest.at;
    let (stamp, mut ids) = if through == Some(latest_at) {
        (watch.remarks_through.clone(), watch.remark_ids.clone())
    } else {
        (latest.stamp.clone(), Vec::new())
    };
    ids.extend(
        found
            .iter()
            .filter(|remark| remark.at == latest_at)
            .map(|remark| remark.url.clone()),
    );
    (found, stamp, ids)
}

fn snippet(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(SNIPPET_CHARS) {
        Some((index, _)) => format!("{}…", &flat[..index]),
        None => flat,
    }
}

/// Compares the pull request, read at `now`, with what the agent was told, and words what
/// is new.
pub(crate) fn evaluate(
    watch: &PullRequestWatch,
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
    viewer: Option<&str>,
    now: &str,
) -> Outcome {
    let number = pull_request.number;
    match pull_request.state {
        PullRequestState::Merged => {
            return Outcome {
                watch: watch.clone(),
                wake: None,
                stop: true,
                unsettled: false,
            };
        }
        PullRequestState::Closed => {
            let text = format!(
                "Pull request #{number} ({}) was closed, so hoshi stopped watching it. Call watch_pull_request if it reopens.",
                pull_request.url
            );
            let update = PullRequestUpdate {
                number,
                closed: true,
                stopped: true,
                ..PullRequestUpdate::default()
            };
            return Outcome {
                watch: watch.clone(),
                wake: Some(Wake { update, text }),
                stop: true,
                unsettled: false,
            };
        }
        PullRequestState::Open | PullRequestState::Draft => {}
    }
    let head_sha = pull_request
        .head_sha
        .clone()
        .or_else(|| watch.head_sha.clone());
    let head_moved = head_sha != watch.head_sha;
    let head_seen_at = watch
        .head_seen_at
        .clone()
        .filter(|_| !head_moved)
        .unwrap_or_else(|| now.to_owned());
    let sha: String = head_sha
        .as_deref()
        .unwrap_or_default()
        .chars()
        .take(7)
        .collect();
    let mut update = PullRequestUpdate {
        number,
        ..PullRequestUpdate::default()
    };
    let mut lines = Vec::new();

    // A read with no checks may be a failed one, so it keeps what was told.
    let mut failed_checks = if head_moved {
        Vec::new()
    } else {
        watch.failed_checks.clone()
    };
    let mut passed = !head_moved && watch.passed;
    let mut only_skipped = !head_moved && watch.only_skipped;
    let mut unsettled = false;
    if !detail.checks.is_empty() {
        let failed: Vec<_> = detail
            .checks
            .iter()
            .filter(|check| check.state == ChecksState::Failing)
            .filter(|check| !failed_checks.contains(&check.name))
            .collect();
        if !failed.is_empty() {
            lines.push(format!("- Checks failed on {sha}:"));
            for check in failed.iter().take(LISTED_CHECKS) {
                let url = check
                    .url
                    .as_deref()
                    .map(|url| format!(" {url}"))
                    .unwrap_or_default();
                lines.push(format!("  - {}{url}", check.name));
            }
            if failed.len() > LISTED_CHECKS {
                lines.push(format!("  - and {} more", failed.len() - LISTED_CHECKS));
            }
            update.failed_checks = failed.iter().map(|check| check.name.clone()).collect();
        }
        failed_checks = failing(detail);
        let passed_now = all_passed(detail);
        let skipped_now = all_skipped(detail);
        if passed_now && (!passed || (only_skipped && !skipped_now)) {
            unsettled = !settled(&head_seen_at, now);
            if !unsettled {
                lines.push(passed_line(&detail.checks, &sha));
                update.checks_skipped = skipped_now;
                update.checks_passed = !skipped_now;
                only_skipped = skipped_now;
            }
        }
        passed = passed_now && !unsettled;
    }

    let (found, remarks_through, remark_ids) = remarks(detail, watch, viewer);
    if !found.is_empty() {
        lines.push(format!("- {} new comments:", found.len()));
        for remark in &found {
            let path = remark
                .path
                .as_deref()
                .map(|path| format!(" on {path}"))
                .unwrap_or_default();
            lines.push(format!(
                "  - {}{path}: \"{}\" {}",
                remark.author,
                snippet(&remark.text),
                remark.url
            ));
        }
        update.comments = found.len() as u32;
    }

    // A conflict a push didn't resolve is news for the new commit.
    let told_conflict = !head_moved && watch.conflicting;
    if detail.mergeability == Mergeability::Conflicting && !told_conflict {
        lines.push(format!(
            "- The branch now conflicts with {}.",
            pull_request.base_branch
        ));
        update.conflicting = true;
    }
    // Unknown is a forge still computing after a push; only a clean answer clears a conflict.
    let conflicting = match detail.mergeability {
        Mergeability::Unknown => told_conflict,
        mergeability => mergeability == Mergeability::Conflicting,
    };

    let news = !lines.is_empty();
    let comments_only = news
        && update.failed_checks.is_empty()
        && !update.checks_passed
        && !update.checks_skipped
        && !update.conflicting;
    let progress = head_moved || (news && !comments_only);
    let wakes = if progress { 0 } else { watch.wakes } + u32::from(comments_only);
    let next = PullRequestWatch {
        number,
        repository: watch.repository.clone(),
        head_sha,
        head_seen_at: Some(head_seen_at),
        failed_checks,
        passed,
        only_skipped,
        conflicting,
        remarks_through,
        remark_ids,
        wakes,
    };
    if !news {
        return Outcome {
            watch: next,
            wake: None,
            stop: false,
            unsettled,
        };
    }
    let stop = comments_only && wakes >= COMMENT_WAKE_LIMIT;
    update.stopped = stop;
    let closing = if stop {
        format!(
            "hoshi stopped watching after {COMMENT_WAKE_LIMIT} comment-only updates in a row. Call watch_pull_request to watch it again."
        )
    } else {
        "Look into each item and act on it as your task requires. This pull request stays watched, so do not watch it again. End your turn when you are done, and hoshi wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first.".to_owned()
    };
    let text = format!(
        "Update on pull request #{number} ({}), which hoshi is watching for you:\n{}\n\n{closing}",
        pull_request.url,
        lines.join("\n")
    );
    Outcome {
        watch: next,
        wake: Some(Wake { update, text }),
        stop,
        unsettled,
    }
}

/// How often a watched pull request is read in full, unless its summary changed sooner.
const DETAIL_EVERY: Duration = Duration::from_secs(2 * 60);

impl State {
    /// The watched pull request of a thread when its full read is due, with the forge's
    /// account if known.
    pub(crate) fn watch_due(&mut self, thread_id: &str) -> Option<(PullRequest, Option<String>)> {
        let thread = self.model.thread(thread_id)?;
        if !thread.watching_pull_request {
            return None;
        }
        let pull_request = self.pull_requests.get(thread_id)?.clone();
        // What is known may be of an older commit than the checks read now.
        let unread =
            self.pull_requests
                .is_backing_off(thread_id, pull_request.forge, Instant::now());
        if unread {
            return None;
        }
        let fresh = self
            .watch_reads
            .get(thread_id)
            .is_some_and(|(at, read)| at.elapsed() < DETAIL_EVERY && *read == pull_request);
        if fresh {
            return None;
        }
        self.watch_reads
            .insert(thread_id.to_owned(), (Instant::now(), pull_request.clone()));
        let viewer = self.viewers.get(&pull_request.forge).cloned();
        Some((pull_request, viewer))
    }

    /// Weighs a fresh read of a watched pull request, and wakes the agent on what is new.
    pub(crate) fn observe_watch(
        &mut self,
        thread_id: &str,
        forge: ForgeKind,
        pull_request: &PullRequest,
        detail: &PullRequestDetail,
        viewer: Option<String>,
    ) {
        if self
            .pull_requests
            .number(thread_id)
            .is_some_and(|number| number != pull_request.number)
        {
            return;
        }
        if let Some(viewer) = &viewer {
            self.viewers.insert(forge, viewer.clone());
        }
        let Some(thread) = self
            .model
            .thread(thread_id)
            .filter(|thread| thread.watching_pull_request)
        else {
            return;
        };
        let ends = |wakes: &Vec<Wake>| wakes.iter().any(|wake| wake.update.stopped);
        if self.pending_wakes.get(thread_id).is_some_and(ends) {
            return;
        }
        let watch = match self.watches.get(thread_id) {
            Some(watch) if watch.number == pull_request.number => watch.clone(),
            Some(_) => start(pull_request.number, None, &now()),
            None if pull_request.state.is_finished() => {
                self.stop_watching(thread_id);
                return;
            }
            // Comments since the thread last moved came while hoshi was closed.
            None => resumed(pull_request, detail, &thread.updated_at),
        };
        let outcome = evaluate(&watch, pull_request, detail, viewer.as_deref(), &now());
        if outcome.unsettled {
            self.watch_reads.remove(thread_id);
        }
        let changed = self.watches.get(thread_id) != Some(&outcome.watch);
        if changed {
            self.keep_watch(thread_id, outcome.watch);
        }
        match outcome.wake {
            Some(wake) => self.deliver_wake(thread_id, wake),
            None => {
                if changed {
                    self.save_told(thread_id);
                }
                if outcome.stop {
                    self.stop_watching(thread_id);
                }
            }
        }
    }

    fn keep_watch(&mut self, thread_id: &str, mut watch: PullRequestWatch) {
        if watch.repository.is_none() {
            watch.repository = self
                .model
                .thread(thread_id)
                .and_then(|thread| thread.project_id.as_deref())
                .and_then(|project| self.repositories.get(project))
                .map(repository_key);
        }
        self.watches.insert(thread_id.to_owned(), watch);
    }

    /// Saves what the watch told, once no news of it waits: news lost to a restart is found
    /// again from what was saved before it.
    fn save_told(&mut self, thread_id: &str) {
        if self.pending_wakes.contains_key(thread_id) {
            return;
        }
        if let Some(watch) = self.watches.get(thread_id)
            && let Err(error) = self.store.save_pull_request_watch(thread_id, watch)
        {
            eprintln!("hoshi: failed to save what a pull request watch told: {error}");
        }
    }

    /// Ends the watch; what it told stays, so watching again doesn't repeat it.
    pub(crate) fn stop_watching(&mut self, thread_id: &str) {
        self.watch_reads.remove(thread_id);
        let events = record_pull_request_watch(&self.model, thread_id, false);
        if let Err(error) = self.commit(&events, &now()) {
            eprintln!("hoshi: failed to stop watching a pull request: {error}");
        }
    }

    /// Starts the thread's turn with the update, or keeps it until the running turn ends and
    /// `origin` is where the pull request is. The update that ends the watch does so once
    /// delivered, so a restart before that finds it again.
    pub(crate) fn deliver_wake(&mut self, thread_id: &str, wake: Wake) {
        let busy = self
            .model
            .thread(thread_id)
            .is_some_and(|thread| thread.active_turn_id.is_some());
        let waits = busy
            || self.wakes_held(thread_id)
            || self.pending_worktree_checks.contains_key(thread_id);
        if waits {
            self.hold_wakes_if_held(thread_id);
        }
        let stale = self.origin_is_stale(thread_id);
        if waits || stale || self.origin_holds_wakes(thread_id) {
            self.keep_wake(thread_id, wake);
            if !waits && stale {
                self.refresh_origin_before_wakes(thread_id);
            }
            return;
        }
        if self.pending_wakes.contains_key(thread_id) {
            self.keep_wake(thread_id, wake);
            self.deliver_pending_wakes(thread_id);
            return;
        }
        let now = now();
        let Ok(mut events) = send_pull_request_update(
            &self.model,
            thread_id,
            &delegation::new_id(),
            &wake.text,
            wake.update.clone(),
            &now,
        ) else {
            return;
        };
        if wake.update.stopped {
            self.watch_reads.remove(thread_id);
            events.extend(record_pull_request_watch(&self.model, thread_id, false));
        }
        let watch = self.watches.get(thread_id).cloned();
        let told = watch
            .as_ref()
            .map(|watch| PullRequestWrite::Told { thread_id, watch });
        if let Err(error) = self.commit_with(&events, &now, told) {
            eprintln!("hoshi: failed to wake a thread on its pull request: {error}");
            self.keep_wake(thread_id, wake);
            return;
        }
        self.react(&events);
    }

    fn keep_wake(&mut self, thread_id: &str, wake: Wake) {
        self.pending_wakes
            .entry(thread_id.to_owned())
            .or_default()
            .push(wake);
    }

    /// Reads `origin` again off the lock, then delivers the thread's news. While that is on its
    /// way, or `origin` can't be read, nothing else starts another read.
    fn refresh_origin_before_wakes(&mut self, thread_id: &str) {
        if self.origin_holds_wakes(thread_id) {
            return;
        }
        *self
            .pending_origin_wakes
            .entry(thread_id.to_owned())
            .or_default() += 1;
        deliver_pending_wakes_after_origin_refresh(self.this.clone(), thread_id.to_owned());
    }

    /// Whether news of the thread's pull request waits until `origin` is read and is where the
    /// pull request is.
    fn origin_holds_wakes(&self, thread_id: &str) -> bool {
        self.pending_origin_wakes.contains_key(thread_id)
            || self.has_origin_failure_for_thread(thread_id)
            || self.link_is_elsewhere(thread_id)
    }

    /// Updates that came while the thread's turn ran, now that it is idle.
    pub(crate) fn deliver_pending_wakes(&mut self, thread_id: &str) {
        let idle = self
            .model
            .thread(thread_id)
            .is_some_and(|thread| thread.active_turn_id.is_none());
        if !idle
            || self.wakes_held(thread_id)
            || self.pending_worktree_checks.contains_key(thread_id)
            || !self.pending_wakes.contains_key(thread_id)
        {
            return;
        }
        if self.origin_is_stale(thread_id) {
            self.refresh_origin_before_wakes(thread_id);
            return;
        }
        if self.origin_holds_wakes(thread_id) {
            return;
        }
        let waiting = self.pending_wakes.remove(thread_id).unwrap_or_default();
        if let Some(wake) = merge(waiting) {
            self.deliver_wake(thread_id, wake);
        }
    }

    /// `watch_pull_request`: wakes this thread's agent on its pull request's news.
    pub(crate) fn watch_pull_request(&mut self, caller: &str) -> Result<Value, String> {
        let thread = self
            .model
            .thread(caller)
            .ok_or("this thread no longer exists")?;
        if thread.parent_thread_id.is_some() {
            return Err("this thread works on a delegated task, so it can't watch pull requests: its parent owns the pull request. Finish your task and report back instead.".into());
        }
        let was_watching = thread.watching_pull_request;
        let pull_request = self
            .pull_requests
            .get(caller)
            .filter(|pull_request| !pull_request.state.is_finished())
            .cloned()
            .ok_or("this thread's branch has no open pull request yet: push it and open one first, then watch it")?;
        let events = record_pull_request_watch(&self.model, caller, true);
        self.commit(&events, &now())
            .map_err(|error| error.to_string())?;
        let ongoing = self
            .watches
            .get(caller)
            .is_some_and(|watch| was_watching && watch.number == pull_request.number);
        if !ongoing {
            let started = start(pull_request.number, self.watches.get(caller), &now());
            self.keep_watch(caller, started);
            self.save_told(caller);
        }
        self.watch_reads.remove(caller);
        self.pull_requests.check_soon(caller);
        self.wake_sync();
        Ok(json!({
            "number": pull_request.number,
            "url": pull_request.url,
            "watching": true,
            "wasWatching": was_watching,
            "next": WATCH_NEXT,
        }))
    }

    /// `unwatch_pull_request`: no more wakes; the pull request stays the thread's.
    pub(crate) fn unwatch_pull_request(&mut self, caller: &str) -> Result<Value, String> {
        let was_watching = self
            .model
            .thread(caller)
            .ok_or("this thread no longer exists")?
            .watching_pull_request;
        self.stop_watching(caller);
        self.pending_wakes.remove(caller);
        self.save_told(caller);
        Ok(json!({ "watching": false, "wasWatching": was_watching }))
    }
}

/// One message for updates that waited for a busy turn to end.
pub(crate) fn merge(wakes: Vec<Wake>) -> Option<Wake> {
    let mut wakes = wakes.into_iter();
    let first = wakes.next()?;
    Some(wakes.fold(first, |mut merged, wake| {
        if merged.update.number != wake.update.number {
            return wake;
        }
        let update = wake.update;
        merged.update.failed_checks.extend(update.failed_checks);
        if update.checks_passed || update.checks_skipped {
            merged.update.checks_passed = update.checks_passed;
            merged.update.checks_skipped = update.checks_skipped;
        }
        merged.update.comments += update.comments;
        merged.update.conflicting |= update.conflicting;
        merged.update.closed |= update.closed;
        merged.update.stopped |= update.stopped;
        merged.text = format!("{}\n\n{}", merged.text, wake.text);
        merged
    }))
}

#[cfg(test)]
mod tests;
