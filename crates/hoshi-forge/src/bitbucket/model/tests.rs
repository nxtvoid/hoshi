use super::*;

const PULL_REQUEST: &str = r#"{
        "id": 12, "title": "Fix login", "description": "Body", "state": "OPEN", "draft": false,
        "author": {"uuid": "{a}", "nickname": "ana", "display_name": "Ana"},
        "source": {"branch": {"name": "fix/login"}, "commit": {"hash": "abc123"}},
        "destination": {"branch": {"name": "main"}},
        "updated_on": "2026-11-07T10:00:00.000000+00:00",
        "links": {"html": {"href": "https://bitbucket.org/acme/web/pull-requests/12"}},
        "reviewers": [{"uuid": "{b}", "nickname": "bo"}, {"uuid": "{c}", "display_name": "Cy Bot"}],
        "participants": [
            {"user": {"nickname": "bo"}, "role": "REVIEWER", "approved": true, "state": "approved", "participated_on": "2026-11-07T09:00:00+00:00"},
            {"user": {"nickname": "dee"}, "role": "PARTICIPANT", "approved": false, "state": "changes_requested", "participated_on": "2026-11-07T09:30:00+00:00"},
            {"user": {"nickname": "eve"}, "role": "PARTICIPANT", "approved": false, "state": null, "participated_on": null}
        ]
    }"#;

fn raw() -> RawPullRequest {
    serde_json::from_str(PULL_REQUEST).unwrap()
}

fn comment(id: u64, parent: Option<u64>, inline: bool, created: &str) -> RawComment {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "content": {"raw": format!("comment {id}")},
        "user": {"nickname": "bo"},
        "created_on": created,
        "inline": inline.then(|| serde_json::json!({"path": "src/a.rs", "from": null, "to": 4})),
        "parent": parent.map(|id| serde_json::json!({"id": id})),
        "resolution": null
    }))
    .unwrap()
}

#[test]
fn maps_a_pull_request() {
    let pull_request = pull_request(&raw(), Summary::default());
    assert_eq!(pull_request.number, 12);
    assert_eq!(pull_request.author.as_deref(), Some("ana"));
    assert_eq!(pull_request.head_branch, "fix/login");
    assert_eq!(pull_request.base_branch, "main");
    assert_eq!(pull_request.state, PullRequestState::Open);
    assert_eq!(
        pull_request.url,
        "https://bitbucket.org/acme/web/pull-requests/12"
    );
}

#[test]
fn reads_every_state() {
    let mut raw = raw();
    for (state, draft, expected) in [
        ("OPEN", true, PullRequestState::Draft),
        ("MERGED", false, PullRequestState::Merged),
        ("DECLINED", false, PullRequestState::Closed),
        ("SUPERSEDED", false, PullRequestState::Closed),
    ] {
        raw.state = state.into();
        raw.draft = draft;
        assert_eq!(raw.state(), expected, "{state}");
    }
}

#[test]
fn reviewers_carry_their_votes() {
    let reviewers = reviewers(&raw());
    let pairs: Vec<_> = reviewers
        .iter()
        .map(|reviewer| (reviewer.name.as_str(), reviewer.state))
        .collect();
    assert_eq!(
        pairs,
        [
            ("bo", ReviewState::Approved),
            ("Cy Bot", ReviewState::Requested),
        ]
    );
    assert_eq!(
        voters(&raw()),
        [Reviewer {
            name: "dee".into(),
            state: ReviewState::ChangesRequested
        }]
    );
}

#[test]
fn the_author_answering_a_request_for_changes_waits_on_the_reviewer() {
    let raw = raw();
    let mut reply = comment(1, None, false, "2026-11-07T09:45:00+00:00");
    reply.user = raw.author.clone();
    let mut bot = comment(2, None, false, "2026-11-07T09:50:00+00:00");
    bot.user = Some(account("app", "CI", None));
    bot.user.as_mut().unwrap().kind = Some("app_user".into());
    let comments = [reply, bot];
    let summary = Summary {
        changes_requested: changes_requested(&raw),
        changes_requested_by: changes_requested_by(&raw),
        vote_actions: vote_actions(&raw, &[]),
        comment_actions: comment_actions(&comments),
        ..Summary::default()
    };

    assert_eq!(
        pull_request(&raw, summary.clone()).turn,
        Some(ReviewTurn::Reviewers {
            waiting_on: vec!["dee".into()],
            replied_at: "2026-11-07T09:45:00+00:00".into(),
        })
    );

    let mut early = comment(3, None, false, "2026-11-07T09:00:00+00:00");
    early.user = raw.author.clone();
    let answered_before = Summary {
        comment_actions: comment_actions(&[early]),
        ..summary
    };
    assert_eq!(
        pull_request(&raw, answered_before).turn,
        Some(ReviewTurn::Author {
            by: "dee".into(),
            ask: ReviewAsk::ChangesRequested,
            at: "2026-11-07T09:30:00+00:00".into(),
        })
    );
}

