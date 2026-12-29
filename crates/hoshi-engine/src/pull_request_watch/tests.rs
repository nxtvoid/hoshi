use super::*;
use hoshi_core::{
    ForgeKind, PullRequestCheck, PullRequestSupport, ReviewComment, ReviewState, ReviewThread,
};

fn pull_request(state: PullRequestState, head: &str) -> PullRequest {
    PullRequest {
        forge: ForgeKind::Github,
        number: 7,
        title: "Fix login".into(),
        url: "https://forge/pr/7".into(),
        author: Some("me".into()),
        head_branch: "hoshi/login".into(),
        head_sha: Some(head.into()),
        base_branch: "main".into(),
        state,
        checks: None,
        unresolved_comments: 0,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 1,
        deletions: 0,
        updated_at: "2026-11-08T10:00:00Z".into(),
    }
}

fn check(name: &str, state: ChecksState) -> PullRequestCheck {
    PullRequestCheck {
        name: name.into(),
        state,
        skipped: false,
        url: None,
    }
}

fn detail(checks: Vec<PullRequestCheck>, mergeability: Mergeability) -> PullRequestDetail {
    PullRequestDetail {
        supports: PullRequestSupport::github(),
        forge_id: "id".into(),
        repository: "o/r".into(),
        mergeability,
        merge_methods: Vec::new(),
        can_edit: true,
        body: String::new(),
        changed_files: 1,
        reviewers: Vec::new(),
        voters: Vec::new(),
        labels: Vec::new(),
        checks,
        review_threads: Vec::new(),
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: Vec::new(),
    }
}

fn comment(author: &str, at: &str, url: &str) -> TimelineItem {
    TimelineItem::Comment {
        id: String::new(),
        author: Some(author.into()),
        body: "Please rename this.".into(),
        created_at: at.into(),
        url: url.into(),
        mentions: Vec::new(),
    }
}

const START: &str = "2026-11-08T10:00:00Z";

/// A read, and another long after when it finds passing checks that may be only the first.
fn evaluate(
    watch: &PullRequestWatch,
    pull_request: &PullRequest,
    detail: &PullRequestDetail,
    viewer: Option<&str>,
) -> Outcome {
    let read =
        |watch: &PullRequestWatch, now| super::evaluate(watch, pull_request, detail, viewer, now);
    let outcome = read(watch, "2026-11-08T12:00:00Z");
    if outcome.unsettled {
        return read(&outcome.watch, "2026-11-08T13:00:00Z");
    }
    outcome
}

#[test]
fn failures_and_a_conflict_already_there_wake_once_when_watching_starts() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let failing = detail(
        vec![check("lint", ChecksState::Failing)],
        Mergeability::Conflicting,
    );
    let watch = start(7, None, START);

    let first = evaluate(&watch, &open, &failing, Some("me"));
    let again = evaluate(&first.watch, &open, &failing, Some("me"));

    let wake = first.wake.unwrap();
    assert_eq!(wake.update.failed_checks, ["lint"]);
    assert!(wake.update.conflicting);
    assert_eq!(again.wake, None);
}

#[test]
fn a_watch_from_before_hoshi_saved_it_only_tells_what_comes_after() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let failing = detail(
        vec![check("lint", ChecksState::Failing)],
        Mergeability::Conflicting,
    );
    let watch = resumed(&open, &failing, START);

    assert_eq!(evaluate(&watch, &open, &failing, None).wake, None);
}

#[test]
fn watching_again_keeps_what_the_last_watch_told() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let failing = detail(
        vec![check("lint", ChecksState::Failing)],
        Mergeability::Mergeable,
    );
    let told = evaluate(&start(7, None, START), &open, &failing, None).watch;

    let again = start(7, Some(&told), "2026-11-08T11:00:00Z");
    let other = start(8, Some(&told), "2026-11-08T11:00:00Z");

    assert_eq!(evaluate(&again, &open, &failing, None).wake, None);
    assert_eq!(again.remarks_through, "2026-11-08T11:00:00Z");
    assert_eq!(other.head_sha, None);
}

