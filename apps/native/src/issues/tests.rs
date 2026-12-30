use crate::HoshiWindow;
use crate::palette::Mode;
use crate::panel::SurfaceKind;
use crate::thread_header::tests::{open_thread, redraw};
use gpui_kit::{
    Entity, ImageSource, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, TestAppContext,
    VisualTestContext,
};
use hoshi_core::{
    Issue, IssueAction, IssueAttachment, IssueComment, IssueDetail, IssueMove, IssuePermissions,
    IssuePerson, IssueStage, IssueStatus, NewIssue, TrackerAccount,
};
use hoshi_engine::{ForgeError, IssueTracker};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct FakeTracker {
    acted: Mutex<Vec<IssueAction>>,
    refuses: Mutex<bool>,
    hides_people: Mutex<bool>,
    without_customer: Mutex<bool>,
    /// Written in the tracker itself.
    elsewhere: Mutex<Vec<IssueComment>>,
    offline: Mutex<bool>,
}

fn status(name: &str, stage: IssueStage) -> IssueStatus {
    IssueStatus {
        name: name.into(),
        stage,
    }
}

fn comment(id: &str, reply_to: Option<&str>, author: &str) -> IssueComment {
    IssueComment {
        id: id.into(),
        author: Some(author.into()),
        body: "Seen twice".into(),
        created_at: "2026-11-07T11:00:00Z".into(),
        internal: true,
        reply_to: reply_to.map(str::to_owned),
        mine: author == "Ana Lee",
        locked: false,
    }
}

/// A PNG of one pixel.
const PIXEL: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0,
    0, 0, 58, 126, 155, 85, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 96, 0, 0, 0, 2, 0, 1, 72,
    175, 164, 113, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn picture() -> IssueAttachment {
    IssueAttachment {
        id: "7".into(),
        name: "shot.png".into(),
        mime_type: "image/png".into(),
        bytes: 9,
    }
}

fn issue(key: &str) -> Issue {
    Issue {
        key: key.into(),
        title: "Login loops".into(),
        url: format!("https://acme.atlassian.net/browse/{key}"),
        status: status("To Do", IssueStage::ToDo),
        kind: Some("Bug".into()),
        kind_icon: Some("1".into()),
        priority: Some("High".into()),
        assignee: None,
        updated_at: "2026-11-07T10:00:00Z".into(),
    }
}