#[test]
fn a_vote_is_dated_by_the_activity_log_over_the_last_comment() {
    let raw = raw();
    let activity: Vec<RawActivity> = serde_json::from_str(
            r#"[
                {"comment": {"id": 9}},
                {"changes_requested": {"date": "2026-11-07T09:50:00+00:00", "user": {"nickname": "dee"}}},
                {"changes_requested": {"date": "2026-11-07T08:00:00+00:00", "user": {"nickname": "dee"}}}
            ]"#,
        )
        .unwrap();
    let mut reply = comment(1, None, false, "2026-11-07T09:45:00+00:00");
    reply.user = raw.author.clone();
    let summary = Summary {
        changes_requested_by: changes_requested_by(&raw),
        vote_actions: vote_actions(&raw, &activity),
        comment_actions: comment_actions(&[reply]),
        ..Summary::default()
    };

    assert_eq!(
        pull_request(&raw, summary).turn,
        Some(ReviewTurn::Author {
            by: "dee".into(),
            ask: ReviewAsk::ChangesRequested,
            at: "2026-11-07T09:50:00+00:00".into(),
        })
    );
}

#[test]
fn a_vote_for_changes_marks_the_pull_request() {
    let mut raw = raw();
    assert!(changes_requested(&raw));
    raw.participants
        .retain(|participant| participant.state.as_deref() != Some("changes_requested"));
    assert!(!changes_requested(&raw));
}

#[test]
fn later_reruns_of_a_check_win() {
    let statuses: Vec<RawStatus> = serde_json::from_str(
        r#"[
                {"key": "build", "name": "Build", "state": "FAILED", "url": null},
                {"key": "lint", "name": null, "state": "SUCCESSFUL", "url": null},
                {"key": "build", "name": "Build", "state": "INPROGRESS", "url": "https://ci/1"}
            ]"#,
    )
    .unwrap();
    let checks = checks(&statuses);
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].state, ChecksState::Pending);
    assert_eq!(checks[1].name, "lint");
    assert_eq!(checks_state(&checks), Some(ChecksState::Pending));
    assert_eq!(checks_state(&[]), None);
}

#[test]
fn groups_comments_on_code_and_on_the_whole_pull_request_into_threads() {
    let mut resolved = comment(5, None, true, "2026-11-07T08:00:00+00:00");
    resolved.resolution = Some(serde_json::json!({"type": "comment_resolution"}));
    let comments = vec![
        comment(1, None, true, "2026-11-07T07:00:00+00:00"),
        comment(3, Some(2), true, "2026-11-07T07:20:00+00:00"),
        comment(2, Some(1), true, "2026-11-07T07:10:00+00:00"),
        comment(4, None, false, "2026-11-07T07:30:00+00:00"),
        resolved,
    ];
    let threads = review_threads(&comments, "");
    assert_eq!(threads.len(), 3);
    assert_eq!(threads[0].id, "1");
    assert_eq!(threads[0].path.as_deref(), Some("src/a.rs"));
    assert_eq!(threads[0].line, Some(4));
    let bodies: Vec<_> = threads[0]
        .comments
        .iter()
        .map(|c| (c.id.as_str(), c.body.as_str()))
        .collect();
    assert_eq!(
        bodies,
        [("1", "comment 1"), ("2", "comment 2"), ("3", "comment 3")]
    );
    assert_eq!(
        (threads[1].id.as_str(), threads[1].path.as_deref()),
        ("4", None)
    );
    assert!(threads[2].resolved);
    assert_eq!(unresolved_threads(&comments, Some("ana")), 2);
    assert_eq!(unresolved_threads(&comments, Some("Bo")), 0);
}