#[test]
fn a_failing_check_then_all_passing_wake_once_each() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let pending = detail(
        vec![
            check("lint", ChecksState::Pending),
            check("test", ChecksState::Pending),
        ],
        Mergeability::Mergeable,
    );
    let watch = evaluate(&start(7, None, START), &open, &pending, None).watch;
    let failed = detail(
        vec![
            check("lint", ChecksState::Failing),
            check("test", ChecksState::Pending),
        ],
        Mergeability::Mergeable,
    );

    let first = evaluate(&watch, &open, &failed, None);
    let again = evaluate(&first.watch, &open, &failed, None);
    let unread = evaluate(
        &again.watch,
        &open,
        &detail(Vec::new(), Mergeability::Mergeable),
        None,
    );
    let pushed = pull_request(PullRequestState::Open, "def5678");
    let passed = detail(
        vec![
            check("lint", ChecksState::Passing),
            check("test", ChecksState::Passing),
        ],
        Mergeability::Mergeable,
    );
    let fixed = evaluate(&unread.watch, &pushed, &passed, None);

    let wake = first.wake.unwrap();
    assert_eq!(wake.update.failed_checks, ["lint"]);
    assert!(wake.text.contains("- Checks failed on abc1234:\n  - lint"));
    assert_eq!(again.wake, None);
    assert_eq!(unread.wake, None);
    assert_eq!(unread.watch.failed_checks, ["lint"]);
    let wake = fixed.wake.unwrap();
    assert!(wake.update.checks_passed);
    assert!(
        wake.text
            .contains("- All 2 checks passed on def5678: lint, test.")
    );
}

#[test]
fn a_check_that_fails_again_after_passing_wakes_again() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let failing = detail(
        vec![check("lint", ChecksState::Failing)],
        Mergeability::Mergeable,
    );
    let passing = detail(
        vec![check("lint", ChecksState::Passing)],
        Mergeability::Mergeable,
    );

    let failed = evaluate(&start(7, None, START), &open, &failing, None);
    let rerun = evaluate(&failed.watch, &open, &passing, None);
    let again = evaluate(&rerun.watch, &open, &failing, None);

    assert!(rerun.wake.unwrap().update.checks_passed);
    assert_eq!(again.wake.unwrap().update.failed_checks, ["lint"]);
}

#[test]
fn new_comments_by_others_wake_and_a_conflict_is_told_once() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let quiet = detail(Vec::new(), Mergeability::Mergeable);
    let watch = evaluate(&start(7, None, START), &open, &quiet, None).watch;
    let mut busy = detail(Vec::new(), Mergeability::Conflicting);
    busy.timeline = vec![
        TimelineItem::Comment {
            id: String::new(),
            author: Some("reviewer".into()),
            body: "Please   rename this.".into(),
            created_at: "2026-11-08T10:05:00Z".into(),
            url: "https://forge/c/1".into(),
            mentions: Vec::new(),
        },
        TimelineItem::Comment {
            id: String::new(),
            author: Some("me".into()),
            body: "Done.".into(),
            created_at: "2026-11-08T10:06:00Z".into(),
            url: "https://forge/c/2".into(),
            mentions: Vec::new(),
        },
        TimelineItem::Review {
            author: Some("lead".into()),
            state: ReviewState::Approved,
            body: String::new(),
            created_at: "2026-11-08T09:00:00Z".into(),
            url: "https://forge/r/1".into(),
        },
    ];
    busy.review_threads = vec![ReviewThread {
        id: "t".into(),
        path: Some("src/login.ts".into()),
        line: Some(3),
        side: hoshi_core::DiffSide::New,
        resolved: false,
        comments: vec![ReviewComment {
            id: "1".into(),
            author: Some("reviewer".into()),
            body: "Nit".into(),
            created_at: "2026-11-08T10:07:00Z".into(),
            url: "https://forge/c/3".into(),
            source: String::new(),
            mentions: Vec::new(),
        }],
    }];
    busy.review_threads.push(ReviewThread {
        id: "g".into(),
        path: None,
        line: None,
        side: hoshi_core::DiffSide::New,
        resolved: false,
        comments: vec![ReviewComment {
            id: "2".into(),
            author: Some("reviewer".into()),
            body: "Please   rename this.".into(),
            created_at: "2026-11-08T10:05:00Z".into(),
            url: "https://forge/c/1".into(),
            source: String::new(),
            mentions: Vec::new(),
        }],
    });

    let first = evaluate(&watch, &open, &busy, Some("me"));
    let again = evaluate(&first.watch, &open, &busy, Some("me"));
    busy.mergeability = Mergeability::Unknown;
    let computing = evaluate(&again.watch, &open, &busy, Some("me"));

    let wake = first.wake.unwrap();
    assert_eq!(
        wake.update.comments, 2,
        "a thread on the whole pull request is told once, from the timeline"
    );
    assert!(wake.update.conflicting);
    assert!(
        wake.text
            .contains("  - reviewer: \"Please rename this.\" https://forge/c/1")
    );
    assert!(wake.text.contains("  - reviewer on src/login.ts: \"Nit\""));
    assert!(wake.text.contains("The branch now conflicts with main."));
    assert!(!wake.text.contains("Done."));
    assert_eq!(again.wake, None);
    assert!(computing.watch.conflicting);
}

