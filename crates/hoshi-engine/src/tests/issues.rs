use super::*;
use hoshi_core::{
    Issue, IssueAction, IssueAttachment, IssueComment, IssueDetail, IssueMove, IssuePermissions,
    IssuePerson, IssueStage, IssueStatus, NewIssue, TrackerAccount,
};
use hoshi_forge::IssueTracker;

#[derive(Default)]
struct FakeTracker {
    icons: AtomicUsize,
    without_icons: Mutex<bool>,
    disconnected: Mutex<bool>,
    acted: Mutex<Vec<IssueAction>>,
    created: Mutex<Vec<NewIssue>>,
    reads: AtomicUsize,
    downloads: AtomicUsize,
    /// Holds downloads back while it is locked.
    download: Mutex<()>,
}

fn status(name: &str, stage: IssueStage) -> IssueStatus {
    IssueStatus {
        name: name.into(),
        stage,
    }
}

fn detail(key: &str) -> IssueDetail {
    IssueDetail {
        issue: Issue {
            key: key.into(),
            title: "Login loops".into(),
            url: format!("https://acme.atlassian.net/browse/{key}"),
            status: status("To Do", IssueStage::ToDo),
            kind: Some("Bug".into()),
            kind_icon: Some("10303".into()),
            priority: None,
            assignee: None,
            updated_at: "2026-11-07T10:00:00Z".into(),
        },
        description: "See ![shot.png](jira-attachment:shot.png)".into(),
        description_locked: true,
        reporter: None,
        labels: Vec::new(),
        sprint: None,
        parent: None,
        moves: vec![IssueMove {
            id: "11".into(),
            name: "Start".into(),
            to: status("In Progress", IssueStage::InProgress),
        }],
        attachments: vec![IssueAttachment {
            id: "7".into(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            bytes: 3,
        }],
        comments: vec![comment("1", None), comment("2", Some("1"))],
        older_comments: 0,
        has_customer: true,
        allowed: IssuePermissions {
            comment: true,
            edit: true,
            assign: true,
            edit_comments: true,
            delete_comments: true,
        },
    }
}

fn comment(id: &str, reply_to: Option<&str>) -> IssueComment {
    IssueComment {
        id: id.into(),
        author: Some("Bo Diaz".into()),
        body: "Which browser?".into(),
        created_at: "2026-11-07T11:00:00Z".into(),
        internal: false,
        reply_to: reply_to.map(str::to_owned),
        mine: false,
        locked: false,
    }
}

impl IssueTracker for FakeTracker {
    fn account(&self) -> Option<TrackerAccount> {
        (!*self.disconnected.lock().unwrap()).then(|| TrackerAccount {
            site: "acme.atlassian.net".into(),
            name: "Ana Lee".into(),
        })
    }
    fn forget_credentials(&self) {}
    fn projects(&self) -> Result<Vec<String>, ForgeError> {
        Ok(vec!["SHOP".into()])
    }
    fn search(&self, _: &str) -> Result<Vec<Issue>, ForgeError> {
        Ok(vec![detail("SHOP-142").issue])
    }
    fn query(&self, _: &str, _: usize) -> Result<Vec<Issue>, ForgeError> {
        Ok(Vec::new())
    }
    fn issue(&self, key: &str) -> Result<IssueDetail, ForgeError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let mut detail = detail(key);
        detail.older_comments = self.acted.lock().unwrap().len() as u32;
        Ok(detail)
    }
    fn people(&self, _: &str, _: &str) -> Result<Vec<IssuePerson>, ForgeError> {
        let person = |id: &str, name: &str| IssuePerson {
            id: id.into(),
            name: name.into(),
        };
        Ok(vec![person("a1", "Ana Lee"), person("a2", "Ana Leeds")])
    }
    fn me(&self) -> Result<IssuePerson, ForgeError> {
        Err(ForgeError::NotFound)
    }
    fn act(&self, _: &str, action: &IssueAction) -> Result<(), ForgeError> {
        self.acted.lock().unwrap().push(action.clone());
        Ok(())
    }
    fn create(&self, issue: &NewIssue) -> Result<(String, String), ForgeError> {
        self.created.lock().unwrap().push(issue.clone());
        Ok(("SHOP-143".into(), String::new()))
    }
    fn attachment(&self, _: &str, _: u64) -> Result<Vec<u8>, ForgeError> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        let _held = self.download.lock().unwrap();
        Ok(b"png".to_vec())
    }
    fn kind_icon(&self, id: &str) -> Result<Vec<u8>, ForgeError> {
        self.icons.fetch_add(1, Ordering::SeqCst);
        if *self.without_icons.lock().unwrap() {
            return Err(ForgeError::NotFound);
        }
        Ok(format!("<svg>{id}</svg>").into_bytes())
    }
}