#[test]
fn the_author_s_own_notes_show_but_wait_for_nobody_and_apps_reports_do_not() {
    let mut bot = comment(1, None, false, "2026-11-07T07:00:00+00:00");
    bot.user =
        serde_json::from_value(serde_json::json!({"display_name": "Scanner", "type": "app_user"}))
            .unwrap();
    let mut note = comment(2, None, false, "2026-11-07T07:10:00+00:00");
    note.user = serde_json::from_value(serde_json::json!({"nickname": "ana"})).unwrap();
    let mut answered = comment(3, None, false, "2026-11-07T07:20:00+00:00");
    answered.user = note.user.clone();
    let mut inline_note = comment(5, None, true, "2026-11-07T07:40:00+00:00");
    inline_note.user = note.user.clone();
    let mut inline_bot = comment(6, None, true, "2026-11-07T07:50:00+00:00");
    inline_bot.user = bot.user.clone();
    let comments = vec![
        bot,
        note,
        answered,
        comment(4, Some(3), false, "2026-11-07T07:30:00+00:00"),
        inline_note,
        inline_bot,
    ];
    let threads = review_threads(&comments, "");
    let ids: Vec<_> = threads.iter().map(|thread| thread.id.as_str()).collect();
    assert_eq!(
        ids,
        ["2", "3", "5", "6"],
        "an app's word on a line is a review"
    );
    assert_eq!(unresolved_threads(&comments, Some("ana")), 2);
}

#[test]
fn tasks_leave_out_unpublished_ones_and_keep_their_comment() {
    let raw: Vec<RawTask> = serde_json::from_str(
        r#"[
            {"id": 9, "content": {"raw": " Add a test "}, "state": "UNRESOLVED",
             "creator": {"nickname": "bo"}, "comment": {"id": 4},
             "created_on": "2026-11-07T09:00:00+00:00", "pending": false},
            {"id": 8, "content": {"raw": "Bump the version for @{557058:1}",
              "html": "<p>Bump the version for <a data-atlassian-id=\"557058:1\">@Test User</a></p>"},
             "state": "RESOLVED",
             "creator": {"nickname": "ana"}, "created_on": "2026-11-07T08:00:00+00:00"},
            {"id": 10, "content": {"raw": "Draft"}, "state": "UNRESOLVED",
             "created_on": "2026-11-07T10:00:00+00:00", "pending": true}
        ]"#,
    )
    .unwrap();
    assert_eq!(
        tasks(&raw),
        [
            PullRequestTask {
                id: "8".into(),
                body: "Bump the version for @Test User".into(),
                resolved: true,
                author: Some("ana".into()),
                comment_id: None,
                created_at: "2026-11-07T08:00:00+00:00".into(),
            },
            PullRequestTask {
                id: "9".into(),
                body: "Add a test".into(),
                resolved: false,
                author: Some("bo".into()),
                comment_id: Some("4".into()),
                created_at: "2026-11-07T09:00:00+00:00".into(),
            },
        ]
    );
}

#[test]
fn blocking_merge_checks_become_blockers() {
    let checks: Vec<RawMergeCheck> = serde_json::from_str(
        r#"[
            {"type": "pullrequest_state_check", "status": "PASSED", "required": true, "blocking": false, "state": "OPEN"},
            {"type": "current_user_permission_check", "status": "FAILED", "required": true, "blocking": true},
            {"type": "git_mergeability_check", "status": "FAILED", "required": true, "blocking": true, "reason": "conflicts"},
            {"type": "standard_merge_check", "status": "FAILED", "required": true, "blocking": true,
             "check": {"type": "standard_merge_check_definition", "kind": "minimum_approvals"},
             "requirement": {"minimum_approvals": 2}, "observed": {"approval_count": 1}},
            {"type": "standard_merge_check", "status": "FAILED", "required": true, "blocking": true,
             "check": {"kind": "resolved_tasks"}},
            {"type": "standard_merge_check", "status": "FAILED", "required": false, "blocking": false,
             "check": {"kind": "minimum_successful_builds"}},
            {"type": "custom_pre_merge_check", "status": "FAILED", "required": true, "blocking": true, "name": "Lint"}
        ]"#,
    )
    .unwrap();
    assert_eq!(git_conflicts(&checks), Some(true));
    assert_eq!(
        merge_blockers(&checks),
        [
            MergeBlocker::Permission,
            MergeBlocker::Conflicts,
            MergeBlocker::Approvals {
                required: Some(2),
                current: Some(1),
                default_reviewers: false,
            },
            MergeBlocker::OpenTasks,
            MergeBlocker::Other {
                name: Some("Lint".into())
            },
        ]
    );
}

#[test]
fn a_pull_request_already_merging_is_queued() {
    let checks: Vec<RawMergeCheck> = serde_json::from_str(
        r#"[{"type": "pullrequest_state_check", "status": "FAILED", "required": true, "blocking": true, "state": "OPEN"},
            {"type": "merge_queue_check", "status": "FAILED", "required": true, "blocking": true, "queued": true,
             "merge_queue": {"uuid": "{q}", "name": "main", "state": "ACTIVE"}}]"#,
    )
    .unwrap();
    assert_eq!(merge_blockers(&checks), [MergeBlocker::Queued]);
    assert_eq!(git_conflicts(&checks), None);
}