#[test]
fn a_comment_stamped_the_second_the_last_ones_were_told_still_wakes() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let mut read = detail(Vec::new(), Mergeability::Mergeable);
    read.timeline = vec![comment("reviewer", "2026-11-08T10:05:00Z", "c1")];
    let watch = evaluate(&start(7, None, START), &open, &read, None).watch;

    let first = evaluate(&watch, &open, &read, None);
    read.timeline
        .push(comment("other", "2026-11-08T10:05:00Z", "c2"));
    let late = evaluate(&first.watch, &open, &read, None);

    assert_eq!(watch.remarks_through, "2026-11-08T10:05:00Z");
    assert_eq!(first.wake, None);
    assert_eq!(late.wake.unwrap().update.comments, 1);
    assert_eq!(late.watch.remark_ids, ["c1", "c2"]);
}

#[test]
fn comment_only_wakes_stop_the_watch_at_the_limit() {
    let open = pull_request(PullRequestState::Open, "abc1234");
    let mut watch = evaluate(
        &start(7, None, START),
        &open,
        &detail(Vec::new(), Mergeability::Mergeable),
        None,
    )
    .watch;
    let mut read = detail(Vec::new(), Mergeability::Mergeable);
    let mut last = None;
    for minute in 1..=COMMENT_WAKE_LIMIT {
        read.timeline.push(comment(
            "bot",
            &format!("2026-11-08T10:{minute:02}:00Z"),
            &format!("c{minute}"),
        ));
        let outcome = evaluate(&watch, &open, &read, None);
        watch = outcome.watch.clone();
        last = Some(outcome);
    }

    let last = last.unwrap();
    assert!(last.stop);
    assert!(last.wake.unwrap().update.stopped);
}

#[test]
fn merged_stops_quietly_and_closed_says_so() {
    let quiet = detail(Vec::new(), Mergeability::Mergeable);
    let watch = start(7, None, START);

    let merged = evaluate(
        &watch,
        &pull_request(PullRequestState::Merged, "a"),
        &quiet,
        None,
    );
    let closed = evaluate(
        &watch,
        &pull_request(PullRequestState::Closed, "a"),
        &quiet,
        None,
    );

    assert!(merged.stop && merged.wake.is_none());
    let wake = closed.wake.unwrap();
    assert!(closed.stop && wake.update.closed && wake.update.stopped);
}

#[test]
fn waiting_updates_merge_into_one() {
    let wake = |comments: u32, failed: &[&str]| Wake {
        update: PullRequestUpdate {
            number: 7,
            comments,
            failed_checks: failed.iter().map(|name| (*name).to_owned()).collect(),
            ..PullRequestUpdate::default()
        },
        text: format!("{comments}"),
    };

    let merged = merge(vec![wake(1, &["lint"]), wake(2, &[])]).unwrap();

    assert_eq!(merged.update.comments, 3);
    assert_eq!(merged.update.failed_checks, ["lint"]);
    assert_eq!(merged.text, "1\n\n2");
    let mut skipped = wake(0, &[]);
    skipped.update.checks_skipped = true;
    let mut passed = wake(0, &[]);
    passed.update.checks_passed = true;
    let last = merge(vec![skipped, passed, wake(1, &[])]).unwrap().update;
    assert!(last.checks_passed && !last.checks_skipped);
    let mut old = wake(4, &["obsolete"]);
    old.update.number = 6;
    assert_eq!(merge(vec![old, wake(1, &[])]), Some(wake(1, &[])));
    assert_eq!(merge(Vec::new()), None);
}