impl IssueTracker for FakeTracker {
    fn account(&self) -> Option<TrackerAccount> {
        Some(TrackerAccount {
            site: "acme.atlassian.net".into(),
            name: "Ana Lee".into(),
        })
    }
    fn renewed(self: Arc<Self>) -> Arc<dyn IssueTracker> {
        self
    }
    fn projects(&self) -> Result<Vec<String>, ForgeError> {
        Ok(vec!["SHOP".into()])
    }
    fn search(&self, _: &str) -> Result<Vec<Issue>, ForgeError> {
        Ok(vec![issue("SHOP-7")])
    }
    fn query(&self, _: &str, _: usize) -> Result<Vec<Issue>, ForgeError> {
        Ok(Vec::new())
    }
    fn issue(&self, key: &str) -> Result<IssueDetail, ForgeError> {
        if *self.offline.lock().unwrap() {
            return Err(ForgeError::Network("offline".into()));
        }
        let mut comments = vec![
            comment("1", None, "Bo Diaz"),
            comment("2", Some("1"), "Ana Lee"),
        ];
        comments.extend(self.elsewhere.lock().unwrap().iter().cloned());
        Ok(IssueDetail {
            issue: issue(key),
            description: "It **loops** after signing in.".into(),
            description_locked: false,
            reporter: Some("Bo Diaz".into()),
            labels: vec!["web".into()],
            sprint: Some("Sprint 12".into()),
            parent: None,
            subtasks: Vec::new(),
            subtasks_unranked: false,
            moves: vec![IssueMove {
                id: "11".into(),
                name: "Start".into(),
                to: status("In Progress", IssueStage::InProgress),
            }],
            attachments: vec![picture()],
            comments,
            older_comments: 2,
            has_customer: !*self.without_customer.lock().unwrap(),
            allowed: IssuePermissions {
                comment: true,
                edit: true,
                assign: true,
                edit_comments: true,
                delete_comments: true,
            },
        })
    }
    fn comments(
        &self,
        key: &str,
        _: Option<&[String]>,
    ) -> Result<(Vec<IssueComment>, u32), ForgeError> {
        self.issue(key)
            .map(|detail| (detail.comments, detail.older_comments))
    }
    fn people(&self, _: &str, _: &str) -> Result<Vec<IssuePerson>, ForgeError> {
        if *self.hides_people.lock().unwrap() {
            return Err(ForgeError::RateLimited {
                retry_after_secs: 60,
            });
        }
        Ok(vec![IssuePerson {
            id: "a1".into(),
            name: "Ana Lee".into(),
        }])
    }
    fn me(&self) -> Result<IssuePerson, ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn act(&self, _: &str, action: &IssueAction) -> Result<(), ForgeError> {
        if *self.refuses.lock().unwrap() {
            return Err(ForgeError::Rejected("Comments are closed".into()));
        }
        self.acted.lock().unwrap().push(action.clone());
        Ok(())
    }
    fn create(&self, _: &NewIssue) -> Result<(String, String), ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn delete(&self, _: &str) -> Result<(), ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn attachment(&self, _: &str, _: u64) -> Result<Vec<u8>, ForgeError> {
        Ok(PIXEL.to_vec())
    }
    fn kind_icon(&self, _: &str) -> Result<Vec<u8>, ForgeError> {
        Ok(br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"/>"#.to_vec())
    }
}

fn wait_until(
    cx: &mut VisualTestContext,
    what: &str,
    done: impl Fn(&mut VisualTestContext) -> bool,
) {
    let started = Instant::now();
    loop {
        cx.executor().advance_clock(Duration::from_millis(300));
        redraw(cx);
        if done(cx) {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The header has the issue only without them.
fn hide_details(cx: &mut VisualTestContext, shown: &Entity<HoshiWindow>) {
    let details = cx.read(|cx| shown.read(cx).details.clone());
    details.update(cx, |details, cx| details.set_open(false, cx));
    redraw(cx);
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} isn't drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    redraw(cx);
}

#[gpui_kit::test]
fn the_card_sums_the_issue_up_and_the_panel_shows_and_changes_it(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    hide_details(cx, &shown);
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    assert!(cx.debug_bounds("header-issue").is_none());

    let tracker = Arc::new(FakeTracker::default());
    engine.set_issue_tracker(tracker.clone());
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    wait_until(cx, "the chip shows the issue read", |cx| {
        cx.read(|cx| issues.read(cx).shown("SHOP-142").detail.is_some())
            && cx.debug_bounds("header-issue").is_some()
    });

    click(cx, "header-issue");
    assert!(cx.debug_bounds("issue-card").is_some());
    wait_until(cx, "the icon of its kind shows", |cx| {
        cx.debug_bounds("issue-kind-icon").is_some()
    });
    click(cx, "issue-card-open");
    wait_until(cx, "the panel takes the card's place", |cx| {
        cx.debug_bounds("issue-card").is_none() && cx.debug_bounds("issue-body").is_some()
    });

    let title = cx.debug_bounds("issue-title").unwrap();
    let status = cx.debug_bounds("issue-status").unwrap();
    assert!(status.left() >= title.right());
    assert_eq!(status.center().y, title.center().y);

    let acted = || tracker.acted.lock().unwrap().clone();
    let send = |cx: &mut VisualTestContext, text: &'static str| {
        click(cx, "issue-comment-box");
        cx.simulate_input(text);
        redraw(cx);
        click(cx, "issue-comment-send");
    };
    *tracker.refuses.lock().unwrap() = true;
    send(cx, "On it");
    wait_until(cx, "the refusal shows", |cx| {
        cx.debug_bounds("issue-error").is_some()
    });
    *tracker.refuses.lock().unwrap() = false;
    click(cx, "issue-comment-send");
    wait_until(cx, "the comment kept is sent", |_| !acted().is_empty());
    assert_eq!(
        acted(),
        [IssueAction::Comment {
            body: "On it".into(),
            to_customer: false,
            reply_to: None,
        }]
    );
    wait_until(cx, "the error goes", |cx| {
        cx.debug_bounds("issue-error").is_none()
    });

    *tracker.hides_people.lock().unwrap() = true;
    click(cx, "issue-assignee");
    wait_until(cx, "the failed search says so", |cx| {
        cx.debug_bounds("issue-people-error").is_some()
    });
    *tracker.hides_people.lock().unwrap() = false;
    cx.simulate_keystrokes("escape");
    wait_until(cx, "the picker closes", |cx| {
        cx.debug_bounds("issue-people-error").is_none()
    });
    click(cx, "issue-assignee");
    wait_until(cx, "people are found", |cx| {
        cx.debug_bounds("issue-person-1").is_some()
    });
    click(cx, "issue-person-1");
    wait_until(cx, "the issue is assigned", |_| acted().len() == 2);
    assert_eq!(
        acted()[1],
        IssueAction::Assign {
            person: Some("a1".into())
        }
    );

    engine.link_issue("t", None).unwrap();
    wait_until(cx, "the chip goes with the issue", |cx| {
        cx.debug_bounds("header-issue").is_none()
    });
    let panel = cx.read(|cx| shown.read(cx).panel.clone());
    assert!(cx.read(|cx| panel.read(cx).is_open("t")));
    assert!(cx.debug_bounds("issue-body").is_none());
    panel.update(cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Issue, cx)
    });
}