fn connected(name: &str) -> (Harness, Arc<FakeTracker>) {
    let harness = Harness::new(
        name,
        git::tests::temp_repository(&format!("engine-{name}")),
        Store::open_in_memory().unwrap(),
        completed_turn(),
    );
    let tracker = Arc::new(FakeTracker::default());
    harness.engine.set_issue_tracker(tracker.clone());
    (harness, tracker)
}

#[test]
fn a_thread_started_on_an_issue_works_on_a_branch_named_after_it() {
    let (harness, _) = connected("issue-branch");
    let named = |branch: &str| ThreadWorkspace::NamedWorktree {
        branch: branch.into(),
    };
    git_in(&harness.root, &["branch", "SHOP-7-mine"]);

    harness
        .create_thread("a1234567-rest", named("SHOP-142-login-loops"))
        .unwrap();
    harness
        .create_thread("b1234567-rest", named("SHOP-7-mine"))
        .unwrap();

    for (id, branch, key) in [
        ("a1234567-rest", "SHOP-142-login-loops", "SHOP-142"),
        ("b1234567-rest", "SHOP-7-mine", "SHOP-7"),
    ] {
        let thread = harness.thread(id);
        assert_eq!(thread.branch.as_deref(), Some(branch));
        assert_eq!(
            git::current_branch(&thread.worktree_path.unwrap()).as_deref(),
            Some(branch)
        );
        assert_eq!(
            harness.engine.thread_issue(id).unwrap().as_deref(),
            Some(key)
        );
        assert_eq!(
            harness.engine.thread_on_issue("p", key).as_deref(),
            Some(id)
        );
    }
    assert_eq!(harness.engine.thread_issue("t").unwrap(), None);
    assert_eq!(harness.engine.thread_on_issue("p", "SHOP-14"), None);
}

#[test]
fn a_thread_takes_the_issue_its_message_links_to_and_keeps_the_first() {
    let (harness, _) = connected("issue-link");
    let issue = || harness.engine.thread_issue("t").unwrap();
    let linked = |key: &str| {
        let started = Instant::now();
        while issue().as_deref() != Some(key) {
            assert!(started.elapsed() < Duration::from_secs(10), "never linked");
            thread::sleep(Duration::from_millis(10));
        }
    };

    harness.send("t", "m1", "Like https://other.atlassian.net/browse/SHOP-9");
    harness.wait_for_turn_end();
    assert_eq!(issue(), None);
    harness.send(
        "t",
        "m2",
        "Fix [this](https://acme.atlassian.net/browse/SHOP-142).",
    );
    harness.wait_for_turn_end();
    linked("SHOP-142");
    harness.send("t", "m3", "Not https://acme.atlassian.net/browse/SHOP-8");
    harness.wait_for_turn_end();
    assert_eq!(issue().as_deref(), Some("SHOP-142"));
    assert_eq!(
        lock(&harness.engine.state).store.issue_links().unwrap(),
        [("t".to_owned(), "SHOP-142".to_owned())]
    );

    harness.engine.link_issue("t", None).unwrap();
    assert_eq!(issue(), None);
}

#[test]
fn an_issue_is_read_once_a_minute_and_its_pictures_once() {
    let (harness, tracker) = connected("issue-read");
    let engine = &harness.engine;

    let first = engine.issue("SHOP-142", false).unwrap();
    assert_eq!(first.description, "See _shot.png_");
    let started = Instant::now();
    let shown = loop {
        let shown = engine.issue("SHOP-142", false).unwrap();
        if shown.description != first.description {
            break shown;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "no picture");
        thread::sleep(Duration::from_millis(10));
    };

    let path = shown
        .description
        .strip_prefix("See ![shot.png](")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap();
    let path = path.replace("%20", " ").replace("%7E", "~");
    assert_eq!(std::fs::read(path).unwrap(), b"png");
    assert_eq!(tracker.reads.load(Ordering::SeqCst), 1);
    engine.issue("SHOP-142", true).unwrap();
    assert_eq!(tracker.reads.load(Ordering::SeqCst), 2);
    assert_eq!(tracker.downloads.load(Ordering::SeqCst), 1);
}

#[test]
fn the_icon_of_an_issues_kind_is_brought_once() {
    let (harness, tracker) = connected("issue-icon");
    let engine = &harness.engine;

    let found = engine.search_issues("").unwrap();
    let icon = found[0].kind_icon.clone().unwrap();
    assert_eq!(std::fs::read(&icon).unwrap(), b"<svg>10303</svg>");
    let shown = engine.issue("SHOP-142", false).unwrap();
    assert_eq!(shown.issue.kind_icon, Some(icon));
    engine.search_issues("").unwrap();
    assert_eq!(tracker.icons.load(Ordering::SeqCst), 1);
}