type Checks<'a> = &'a [(&'a str, ChecksState)];

/// The pull request read `after` seconds since [`START`], when `head` was pushed at `pushed`.
fn read_at(
    watch: &PullRequestWatch,
    (head, pushed): (&str, i64),
    after: i64,
    checks: Checks,
) -> Outcome {
    let at = |seconds| (time(START).unwrap() + TimeDelta::seconds(seconds)).to_rfc3339();
    let mut open = pull_request(PullRequestState::Open, head);
    open.updated_at = at(pushed);
    let checks = checks
        .iter()
        .map(|(name, state)| check(name, *state))
        .collect();
    let detail = detail(checks, Mergeability::Mergeable);
    super::evaluate(watch, &open, &detail, None, &at(after))
}

/// What each read of the same commit, pushed at [`START`], tells the agent.
fn told(watch: PullRequestWatch, reads: &[(i64, Checks)]) -> (PullRequestWatch, Vec<Option<bool>>) {
    let mut told = Vec::new();
    let watch = reads.iter().fold(watch, |watch, (after, checks)| {
        let outcome = read_at(&watch, ("abc1234", 0), *after, checks);
        told.push(outcome.wake.map(|wake| wake.update.checks_passed));
        outcome.watch
    });
    (watch, told)
}

const PASS: Option<bool> = Some(true);
const FAILURE: Option<bool> = Some(false);

#[test]
fn a_commit_passes_once_when_its_ci_run_ends_whatever_passed_before() {
    use ChecksState::{Passing, Pending};
    let ended: Checks = &[
        ("Vercel", Passing),
        ("Changes", Passing),
        ("Linux", Passing),
    ];

    let (_, told) = told(
        start(7, None, START),
        &[
            (3, &[("Vercel", Passing)]),
            (30, &[("Vercel", Passing), ("CI", Pending)]),
            (
                60,
                &[("Vercel", Passing), ("Changes", Passing), ("CI", Pending)],
            ),
            (
                90,
                &[
                    ("Vercel", Passing),
                    ("Changes", Passing),
                    ("Linux", Pending),
                ],
            ),
            (840, ended),
            (960, ended),
        ],
    );

    assert_eq!(told, [None, None, None, None, PASS, None]);
}

#[test]
fn checks_that_all_passed_right_after_the_push_are_read_again_and_told() {
    let checks: Checks = &[("Vercel", ChecksState::Passing)];

    let early = read_at(&start(7, None, START), ("abc1234", 0), 10, checks);
    let settled = read_at(&early.watch, ("abc1234", 0), 70, checks);
    let set_back = read_at(&early.watch, ("abc1234", 0), -3600, checks);

    assert!(early.unsettled && early.wake.is_none());
    assert!(!settled.unsettled);
    let wake = settled.wake.unwrap();
    assert!(
        wake.text
            .contains("- All 1 checks passed on abc1234: Vercel.")
    );
    assert!(
        set_back.wake.is_some(),
        "a clock set back doesn't hold the news until it catches up"
    );
}

#[test]
fn a_clock_ahead_of_the_forge_still_waits_for_the_checks_to_settle() {
    let checks: Checks = &[("Vercel", ChecksState::Passing)];
    let ahead = 300;

    let early = read_at(&start(7, None, START), ("abc1234", 0), ahead + 5, checks);
    let settled = read_at(&early.watch, ("abc1234", 0), ahead + 65, checks);

    assert!(early.unsettled && early.wake.is_none());
    assert!(settled.wake.is_some());
}

#[test]
fn a_repository_without_checks_has_nothing_to_settle() {
    let read = read_at(&start(7, None, START), ("abc1234", 0), 5, &[]);

    assert!(!read.unsettled && read.wake.is_none());
}

#[test]
fn a_failure_is_told_at_once_while_others_are_pending() {
    use ChecksState::{Failing, Passing, Pending};

    let (_, told) = told(
        start(7, None, START),
        &[
            (5, &[("lint", Failing), ("CI", Pending)]),
            (30, &[("lint", Failing), ("CI", Pending)]),
            (300, &[("lint", Failing), ("test", Passing)]),
        ],
    );

    assert_eq!(told, [FAILURE, None, None]);
}

#[test]
fn a_commit_whose_checks_run_again_passes_again() {
    use ChecksState::{Passing, Pending};

    let (_, told) = told(
        start(7, None, START),
        &[
            (5, &[("lint", Pending)]),
            (300, &[("lint", Passing)]),
            (420, &[("lint", Passing)]),
            (540, &[("lint", Pending)]),
            (660, &[("lint", Passing)]),
            (780, &[("lint", Passing)]),
        ],
    );

    assert_eq!(told, [None, PASS, None, None, PASS, None]);
}

#[test]
fn a_push_starts_over_with_the_checks_of_the_new_commit() {
    use ChecksState::{Passing, Pending};
    let (watch, told) = told(
        start(7, None, START),
        &[(300, &[("Vercel", Passing), ("Linux", Pending)])],
    );
    assert_eq!(told, [None]);
    let next = ("def5678", 310);

    let early = read_at(&watch, next, 315, &[("Vercel", Passing)]);
    let running = read_at(
        &early.watch,
        next,
        345,
        &[("Vercel", Passing), ("Linux", Pending)],
    );
    let ended = read_at(
        &running.watch,
        next,
        900,
        &[("Vercel", Passing), ("Linux", Passing)],
    );

    assert_eq!((early.wake, running.wake), (None, None));
    let text = ended.wake.unwrap().text;
    assert!(text.contains("- All 2 checks passed on def5678: Vercel, Linux."));
}

#[test]
fn skipped_checks_hold_nothing_back_and_are_not_counted_as_passed() {
    let mut docs = check("Docs", ChecksState::Passing);
    docs.skipped = true;
    let mut many: Vec<_> = (1..=12)
        .map(|index| check(&format!("c{index}"), ChecksState::Passing))
        .collect();

    assert_eq!(
        passed_line(
            &[check("lint", ChecksState::Passing), docs.clone()],
            "abc1234"
        ),
        "- All 1 checks passed on abc1234 (1 more skipped): lint."
    );
    assert_eq!(
        passed_line(std::slice::from_ref(&docs), "abc1234"),
        "- No checks failed on abc1234, but all 1 were skipped."
    );
    let all_skipped = evaluate(
        &start(7, None, START),
        &pull_request(PullRequestState::Open, "abc1234"),
        &detail(vec![docs.clone()], Mergeability::Mergeable),
        None,
    );
    let told = all_skipped.wake.unwrap();
    assert!(told.update.checks_skipped && !told.update.checks_passed);
    assert!(told.text.contains("- No checks failed on abc1234"));
    assert_eq!(
        all_skipped.watch.wakes, 0,
        "it doesn't count as only comments"
    );
    let open = pull_request(PullRequestState::Open, "abc1234");
    let read = |watch: &PullRequestWatch, checks: &[&PullRequestCheck]| {
        let checks = checks.iter().map(|check| (*check).clone()).collect();
        evaluate(watch, &open, &detail(checks, Mergeability::Mergeable), None)
    };
    let lint = check("lint", ChecksState::Passing);
    let again = read(&all_skipped.watch, &[&docs]);
    let ran = read(&again.watch, &[&docs, &lint]);
    let ran_again = read(&ran.watch, &[&docs, &lint]);
    let skipped_later = read(&ran_again.watch, &[&docs]);
    assert_eq!(again.wake, None);
    assert!(
        ran.wake
            .is_some_and(|wake| wake.update.checks_passed && !wake.update.checks_skipped),
        "a check that ran is news after being told all were skipped"
    );
    assert_eq!((ran_again.wake, skipped_later.wake), (None, None));
    many.push(docs);
    assert!(
        passed_line(&many, "abc1234")
            .ends_with("(1 more skipped): c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, and 2 more.")
    );
}