#[gpui_kit::test]
fn an_issue_is_edited_and_its_comments_answered_edited_and_deleted(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    let tracker = Arc::new(FakeTracker::default());
    engine.set_issue_tracker(tracker.clone());
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    let panel = cx.read(|cx| shown.read(cx).panel.clone());
    panel.update(cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Issue, cx)
    });
    wait_until(cx, "the comments show", |cx| {
        cx.debug_bounds("comment-actions-2").is_some()
    });
    assert!(cx.debug_bounds("comment-actions-1").is_none(), "Bo's own");
    assert!(cx.debug_bounds("reply-1").is_none(), "a customer's request");

    *tracker.without_customer.lock().unwrap() = true;
    issues.update(cx, |issues, cx| issues.read("SHOP-142", true, cx));
    wait_until(cx, "the thread takes answers", |cx| {
        cx.debug_bounds("reply-1").is_some()
    });
    assert!(cx.debug_bounds("reply-2").is_none(), "one box a thread");

    let last = || tracker.acted.lock().unwrap().last().cloned();
    let sends = |cx: &mut VisualTestContext, action: IssueAction| {
        wait_until(cx, &format!("{action:?} is sent"), |_| {
            last().as_ref() == Some(&action)
        });
        wait_until(cx, "the change is over", |cx| {
            cx.read(|cx| !issues.read(cx).shown("SHOP-142").changing)
        });
    };
    let reply = IssueAction::Comment {
        body: "Firefox".into(),
        to_customer: false,
        reply_to: Some("1".into()),
    };
    *tracker.refuses.lock().unwrap() = true;
    click(cx, "reply-1");
    cx.simulate_input("Firefox");
    redraw(cx);
    let bottom = |cx: &mut VisualTestContext, name| cx.debug_bounds(name).unwrap().bottom();
    assert!(bottom(cx, "issue-reply-1-save") < bottom(cx, "issue-body"));
    click(cx, "issue-reply-1-save");
    wait_until(cx, "the refusal shows", |cx| {
        cx.debug_bounds("issue-error").is_some()
    });
    *tracker.refuses.lock().unwrap() = false;
    click(cx, "issue-reply-1-save");
    sends(cx, reply);
    assert!(cx.debug_bounds("issue-reply-1").is_none());

    click(cx, "comment-actions-2");
    click(cx, "menu-item-comment-edit");
    assert!(cx.debug_bounds("issue-edit-2").is_some());
    cx.simulate_keystrokes("escape");
    redraw(cx);
    assert!(cx.debug_bounds("issue-edit-2").is_none());
    click(cx, "comment-actions-2");
    click(cx, "menu-item-comment-edit");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("Seen once");
    let changing = |cx: &mut VisualTestContext, changing: bool| {
        issues.update(cx, |issues, cx| {
            issues.issues.get_mut("SHOP-142").unwrap().changing = changing;
            cx.notify();
        });
        redraw(cx);
    };
    changing(cx, true);
    cx.simulate_input(", lost once it is saved");
    changing(cx, false);
    click(cx, "issue-edit-2-save");
    let edit = IssueAction::EditComment {
        id: "2".into(),
        body: "Seen once".into(),
    };
    sends(cx, edit);

    click(cx, "issue-edit-description");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("Steps");
    click(cx, "issue-description-save");
    let describe = IssueAction::Edit {
        title: None,
        description: Some("Steps".into()),
    };
    sends(cx, describe);

    click(cx, "issue-edit-title");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("Login works");
    *tracker.refuses.lock().unwrap() = true;
    cx.simulate_keystrokes("enter escape");
    let refused = |cx: &mut VisualTestContext| {
        cx.read(|cx| issues.read(cx).shown("SHOP-142").error.is_some())
    };
    wait_until(cx, "the title is refused", refused);
    *tracker.refuses.lock().unwrap() = false;
    let before = tracker.acted.lock().unwrap().len();
    click(cx, "issue-comment-box");
    redraw(cx);
    assert_eq!(
        tracker.acted.lock().unwrap().len(),
        before,
        "it isn't resent"
    );
    click(cx, "issue-title");
    cx.simulate_keystrokes("enter");
    let retitle = IssueAction::Edit {
        title: Some("Login works".into()),
        description: None,
    };
    sends(cx, retitle);

    let before = tracker.acted.lock().unwrap().len();
    click(cx, "comment-actions-2");
    click(cx, "menu-item-comment-delete");
    wait_until(cx, "it asks first", |cx| {
        cx.debug_bounds("hoshi-dialog-popup-0").is_some()
    });
    assert_eq!(tracker.acted.lock().unwrap().len(), before);
    let keystroke = Keystroke::parse("enter").unwrap();
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
    sends(cx, IssueAction::DeleteComment { id: "2".into() });
}