#[test]
fn merge_checks_read_from_a_page_with_nulls_and_named_counts() {
    let page: Page<RawMergeCheck> = serde_json::from_str(
        r#"{"size": 3, "values": [
            {"type": "git_mergeability_check", "status": "PASSED", "blocking": null, "queued": null, "reason": "clean"},
            {"type": "standard_merge_check", "status": "FAILED", "blocking": true,
             "check": {"kind": "minimum_successful_builds"},
             "requirement": {"minimum_successful_builds": 2},
             "observed": {"failed_builds": 1, "successful_builds": 0}}
        ]}"#,
    )
    .unwrap();
    assert_eq!(git_conflicts(&page.values), Some(false));
    assert_eq!(
        merge_blockers(&page.values),
        [MergeBlocker::Builds {
            required: Some(2),
            current: Some(0)
        }]
    );
}

#[test]
fn a_count_is_read_from_the_field_it_names_when_one_holds_a_number() {
    let fields = serde_json::json!({"a_total": 9, "approval_rule": "x", "approvals": 2});
    assert_eq!(number(Some(&fields), "approv"), Some(2));
    assert_eq!(number(Some(&fields), ""), Some(9));
}

#[test]
fn merge_methods_follow_what_the_branch_allows() {
    let branch = |strategies: &[&str], default: Option<&str>| Branch {
        name: "main".into(),
        merge_strategies: strategies.iter().map(|each| (*each).to_owned()).collect(),
        default_merge_strategy: default.map(str::to_owned),
    };
    assert_eq!(
        merge_methods(&branch(&[], None)),
        [
            (MergeMethod::Merge, "merge_commit"),
            (MergeMethod::Squash, "squash"),
            (MergeMethod::Rebase, "rebase_fast_forward"),
        ]
    );
    assert_eq!(
        merge_methods(&branch(
            &["squash_fast_forward", "rebase_merge", "fast_forward"],
            Some("rebase_merge")
        )),
        [
            (MergeMethod::Rebase, "rebase_merge"),
            (MergeMethod::Squash, "squash_fast_forward"),
            (MergeMethod::FastForward, "fast_forward"),
        ]
    );
    assert_eq!(
        merge_methods(&branch(&["fast_forward"], Some("fast_forward"))),
        [(MergeMethod::FastForward, "fast_forward")],
        "a branch that only fast-forwards still merges"
    );
    assert_eq!(
        merge_methods(&branch(&["squash"], Some("merge_commit"))),
        [(MergeMethod::Squash, "squash")],
        "a default the branch no longer allows is not offered"
    );
    let only_squash = branch(&["squash"], Some("squash"));
    assert_eq!(merge_strategy(&only_squash, MergeMethod::Squash), "squash");
    assert_eq!(
        merge_strategy(&only_squash, MergeMethod::Rebase),
        "rebase_fast_forward"
    );
    assert_eq!(
        merge_strategy(&branch(&[], Some("rebase_merge")), MergeMethod::Rebase),
        "rebase_merge"
    );
}

#[test]
fn the_timeline_has_general_comments_votes_and_commits_in_order() {
    let commits: Vec<RawCommit> = serde_json::from_str(
        r#"[{"hash": "abcdef123", "message": "Fix\n\nmore", "date": "2026-11-07T08:30:00+00:00",
                 "author": {"raw": "Ana <ana@example.com>"}}]"#,
    )
    .unwrap();
    let comments = vec![
        comment(1, None, true, "2026-11-07T07:00:00+00:00"),
        comment(4, None, false, "2026-11-07T10:30:00+00:00"),
    ];
    let items = timeline(&raw(), &comments, &commits);
    let kinds: Vec<_> = items
        .iter()
        .map(|item| match item {
            TimelineItem::Comment { .. } => "comment",
            TimelineItem::Review { .. } => "review",
            TimelineItem::Commit { .. } => "commit",
        })
        .collect();
    assert_eq!(kinds, ["commit", "review", "review", "comment"]);
    assert!(
        matches!(&items[3], TimelineItem::Comment { id, .. } if id == "4"),
        "a comment keeps its id to be edited from the timeline"
    );
    let TimelineItem::Commit {
        sha,
        message,
        author,
        ..
    } = &items[0]
    else {
        panic!("expected a commit");
    };
    assert_eq!((sha.as_str(), message.as_str()), ("abcdef1", "Fix"));
    assert_eq!(author.as_deref(), Some("Ana"));
}