#[test]
fn an_icon_that_fails_is_not_asked_for_on_every_search() {
    let (harness, tracker) = connected("issue-no-icon");
    *tracker.without_icons.lock().unwrap() = true;
    for _ in 0..3 {
        let found = harness.engine.search_issues("").unwrap();
        assert_eq!(found[0].kind_icon, None);
    }
    assert_eq!(tracker.icons.load(Ordering::SeqCst), 1);
}

#[test]
fn a_picture_that_comes_late_never_brings_back_an_older_issue() {
    let (harness, tracker) = connected("issue-late-picture");
    let told = Arc::new(Mutex::new(Vec::new()));
    let keep = told.clone();
    lock(&harness.engine.state).notify = Arc::new(move |notification| {
        if let Notification::Issue(detail) = notification {
            keep.lock().unwrap().push(*detail);
        }
    });
    let shown = || told.lock().unwrap().clone();
    let held = tracker.download.lock().unwrap();
    harness.engine.issue("SHOP-142", false).unwrap();
    let moved = IssueAction::Move { id: "11".into() };
    harness.engine.act_on_issue("SHOP-142", &moved).unwrap();
    drop(held);

    let started = Instant::now();
    while !shown().last().unwrap().description.contains("](") {
        assert!(started.elapsed() < Duration::from_secs(10), "no picture");
        thread::sleep(Duration::from_millis(10));
    }
    let seen: Vec<u32> = shown().iter().map(|each| each.older_comments).collect();
    assert!(seen.is_sorted(), "{seen:?}");
    assert_eq!(seen.last(), Some(&1));
}

#[test]
fn an_attachments_id_never_leaves_the_folder() {
    let folder = std::env::temp_dir().join("hoshi-issue-files");
    for id in ["../up", "..\\up", "C:\\up", "/up"] {
        let mut attachment = detail("SHOP-142").attachments.remove(0);
        attachment.id = id.into();
        let file = crate::issues::file_of(&folder, &attachment);
        assert_eq!(file.parent(), Some(folder.as_path()), "{id}");
    }
}

#[test]
fn an_agent_reads_and_changes_its_threads_issue_within_its_permissions() {
    let (harness, tracker) = connected("issue-tools");
    let state = Arc::downgrade(&harness.engine.state);
    let call =
        |tool: &str, arguments: serde_json::Value| jira_tools::call(&state, "t", tool, &arguments);
    let act = |arguments: serde_json::Value| call("jira_act", arguments);
    assert!(lock(&harness.engine.state).offers_tool("t", "jira_read"));
    assert!(
        call("jira_read", serde_json::json!({}))
            .unwrap_err()
            .contains("pass `key`")
    );
    harness.engine.link_issue("t", Some("SHOP-142")).unwrap();

    let read = call("jira_read", serde_json::json!({})).unwrap();
    assert_eq!(read["key"], "SHOP-142");
    let file = read["attachments"][0]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(file).unwrap(), b"png");
    assert_eq!(read["comments"][1]["replyTo"], "1");

    let moving = |to: &str| act(serde_json::json!({ "action": "move", "to": to }));
    moving("in progress").unwrap();
    assert!(moving("Done").unwrap_err().contains("only to: In Progress"));
    let assign = |person: &str| act(serde_json::json!({ "action": "assign", "person": person }));
    assign("ana lee").unwrap();
    assert!(assign("Ana").unwrap_err().contains("Ana Leeds"));
    let comment = |customer: bool| {
        act(serde_json::json!({ "action": "comment", "body": "Done", "to_customer": customer }))
    };
    comment(false).unwrap();
    assert!(comment(true).unwrap_err().contains("answering customers"));
    let answer = |id: &str| {
        act(serde_json::json!({ "action": "comment", "body": "Firefox", "reply_to": id }))
    };
    answer("2").unwrap();
    assert!(answer("9").unwrap_err().contains("no comment `9`"));
    assert_eq!(
        *tracker.acted.lock().unwrap(),
        [
            IssueAction::Move { id: "11".into() },
            IssueAction::Assign {
                person: Some("a1".into())
            },
            IssueAction::Comment {
                body: "Done".into(),
                to_customer: false,
                reply_to: None,
            },
            IssueAction::Comment {
                body: "Firefox".into(),
                to_customer: false,
                reply_to: Some("1".into()),
            },
        ]
    );
    act(serde_json::json!({ "action": "create", "project": "SHOP", "title": "Crash", "type": "Bug" }))
        .unwrap();
    assert_eq!(
        tracker.created.lock().unwrap()[0].kind.as_deref(),
        Some("Bug")
    );

    harness
        .engine
        .dispatch(Command::ThreadAccessSet {
            thread_id: "t".into(),
            access_mode: AccessMode::AcceptEdits,
            plan_mode: true,
        })
        .unwrap();
    assert!(comment(false).unwrap_err().contains("planning"));
    *tracker.disconnected.lock().unwrap() = true;
    assert!(!lock(&harness.engine.state).offers_tool("t", "jira_read"));
}