#[gpui_kit::test]
fn what_is_written_in_the_tracker_shows_without_asking_for_it(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    hide_details(cx, &shown);
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    let tracker = Arc::new(FakeTracker::default());
    engine.set_issue_tracker(tracker.clone());
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    wait_until(cx, "the chip shows", |cx| {
        cx.debug_bounds("header-issue").is_some()
    });
    let comments = |cx: &mut VisualTestContext| {
        cx.read(|cx| {
            let shown = issues.read(cx).shown("SHOP-142");
            assert_eq!(shown.error, None);
            shown.detail.map_or(0, |detail| detail.comments.len())
        })
    };
    let write = |id: &str| {
        let written = comment(id, Some("1"), "Bo Diaz");
        tracker.elsewhere.lock().unwrap().push(written);
    };
    wait_until(cx, "the issue is read", |cx| comments(cx) == 2);

    cx.deactivate_window();
    write("3");
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(comments(cx), 2, "nothing is asked with hoshi behind");
    cx.update(|window, _| window.activate_window());
    wait_until(cx, "coming back shows it", |cx| comments(cx) == 3);

    let panel = cx.read(|cx| shown.read(cx).panel.clone());
    panel.update(cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Issue, cx)
    });
    wait_until(cx, "the panel shows", |cx| {
        cx.debug_bounds("issue-body").is_some()
    });
    let below = |cx: &mut VisualTestContext, above: &'static str, below: &'static str| {
        let top = |cx: &mut VisualTestContext, id| cx.debug_bounds(id).unwrap().top();
        top(cx, above) < top(cx, below)
    };
    let mut answer = comment("4", None, "Ana Lee");
    answer.body = "See ![shot.png](jira-attachment:shot.png)".into();
    tracker.elsewhere.lock().unwrap().push(answer);
    wait_until(cx, "the panel in view keeps up", |cx| {
        comments(cx) == 4 && cx.debug_bounds("comment-actions-4").is_some()
    });
    assert!(below(cx, "issue-comment-box", "comment-actions-4"));
    assert!(below(cx, "comment-actions-4", "comment-actions-2"));
    click(cx, "issue-sort");
    assert!(below(cx, "comment-actions-2", "comment-actions-4"));
    assert!(
        below(cx, "issue-comment-box", "comment-actions-2"),
        "it stays put"
    );

    let kept = ImageSource::from(engine.issue_file(&issue("SHOP-142"), &picture()));
    wait_until(cx, "the picture is drawn", |cx| {
        cx.read(|cx| kept.is_asset_cached(cx))
    });

    *tracker.offline.lock().unwrap() = true;
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(comments(cx), 4, "what was read stays");

    panel.update(cx, |panel, cx| {
        let tab = panel.surfaces("t").unwrap().active().unwrap().id.clone();
        panel.close_surface("t", &tab, cx)
    });
    wait_until(cx, "the picture goes with the panel", |cx| {
        cx.read(|cx| !kept.is_asset_cached(cx))
    });
}