#[test]
fn reads_the_diffstat() {
    let stats: Vec<RawDiffStat> = serde_json::from_str(
            r#"[
                {"status": "added", "lines_added": 3, "lines_removed": 0, "old": null, "new": {"path": "a.rs"}},
                {"status": "removed", "lines_added": 0, "lines_removed": 2, "old": {"path": "b.rs"}, "new": null},
                {"status": "renamed", "lines_added": 1, "lines_removed": 1, "old": {"path": "c.rs"}, "new": {"path": "d.rs"}}
            ]"#,
        )
        .unwrap();
    let files = diff_files(&stats);
    assert_eq!(files[0].status, DiffFileStatus::Added);
    assert_eq!(files[1].path, "b.rs");
    assert_eq!(files[1].status, DiffFileStatus::Deleted);
    assert_eq!(files[2].old_path.as_deref(), Some("c.rs"));
}

#[test]
fn mentions_read_as_the_names_bitbucket_renders() {
    let content: Content = serde_json::from_value(serde_json::json!({
            "raw": "@{70121:32bd} ready to review, cc @{1:unknown}",
            "html": "<p><span class=\"ap-mention\" data-atlassian-id=\"70121:32bd\">@Ana O&#39;Neil</span> ready to review, cc @{1:unknown}</p>"
        }))
        .unwrap();

    assert_eq!(
        content.readable(),
        "@Ana O'Neil ready to review, cc @{1:unknown}"
    );
}

#[test]
fn images_lose_the_attribute_list_bitbucket_adds() {
    let content: Content = serde_json::from_value(serde_json::json!({
        "raw": "error:
![](https://bitbucket.org/x/images/1-image.png){: data-layout='center' }
then `f(){:x}`"
    }))
    .unwrap();

    assert_eq!(
        content.readable(),
        "error:
![](https://bitbucket.org/x/images/1-image.png)
then `f(){:x}`"
    );
}

#[test]
fn a_comment_keeps_what_to_edit_and_whom_it_names() {
    let mut raw = comment(1, None, false, "2026-11-07T07:00:00+00:00");
    raw.content = serde_json::from_value(serde_json::json!({
        "raw": "@{7:a} see ![](https://bitbucket.org/x/images/1-image.png){: data-layout='center' }",
        "html": "<p><span data-atlassian-id=\"7:a\">@Ana Lee</span> see</p>"
    }))
    .unwrap();
    let comment = &review_threads(&[raw], "")[0].comments[0];
    assert_eq!(
        comment.body,
        "@Ana Lee see ![](https://bitbucket.org/x/images/1-image.png)"
    );
    assert_eq!(
        comment.source,
        "@Ana Lee see ![](https://bitbucket.org/x/images/1-image.png){: data-layout='center' }"
    );
    assert_eq!(comment.mentions, ["Ana Lee"]);
}

#[test]
fn the_description_names_its_mentions() {
    let mut pull_request = raw();
    pull_request.description = "for @{7:a}".into();
    pull_request.summary = Some(Content {
        raw: "for @{7:a}".into(),
        html: Some("<p>for <span data-atlassian-id=\"7:a\">@Bo</span></p>".into()),
    });

    assert_eq!(pull_request.body(), "for @Bo");
}

fn account(id: &str, display_name: &str, nickname: Option<&str>) -> User {
    User {
        uuid: None,
        account_id: Some(id.into()),
        nickname: nickname.map(Into::into),
        display_name: Some(display_name.into()),
        kind: None,
    }
}

#[test]
fn names_written_after_an_at_become_mentions_bitbucket_notifies() {
    let users = [
        account("1:a", "Ana Lee", Some("alee")),
        account("2:b", "Ana", None),
    ];

    assert_eq!(
        encode_mentions("@Ana Lee - ready, cc @alee, @ana.", &users),
        "@{1:a} - ready, cc @{1:a}, @{2:b}."
    );
}

#[test]
fn mentions_skip_code_emails_and_unknown_names() {
    let users = [account("1:a", "Ana Lee", None)];

    assert_eq!(
        encode_mentions("`@Ana Lee` me@Ana Lee.com @Ana Leeson @Nobody", &users),
        "`@Ana Lee` me@Ana Lee.com @Ana Leeson @Nobody"
    );
    assert_eq!(
        encode_mentions(
            "```\nlet said = `@Ana Lee`;\n``` and ``a ` @Ana Lee`` then @Ana Lee",
            &users
        ),
        "```\nlet said = `@Ana Lee`;\n``` and ``a ` @Ana Lee`` then @{1:a}"
    );
}
