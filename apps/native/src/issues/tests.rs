use crate::palette::Mode;
use crate::panel::SurfaceKind;
use crate::thread_header::tests::{open_thread, redraw};
use gpui_kit::{Modifiers, TestAppContext, VisualTestContext};
use hoshi_core::{
    Issue, IssueAction, IssueComment, IssueDetail, IssueMove, IssuePermissions, IssuePerson,
    IssueStage, IssueStatus, NewIssue, TrackerAccount,
};
use hoshi_engine::{ForgeError, IssueTracker};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct FakeTracker {
    acted: Mutex<Vec<IssueAction>>,
    refuses: Mutex<bool>,
    hides_people: Mutex<bool>,
}

fn status(name: &str, stage: IssueStage) -> IssueStatus {
    IssueStatus {
        name: name.into(),
        stage,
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
    fn forget_credentials(&self) {}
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
        Ok(IssueDetail {
            issue: issue(key),
            description: "It **loops** after signing in.".into(),
            description_locked: false,
            reporter: Some("Bo Diaz".into()),
            labels: vec!["web".into()],
            sprint: Some("Sprint 12".into()),
            parent: None,
            moves: vec![IssueMove {
                id: "11".into(),
                name: "Start".into(),
                to: status("In Progress", IssueStage::InProgress),
            }],
            attachments: Vec::new(),
            comments: vec![IssueComment {
                id: "1".into(),
                author: Some("Bo Diaz".into()),
                body: "Seen twice".into(),
                created_at: "2026-11-07T11:00:00Z".into(),
                internal: true,
            }],
            older_comments: 2,
            has_customer: true,
            allowed: IssuePermissions {
                comment: true,
                edit: true,
                assign: true,
            },
        })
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
    fn attachment(&self, _: &str, _: u64) -> Result<Vec<u8>, ForgeError> {
        Err(ForgeError::NotFound)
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
            to_customer: false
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