#[gpui_kit::test]
fn what_the_account_before_read_is_let_go_however_late_it_arrives(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    engine.set_issue_tracker(Arc::new(FakeTracker::default()));
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    let read = |cx: &mut VisualTestContext| cx.read(|cx| issues.read(cx).shown("SHOP-142").detail);
    wait_until(cx, "the issue is read", |cx| read(cx).is_some());

    let current = read(cx).unwrap();
    let mut other = current.clone();
    other.description = "Of another account".into();
    issues.update(cx, |issues, cx| {
        issues.account_number = 2;
        issues.told(1, other.clone(), cx);
    });
    assert_eq!(read(cx), Some(current));
    issues.update(cx, |issues, cx| {
        issues.told(2, other.clone(), cx);
        issues.connected(1, None, cx);
        assert!(issues.account().is_some(), "an older answer came last");
    });
    assert_eq!(read(cx), Some(other));
}

#[gpui_kit::test]
fn what_is_written_about_an_issue_waits_while_another_thread_shows(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    let tracker = Arc::new(FakeTracker::default());
    *tracker.offline.lock().unwrap() = true;
    engine.set_issue_tracker(tracker.clone());
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    let read = |cx: &mut VisualTestContext| {
        cx.read(|cx| {
            let shown = issues.read(cx).shown("SHOP-142");
            (shown.detail.is_some(), shown.error.is_some())
        })
    };
    wait_until(cx, "the first read fails", |cx| read(cx) == (false, true));
    let panel = cx.read(|cx| shown.read(cx).panel.clone());
    panel.update(cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Issue, cx)
    });
    *tracker.offline.lock().unwrap() = false;
    wait_until(cx, "it is read once the connection is back", |cx| {
        read(cx) == (true, false) && cx.debug_bounds("issue-comment-box").is_some()
    });

    click(cx, "issue-comment-box");
    cx.simulate_input("Half a thought");
    redraw(cx);
    engine
        .dispatch(hoshi_core::Command::ThreadCreate {
            thread_id: "u".into(),
            project_id: Some("p".into()),
            title: "another".into(),
            workspace: hoshi_core::ThreadWorkspace::Local,
            provider: hoshi_core::default_provider(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: hoshi_core::AccessMode::default(),
            plan_mode: false,
        })
        .unwrap();
    wait_until(cx, "the other thread is there", |cx| {
        cx.read(|cx| workspace.read(cx).model.thread("u").is_some())
    });
    panel.update(cx, |panel, cx| {
        panel.open_surface("u", SurfaceKind::Diff, cx)
    });
    let away = |cx: &mut VisualTestContext| {
        workspace.update(cx, |workspace, cx| workspace.open_thread("u", cx));
        wait_until(cx, "the panel goes", |cx| {
            cx.debug_bounds("issue-comment-box").is_none()
        });
    };
    let back = |cx: &mut VisualTestContext| {
        workspace.update(cx, |workspace, cx| workspace.open_thread("t", cx));
        wait_until(cx, "the panel comes back", |cx| {
            cx.debug_bounds("issue-comment-box").is_some()
        });
    };
    away(cx);
    assert_eq!(
        cx.read(|cx| issues.read(cx).draft("SHOP-142").comment),
        "Half a thought"
    );
    back(cx);
    click(cx, "issue-comment-send");
    wait_until(cx, "what was kept is sent", |_| {
        !tracker.acted.lock().unwrap().is_empty()
    });
    assert_eq!(
        tracker.acted.lock().unwrap()[0],
        IssueAction::Comment {
            body: "Half a thought".into(),
            to_customer: false,
            reply_to: None,
        }
    );
    away(cx);
    assert_eq!(
        cx.read(|cx| issues.read(cx).draft("SHOP-142")),
        super::Draft::default(),
        "what was sent isn't kept"
    );
}

#[gpui_kit::test]
fn picking_an_issue_starts_its_thread_once_with_the_ask_written(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    engine.set_issue_tracker(Arc::new(FakeTracker::default()));
    let root = cx.read(|cx| {
        workspace
            .read(cx)
            .model
            .project("p")
            .unwrap()
            .workspace_root
            .clone()
    });
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Test User"],
        &["config", "user.email", "test@example.com"],
        &["commit", "-q", "--allow-empty", "-m", "first"],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    let pick = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            shown.update(cx, |shown, cx| shown.open_palette(Mode::Issues, window, cx))
        });
        let (palette, open) = (shown.clone(), workspace.clone());
        let before = cx.read(|cx| open.read(cx).open_thread_id(cx));
        wait_until(cx, "the issue is found", |cx| {
            cx.read(|cx| {
                let palette = palette.read(cx).palette.as_ref().unwrap().0.read(cx);
                palette.entry_keys(cx) == ["issue:SHOP-7"]
            })
        });
        cx.simulate_input("x");
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes("tab");
        redraw(cx);
        let idle = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                let palette = shown.read(cx).palette.as_ref().unwrap().0.read(cx);
                (palette.is_busy(), palette.is_searching_issues())
            })
        };
        assert_eq!(idle(cx), (false, true), "it answers the query before");
        wait_until(cx, "the search answers", |cx| idle(cx) == (false, false));
        cx.simulate_keystrokes("enter");
        wait_until(cx, "the thread opens", |cx| {
            cx.read(|cx| shown.read(cx).palette.is_none())
        });
        (before, cx.read(|cx| workspace.read(cx).open_thread_id(cx)))
    };

    let (before, started) = pick(cx);
    assert_eq!(before.as_deref(), Some("t"));
    let started = started.unwrap();
    assert_ne!(started, "t");
    let (branch, written) = cx.read(|cx| {
        let workspace = workspace.read(cx);
        let thread = workspace.model.thread(&started).unwrap();
        (
            thread.branch.clone(),
            workspace.drafts.get(&started).cloned(),
        )
    });
    assert_eq!(branch.as_deref(), Some("SHOP-7-login-loops"));
    assert!(written.unwrap().blocks[0].text.contains("SHOP-7"));
    assert_eq!(
        engine.thread_issue(&started).unwrap().as_deref(),
        Some("SHOP-7")
    );

    workspace.update(cx, |workspace, cx| workspace.open_thread("t", cx));
    redraw(cx);
    assert_eq!(pick(cx).1, Some(started));
}

#[gpui_kit::test]
fn a_watched_issue_shows_in_the_details_or_else_in_the_header(cx: &mut TestAppContext) {
    let (mut cx, shown) = open_thread(cx);
    let cx = &mut cx;
    let workspace = cx.read(|cx| shown.read(cx).workspace.clone());
    let engine = cx.read(|cx| workspace.read(cx).engine.clone());
    engine.set_issue_tracker(Arc::new(FakeTracker::default()));
    engine.link_issue("t", Some("SHOP-142")).unwrap();
    let issues = cx.read(|cx| workspace.read(cx).issues.clone());
    let details = cx.read(|cx| shown.read(cx).details.clone());
    issues.update(cx, |issues, cx| issues.reload_account(cx));
    let open = |cx: &mut VisualTestContext, open: bool| {
        details.update(cx, |details, cx| details.set_open(open, cx));
        redraw(cx);
        assert_eq!(cx.read(|cx| details.read(cx).shows_card(cx)), open);
    };
    let watch = |cx: &mut VisualTestContext, key: &str| {
        issues.update(cx, |issues, cx| {
            issues.watched.insert("t".into(), key.into());
            issues.read(key, false, cx);
        });
        redraw(cx);
    };
    open(cx, true);
    wait_until(cx, "the details show the issue", |cx| {
        cx.debug_bounds("details-issue").is_some()
    });
    assert!(cx.debug_bounds("header-issue").is_none());
    assert!(cx.debug_bounds("issue-watching").is_none());

    watch(cx, "SHOP-142");
    let row = cx.debug_bounds("details-issue").unwrap();
    let mark = cx.debug_bounds("issue-watching").unwrap();
    assert!(row.contains(&mark.center()));
    assert!(cx.debug_bounds("details-watched-issue").is_none());

    watch(cx, "SHOP-7");
    let other = cx.debug_bounds("details-watched-issue").unwrap();
    let mark = cx.debug_bounds("issue-watching").unwrap();
    assert!(other.contains(&mark.center()));
    wait_until(cx, "the other issue is read", |cx| {
        cx.read(|cx| issues.read(cx).shown("SHOP-7").detail.is_some())
    });

    open(cx, false);
    assert!(cx.debug_bounds("details-issue").is_none());
    assert!(cx.debug_bounds("header-issue").is_some());
    let chip = cx.debug_bounds("header-watched-issue").unwrap();
    let mark = cx.debug_bounds("issue-watching").unwrap();
    assert!(chip.contains(&mark.center()));

    open(cx, true);
    click(cx, "details-watched-issue");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://acme.atlassian.net/browse/SHOP-7")
    );
    click(cx, "details-issue");
    wait_until(cx, "the panel shows the thread's issue", |cx| {
        cx.debug_bounds("issue-body").is_some()
    });

    issues.update(cx, |issues, cx| issues.reload_account(cx));
    wait_until(cx, "what the engine doesn't watch goes", |cx| {
        cx.debug_bounds("issue-watching").is_none()
    });
}
