use super::ThreadDetails;
use crate::m;
use crate::state::{self, Workspace};
use gpui_kit::ClipboardItem;
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement as _, Point,
    Render, Styled as _, TestAppContext, VisualTestContext, Window, WindowBounds, WindowOptions,
    div, px, size,
};
use hoshi_core::{AccessMode, Command, Editor, GitAction, GitActionRequest, ThreadWorkspace};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Chat {
    details: Entity<ThreadDetails>,
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toggle = self
            .details
            .update(cx, |details, cx| details.header_toggle(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().h_10().flex().child(toggle))
            .child(div().relative().flex_1().child(self.details.clone()))
    }
}

struct Harness {
    cx: VisualTestContext,
    details: Entity<ThreadDetails>,
}

fn git(dir: &Path, args: &[&str]) {
    let status = Process::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn repository(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hoshi-native-{name}-{}", uuid::Uuid::new_v4()));
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["config", "user.name", "hoshi"]);
    git(&project, &["config", "user.email", "hoshi@example.com"]);
    std::fs::write(project.join("notes.txt"), "one\ntwo\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    git(&project, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(project.join("notes.txt"), "one\nthree\nfour\n").unwrap();
    dir
}

fn harness(cx: &mut TestAppContext, name: &str, width: f32) -> Harness {
    cx.executor().allow_parking();
    let dir = repository(name);
    let (notify, notifications) = state::channel();
    let engine = Arc::new(hoshi_engine::Engine::open(&dir.join("home"), notify).unwrap());
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "project".into(),
            workspace_root: dir.join("project").to_string_lossy().into_owned(),
        })
        .unwrap();
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "t".into(),
            project_id: Some("p".into()),
            title: "thread".into(),
            workspace: ThreadWorkspace::Local,
            provider: hoshi_core::default_provider(),
            model: None,
            effort: None,
            fast_mode: false,
            ultracode: false,
            access_mode: AccessMode::default(),
            plan_mode: false,
        })
        .unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        hoshi_ui::DialogLayer::init(cx);
        hoshi_ui::theme::apply(ThemeMode::Dark, cx);
    });
    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(engine, notifications, cx)));
    workspace.update(cx, |workspace, cx| {
        workspace.settings_path = Some(dir.join("home").join("settings.json"));
        workspace.open_thread("t", cx)
    });
    let (window, details) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(width), px(600.)),
            })),
            ..Default::default()
        };
        let mut details = None;
        let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
            let shown = cx.new(|cx| ThreadDetails::new(workspace.clone(), window, cx));
            details = Some(shown.clone());
            cx.new(|_| Chat { details: shown })
        })
        .unwrap();
        (window, details.unwrap())
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    redraw(&mut cx);
    Harness { cx, details }
}

fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }
}

fn wait_for(h: &mut Harness, what: &str, done: impl Fn(&ThreadDetails) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        redraw(&mut h.cx);
        if h.details.read_with(&h.cx, |details, _| done(details)) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
fn the_card_shows_the_checkout_of_a_wide_chat(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-card", 1200.);
    wait_for(&mut h, "the checkout", |details| {
        details.changes.contains_key("t") && details.statuses.contains_key("t")
    });

    let card =
        h.cx.debug_bounds("thread-details-card")
            .expect("the card shows");
    assert_eq!(card.size.width, px(super::CARD_WIDTH));
    assert!(card.origin.x > px(800.), "card: {card:?}");
    h.details.read_with(&h.cx, |details, _| {
        assert!(details.is_inline());
        let changes = &details.changes["t"];
        assert_eq!(
            (changes.files, changes.additions, changes.deletions),
            (1, 2, 1)
        );
        let status = &details.statuses["t"];
        assert_eq!(status.branch.as_deref(), Some("feature"));
        assert!(status.has_changes);
    });
}

#[gpui_kit::test]
fn the_editor_menu_drops_under_its_whole_row(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-editor-menu", 1200.);
    h.details.update(&mut h.cx, |details, cx| {
        details.editors = Some(vec![Editor::Vscode, Editor::FileManager]);
        details.set_open(true, cx);
    });
    redraw(&mut h.cx);

    let row =
        h.cx.debug_bounds("details-editor-row")
            .expect("the editor row shows");
    let arrow =
        h.cx.debug_bounds("details-editor-arrow")
            .expect("the arrow shows");
    h.cx.simulate_click(arrow.center(), Modifiers::default());
    redraw(&mut h.cx);

    let menu = h.cx.debug_bounds("popover-popup").expect("the menu opens");
    assert_eq!(menu.origin.x, row.origin.x, "menu: {menu:?}, row: {row:?}");
    assert_eq!(
        menu.size.width, row.size.width,
        "menu: {menu:?}, row: {row:?}"
    );
    assert!(
        menu.origin.y >= row.bottom(),
        "menu: {menu:?}, row: {row:?}"
    );
}

#[gpui_kit::test]
fn the_git_menu_drops_under_the_whole_branch_row(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-git-menu-width", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });

    let row =
        h.cx.debug_bounds("details-branch-row")
            .expect("the branch row shows");
    let arrow =
        h.cx.debug_bounds("details-git-arrow")
            .expect("the git menu's arrow shows");
    h.cx.simulate_click(arrow.center(), Modifiers::default());
    redraw(&mut h.cx);

    let menu = h.cx.debug_bounds("popover-popup").expect("the menu opens");
    assert_eq!(menu.origin.x, row.origin.x, "menu: {menu:?}, row: {row:?}");
    assert_eq!(
        menu.size.width, row.size.width,
        "menu: {menu:?}, row: {row:?}"
    );
    assert!(
        menu.origin.y >= row.bottom(),
        "menu: {menu:?}, row: {row:?}"
    );
}

#[gpui_kit::test]
fn the_branch_is_copied_from_its_menu_though_git_actions_are_not_known(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-copy-branch", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: Some("feature".into()),
        });
        cx.notify();
    });
    h.details.update(&mut h.cx, |details, cx| {
        details.statuses.remove("t");
        cx.notify();
    });
    redraw(&mut h.cx);
    for selector in ["details-git-arrow", "menu-item-details-git-copy-branch"] {
        let bounds = h.cx.debug_bounds(selector).expect(selector);
        h.cx.simulate_click(bounds.center(), Modifiers::default());
        redraw(&mut h.cx);
    }
    let copied = h.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("feature"));
}

#[gpui_kit::test]
fn linking_from_the_branch_menu_rejects_clipboard_text_without_a_pr_url(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-link-pr", 1200.);
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: Some("feature".into()),
        });
        cx.write_to_clipboard(ClipboardItem::new_string("plain text".into()));
        cx.notify();
    });
    redraw(&mut h.cx);
    for selector in ["details-git-arrow", "menu-item-details-git-link"] {
        let bounds = h.cx.debug_bounds(selector).expect(selector);
        h.cx.simulate_click(bounds.center(), Modifiers::default());
        redraw(&mut h.cx);
    }
    wait_for(&mut h, "invalid PR link", |details| {
        details.error == Some(m::invalid_pr_link())
    });
}

#[gpui_kit::test]
fn closing_the_card_holds_for_that_thread_only_and_across_restarts(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-closed", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    assert!(h.cx.debug_bounds("thread-details-card").is_some());

    h.details
        .update(&mut h.cx, |details, cx| details.toggle(cx));
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_none());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_some());

    workspace.update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_none());

    let home = workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .settings_path
            .clone()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    });
    let closed = super::prefs::load(&home).closed_threads;
    assert_eq!(closed.into_iter().collect::<Vec<_>>(), vec!["t".to_owned()]);
    let reopened =
        h.cx.update(|window, cx| cx.new(|cx| ThreadDetails::new(workspace.clone(), window, cx)));
    assert!(!reopened.read_with(&h.cx, |details, cx| details.is_open(cx)));
}

#[gpui_kit::test]
fn a_narrow_chat_shows_the_details_from_a_popover(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-narrow", 700.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    redraw(&mut h.cx);

    assert!(!h.details.read_with(&h.cx, |details, _| details.is_inline()));
    assert!(h.cx.debug_bounds("thread-details-card").is_none());

    h.details.update(&mut h.cx, |details, cx| {
        details.popover_open = true;
        cx.notify();
    });
    wait_for(&mut h, "the checkout", |details| {
        details.changes.contains_key("t")
    });
    assert!(h.cx.debug_bounds("popover-popup").is_some());
}

#[gpui_kit::test]
fn the_git_action_commits_and_says_so_in_place_of_the_button(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-commit", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    let quick = h.details.read_with(&h.cx, |details, _| {
        super::git::quick_action(&details.statuses["t"], false)
    });
    assert_eq!(quick.action, GitAction::Commit);

    let request = GitActionRequest {
        message: Some("Note three and four".into()),
        ..h.details
            .read_with(&h.cx, |details, _| details.quick_request(quick.action))
    };
    h.details.update_in(&mut h.cx, |details, window, cx| {
        details.run_git("t".into(), request, window, cx)
    });
    wait_for(&mut h, "the commit", |details| {
        details.done.contains_key("t")
    });
    wait_for(&mut h, "a clean checkout", |details| {
        details
            .statuses
            .get("t")
            .is_some_and(|status| !status.has_changes)
    });

    h.details.read_with(&h.cx, |details, _| {
        let done = &details.done["t"];
        assert!(done.commit.is_some());
        assert_eq!(done.subject.as_deref(), Some("Note three and four"));
        assert!(details.running.is_empty());
    });
}

#[gpui_kit::test]
fn the_main_git_action_waits_a_moment_in_which_it_can_be_undone(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-undo", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    let press = |h: &mut Harness| {
        h.details.update_in(&mut h.cx, |details, window, cx| {
            let quick = super::git::quick_action(&details.statuses["t"], false);
            let request = GitActionRequest {
                message: Some("Note three and four".into()),
                ..details.quick_request(quick.action)
            };
            details.start_git(request, Some(quick.label), window, cx)
        });
        redraw(&mut h.cx);
    };

    press(&mut h);
    assert!(h.cx.debug_bounds("details-git-pending").is_some());
    let undo =
        h.cx.debug_bounds("details-git-undo")
            .expect("the undo button shows");
    h.cx.simulate_click(undo.center(), Modifiers::default());
    h.cx.executor().advance_clock(super::UNDO_FOR);
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-git-pending").is_none());
    h.details.read_with(&h.cx, |details, _| {
        assert!(details.pending_git.is_empty());
        assert!(details.running.is_empty() && details.done.is_empty());
        assert!(details.statuses["t"].has_changes, "nothing was committed");
    });

    press(&mut h);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: "2026-11-16T10:00:00Z".into(),
            model: None,
        });
        cx.notify();
    });
    h.cx.executor().advance_clock(super::UNDO_FOR);
    redraw(&mut h.cx);
    h.details.read_with(&h.cx, |details, _| {
        assert!(details.pending_git.is_empty() && details.running.is_empty());
        assert!(details.error.is_some(), "it says why it didn't run");
        assert!(
            details.statuses["t"].has_changes,
            "a turn started: nothing ran"
        );
    });
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::TurnCompleted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            outcome: hoshi_core::TurnOutcome::Completed,
            at: "2026-11-16T10:01:00Z".into(),
        });
        cx.notify();
    });

    press(&mut h);
    let arrow =
        h.cx.debug_bounds("details-git-arrow")
            .expect("the git menu's arrow shows");
    h.cx.simulate_click(arrow.center(), Modifiers::default());
    redraw(&mut h.cx);
    let commit =
        h.cx.debug_bounds("menu-item-details-git-commit")
            .expect("the commit item shows");
    h.cx.simulate_click(commit.center(), Modifiers::default());
    redraw(&mut h.cx);
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.pending_git.contains_key("t")),
        "the menu's actions wait for the one counting down"
    );

    h.cx.executor().advance_clock(super::UNDO_FOR);
    wait_for(&mut h, "the commit", |details| {
        details.done.contains_key("t")
    });
    assert!(h.cx.debug_bounds("details-git-pending").is_none());
}

#[gpui_kit::test]
fn a_waiting_push_asks_again_if_the_checkout_moved_to_the_default_branch(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-undo-default", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    h.details.update_in(&mut h.cx, |details, window, cx| {
        let request = GitActionRequest {
            action: GitAction::CommitPush,
            message: Some("Note three and four".into()),
            ..details.quick_request(GitAction::CommitPush)
        };
        details.start_git(request, Some(super::git::Label::CommitPush), window, cx)
    });
    let project = h.details.read_with(&h.cx, |details, cx| {
        details
            .workspace
            .read(cx)
            .model
            .project("p")
            .map(|project| PathBuf::from(&project.workspace_root))
            .unwrap()
    });
    git(&project, &["checkout", "-q", "main"]);

    h.cx.executor().advance_clock(super::UNDO_FOR);
    wait_for(&mut h, "the fresh checkout", |details| {
        details.pending_git.is_empty() && details.statuses["t"].branch.as_deref() == Some("main")
    });
    std::thread::sleep(Duration::from_millis(300));
    redraw(&mut h.cx);
    h.details.read_with(&h.cx, |details, _| {
        assert!(details.running.is_empty() && details.done.is_empty());
        assert!(
            details.statuses["t"].has_changes,
            "on main it asks first instead of committing and pushing"
        );
    });
}

#[gpui_kit::test]
fn a_waiting_git_action_that_cannot_read_the_checkout_does_not_run(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-undo-unread", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    h.details.update_in(&mut h.cx, |details, window, cx| {
        let request = GitActionRequest {
            action: GitAction::CommitPush,
            message: Some("Note three and four".into()),
            ..details.quick_request(GitAction::CommitPush)
        };
        details.start_git(request, Some(super::git::Label::CommitPush), window, cx)
    });
    let project = h.details.read_with(&h.cx, |details, cx| {
        details
            .workspace
            .read(cx)
            .model
            .project("p")
            .map(|project| PathBuf::from(&project.workspace_root))
            .unwrap()
    });
    std::fs::rename(project.join(".git"), project.join(".git-away")).unwrap();

    h.cx.executor().advance_clock(super::UNDO_FOR);
    wait_for(&mut h, "the countdown to end", |details| {
        details.pending_git.is_empty()
    });
    h.details.read_with(&h.cx, |details, _| {
        assert!(details.running.is_empty() && details.done.is_empty());
        assert!(details.error.is_some(), "it says why it didn't run");
    });
    std::fs::rename(project.join(".git-away"), project.join(".git")).unwrap();
    assert!(
        Process::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&project)
            .output()
            .is_ok_and(|output| !output.stdout.is_empty()),
        "nothing was committed"
    );
}

#[gpui_kit::test]
fn a_disabled_git_action_says_why_on_hover(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-git-why", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    let arrow =
        h.cx.debug_bounds("details-git-arrow")
            .expect("the git menu's arrow shows");
    h.cx.simulate_click(arrow.center(), Modifiers::default());
    redraw(&mut h.cx);

    let push =
        h.cx.debug_bounds("menu-item-details-git-push")
            .expect("the push item shows");
    h.cx.simulate_mouse_move(push.center(), None, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.executor().advance_clock(Duration::from_millis(700));
    redraw(&mut h.cx);
    let tooltip = h.cx.debug_bounds("tooltip").expect("the reason shows");
    assert!(
        tooltip.right() <= push.left(),
        "tooltip: {tooltip:?}, item: {push:?}"
    );
}

#[gpui_kit::test]
fn many_done_agents_stay_in_their_menu(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-many-agents", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let open = workspace
        .read_with(&h.cx, |workspace, _| workspace.open.clone())
        .expect("the thread is open");
    let deadline = Instant::now() + Duration::from_secs(30);
    while open.read_with(&h.cx, |thread, _| thread.loading) {
        assert!(Instant::now() < deadline, "timed out loading the thread");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
    let count = 50;
    open.update(&mut h.cx, |thread, cx| {
        for index in 0..count {
            thread.items.push(hoshi_core::ThreadItem {
                id: format!("call-{index}"),
                thread_id: "t".into(),
                created_at: "2026-11-13T10:00:00Z".into(),
                content: hoshi_core::ItemContent::ToolCall {
                    name: "Agent".into(),
                    input: r#"{"description":"Look around","subagent_type":"Explore"}"#.into(),
                    output: Some("done".into()),
                    is_error: false,
                    detail: None,
                    output_omitted: false,
                    interrupted: false,
                },
            });
        }
        cx.notify();
    });
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    redraw(&mut h.cx);

    let rows = |h: &mut Harness| {
        (0..count)
            .filter(|index| {
                h.cx.debug_bounds(Box::leak(
                    format!("details-agent-call-{index}").into_boxed_str(),
                ))
                .is_some()
            })
            .count()
    };
    assert_eq!(rows(&mut h), 0, "done agents get no row of their own");
    assert!(h.cx.debug_bounds("details-agents-list").is_none());

    let done =
        h.cx.debug_bounds("details-agents-done")
            .expect("the count of the done agents shows");
    h.cx.simulate_click(done.center(), Modifiers::default());
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("menu-item-details-agent-option-call-0")
            .is_some(),
        "the menu lists the previous agents"
    );
}

#[gpui_kit::test]
fn each_running_agent_gets_a_row_in_a_list_that_scrolls(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-running-agents", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let open = workspace
        .read_with(&h.cx, |workspace, _| workspace.open.clone())
        .expect("the thread is open");
    let deadline = Instant::now() + Duration::from_secs(30);
    while open.read_with(&h.cx, |thread, _| thread.loading) {
        assert!(Instant::now() < deadline, "timed out loading the thread");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
    let count = 8;
    open.update(&mut h.cx, |thread, cx| {
        for index in 0..count {
            thread.items.push(hoshi_core::ThreadItem {
                id: format!("call-{index}"),
                thread_id: "t".into(),
                created_at: "2026-11-13T10:00:00Z".into(),
                content: hoshi_core::ItemContent::ToolCall {
                    name: "Agent".into(),
                    input: r#"{"description":"Look around","subagent_type":"Explore"}"#.into(),
                    output: None,
                    is_error: false,
                    detail: None,
                    output_omitted: false,
                    interrupted: false,
                },
            });
        }
        cx.notify();
    });
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    redraw(&mut h.cx);

    let row =
        h.cx.debug_bounds("details-agent-call-7")
            .expect("each running agent has a row");
    let list =
        h.cx.debug_bounds("details-agents-list")
            .expect("the rows sit in a list");
    assert!(
        list.size.height < row.size.height * count as f32,
        "list: {list:?}, row: {row:?}"
    );
    assert!(
        h.cx.debug_bounds("details-agents-done").is_none(),
        "without done agents there is no count of them"
    );

    let at = list.center();
    h.cx.simulate_mouse_move(at, None, Modifiers::none());
    redraw(&mut h.cx);
    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-1_000.))),
        ..Default::default()
    });
    redraw(&mut h.cx);
    let scrolled =
        h.cx.debug_bounds("details-agent-call-7")
            .expect("the row is still drawn");
    assert!(
        scrolled.top() < row.top(),
        "the list scrolls: {scrolled:?} was {row:?}"
    );
}

#[gpui_kit::test]
fn the_wheel_moves_the_card_only_once_the_agent_list_ends(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-agents-wheel", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let open = workspace
        .read_with(&h.cx, |workspace, _| workspace.open.clone())
        .expect("the thread is open");
    let deadline = Instant::now() + Duration::from_secs(30);
    while open.read_with(&h.cx, |thread, _| thread.loading) {
        assert!(Instant::now() < deadline, "timed out loading the thread");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
    open.update(&mut h.cx, |thread, cx| {
        for index in 0..8 {
            thread.items.push(hoshi_core::ThreadItem {
                id: format!("call-{index}"),
                thread_id: "t".into(),
                created_at: "2026-11-13T10:00:00Z".into(),
                content: hoshi_core::ItemContent::ToolCall {
                    name: "Agent".into(),
                    input: r#"{"description":"Look around","subagent_type":"Explore"}"#.into(),
                    output: None,
                    is_error: false,
                    detail: None,
                    output_omitted: false,
                    interrupted: false,
                },
            });
        }
        cx.notify();
    });
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    h.cx.simulate_resize(size(px(1200.), px(330.)));
    redraw(&mut h.cx);

    let wheel = |h: &mut Harness, by: f32| {
        let list =
            h.cx.debug_bounds("details-agents-list")
                .expect("the rows sit in a list");
        let at = gpui_kit::point(list.center().x, list.top() + px(16.));
        h.cx.simulate_mouse_move(at, None, Modifiers::none());
        redraw(&mut h.cx);
        h.cx.simulate_event(gpui_kit::ScrollEvent {
            position: at,
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(by))),
            ..Default::default()
        });
        redraw(&mut h.cx);
    };
    let card = |h: &mut Harness| {
        h.cx.debug_bounds("thread-details-card")
            .expect("the card shows")
            .top()
    };
    let row = |h: &mut Harness| {
        h.cx.debug_bounds("details-agent-call-0")
            .expect("the row is drawn")
            .top()
    };
    let (card_before, row_before) = (card(&mut h), row(&mut h));

    wheel(&mut h, -20.);
    assert!(row(&mut h) < row_before, "the list scrolls");
    assert_eq!(
        card(&mut h),
        card_before,
        "the card stays while the list scrolls"
    );

    wheel(&mut h, -1_000.);
    assert_eq!(
        card(&mut h),
        card_before,
        "the wheel that reaches the list's end stays in the list"
    );
    wheel(&mut h, -40.);
    assert!(
        card(&mut h) < card_before,
        "past the list's end the card scrolls"
    );
}

#[gpui_kit::test]
fn the_first_servers_get_a_row_and_the_rest_a_menu(cx: &mut TestAppContext) {
    use hoshi_core::{LocalServer, ServerOrigin};
    let mut h = harness(cx, "details-servers", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let servers: Vec<LocalServer> = [5173, 8080, 6006, 3000, 9229]
        .into_iter()
        .enumerate()
        .map(|(index, port)| LocalServer {
            port,
            pid: 4000 + index as u32,
            process_name: Some("node".into()),
            origin: ServerOrigin::Terminal,
            started_at: None,
            web: true,
        })
        .collect();
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.servers.insert("t".into(), servers);
        cx.notify();
    });
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    redraw(&mut h.cx);

    for shown in ["4000:5173", "4001:8080", "4002:6006"] {
        let selector = format!("details-server-{shown}");
        assert!(
            h.cx.debug_bounds(Box::leak(selector.into_boxed_str()))
                .is_some(),
            "{shown} has a row"
        );
    }
    assert!(h.cx.debug_bounds("details-server-4003:3000").is_none());
    let panel =
        h.cx.debug_bounds("details-servers")
            .expect("the servers box shows");
    let first =
        h.cx.debug_bounds("details-server-4000:5173")
            .expect("the first server shows");
    h.cx.simulate_mouse_move(first.center(), None, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.executor().advance_clock(Duration::from_millis(700));
    redraw(&mut h.cx);
    let tooltip = h.cx.debug_bounds("tooltip").expect("the detail shows");
    assert!(
        tooltip.right() < panel.left(),
        "tooltip: {tooltip:?}, box: {panel:?}"
    );

    let more =
        h.cx.debug_bounds("details-servers-more")
            .expect("the rest fold behind +2 more");
    h.cx.simulate_click(more.center(), Modifiers::default());
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("details-server-4003:3000").is_some(),
        "the popover shows the servers past the first ones as rows"
    );
    assert!(
        h.cx.debug_bounds("details-server-stop-4003:3000").is_some(),
        "they can be stopped from there too"
    );
    let menu =
        h.cx.debug_bounds("details-servers-more-list")
            .expect("the popover shows");
    assert!(
        menu.right() < panel.left(),
        "menu: {menu:?}, box: {panel:?}"
    );
}

#[gpui_kit::test]
fn a_subagent_row_asks_to_show_its_call_in_the_transcript(cx: &mut TestAppContext) {
    use super::DetailsEvent;
    use hoshi_core::{ItemContent, ThreadItem};
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut h = harness(cx, "details-subagent", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let open = workspace
        .read_with(&h.cx, |workspace, _| workspace.open.clone())
        .expect("the thread is open");
    let deadline = Instant::now() + Duration::from_secs(30);
    while open.read_with(&h.cx, |thread, _| thread.loading) {
        assert!(Instant::now() < deadline, "timed out loading the thread");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
    open.update(&mut h.cx, |thread, cx| {
        thread.items.push(ThreadItem {
            id: "call-1".into(),
            thread_id: "t".into(),
            created_at: "2026-11-13T10:00:00Z".into(),
            content: ItemContent::ToolCall {
                name: "Agent".into(),
                input: r#"{"description":"Look around","subagent_type":"Explore"}"#.into(),
                output: None,
                is_error: false,
                detail: None,
                output_omitted: false,
                interrupted: false,
            },
        });
        cx.notify();
    });
    let shown = Rc::new(RefCell::new(Vec::new()));
    let _events = h.cx.update({
        let shown = shown.clone();
        let details = h.details.clone();
        move |_, cx| {
            cx.subscribe(&details, move |_, event: &DetailsEvent, _| {
                shown.borrow_mut().push(event.clone())
            })
        }
    });
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    redraw(&mut h.cx);

    let row =
        h.cx.debug_bounds("details-agent-call-1")
            .expect("the subagent's row shows");
    let provider = hoshi_core::default_provider();
    let mark = format!("details-agent-mark-call-1-{provider}");
    assert!(
        h.cx.debug_bounds(Box::leak(mark.into_boxed_str()))
            .is_some(),
        "the row shows the thread's provider mark"
    );
    assert!(
        h.cx.debug_bounds("details-agent-dot-call-1").is_some(),
        "the row keeps its status dot"
    );
    h.cx.simulate_click(row.center(), Modifiers::default());
    redraw(&mut h.cx);

    assert_eq!(
        *shown.borrow(),
        [DetailsEvent::ShowItem {
            thread_id: "t".into(),
            item_id: "call-1".into(),
        }]
    );
}

#[gpui_kit::test]
fn the_card_shows_the_plans_extra_usage_even_without_windows(cx: &mut TestAppContext) {
    use hoshi_core::{ExtraUsage, SpendUnit, UsageLimits};
    let mut h = harness(cx, "details-extra", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let set_extra = |extra: Option<ExtraUsage>| {
        move |workspace: &mut Workspace, cx: &mut Context<Workspace>| {
            workspace.providers.usage_limits.insert(
                hoshi_core::DEFAULT_PROVIDER.to_owned(),
                UsageLimits {
                    windows: Vec::new(),
                    banked_resets: None,
                    account: None,
                    extra_usage: extra,
                },
            );
            workspace.set_usage_limits_in_details(true, cx);
        }
    };
    workspace.update(&mut h.cx, set_extra(None));
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage").is_none());

    workspace.update(
        &mut h.cx,
        set_extra(Some(ExtraUsage {
            unit: SpendUnit::Credits { exponent: 2 },
            used: None,
            limit: None,
            balance: Some(51_250),
            unlimited: false,
            resets_at: None,
        })),
    );
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage").is_some());
    assert!(h.cx.debug_bounds("details-extra").is_some());
}

#[gpui_kit::test]
fn the_card_shows_the_threads_usage_limits_only_once_the_user_turns_them_on(
    cx: &mut TestAppContext,
) {
    use hoshi_core::{UsageLimits, UsageWindow, UsageWindowKind};
    let mut h = harness(cx, "details-usage", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(true, cx));
    wait_for(&mut h, "the checkout", |details| {
        details.statuses.contains_key("t")
    });
    let window = |kind, used_percent| UsageWindow {
        kind,
        model: None,
        used_percent,
        window_minutes: 300,
        resets_at: None,
    };
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.usage_limits.insert(
            hoshi_core::DEFAULT_PROVIDER.to_owned(),
            UsageLimits {
                windows: vec![
                    window(UsageWindowKind::Session, 18),
                    window(UsageWindowKind::Weekly, 83),
                ],
                banked_resets: None,
                account: None,
                extra_usage: None,
            },
        );
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.set_usage_limits_in_details(true, cx)
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_some());
    assert!(h.cx.debug_bounds("details-usage-1").is_some());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.accounts.insert(
            hoshi_core::DEFAULT_PROVIDER.to_owned(),
            hoshi_core::ProviderAccountStatus::SignedOut,
        );
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.accounts.clear();
        workspace.settings.providers.claude_code.enabled = false;
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.providers.claude_code.enabled = true;
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_some());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.accounts.insert(
            hoshi_core::DEFAULT_PROVIDER.to_owned(),
            hoshi_core::ProviderAccountStatus::NotInstalled,
        );
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.accounts.clear();
        workspace.settings.providers.codex.added = true;
        workspace.settings.providers.codex.enabled = true;
        workspace.providers.usage_limits.insert(
            "codex".to_owned(),
            UsageLimits {
                windows: vec![window(UsageWindowKind::Weekly, 10)],
                banked_resets: None,
                account: None,
                extra_usage: None,
            },
        );
        let pending = |choice| hoshi_core::Event::ThreadModelPending {
            thread_id: "t".into(),
            choice,
        };
        workspace
            .model
            .apply(&pending(Some(hoshi_core::ModelChoice {
                provider: "codex".into(),
                model: None,
                effort: None,
                fast_mode: false,
                ultracode: false,
            })));
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_some());
    assert!(
        h.cx.debug_bounds("details-usage-1").is_none(),
        "the pending provider's one window"
    );
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .model
            .apply(&hoshi_core::Event::ThreadModelPending {
                thread_id: "t".into(),
                choice: None,
            });
        workspace
            .providers
            .usage_limits
            .get_mut(hoshi_core::DEFAULT_PROVIDER)
            .unwrap()
            .windows
            .clear();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("details-usage-0").is_none(),
        "no windows, no section"
    );

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.providers.usage_limits.clear();
        workspace.providers.usage_limits.insert(
            "codex".to_owned(),
            UsageLimits {
                windows: vec![window(UsageWindowKind::Weekly, 10)],
                banked_resets: None,
                account: None,
                extra_usage: None,
            },
        );
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());
}

fn draft_workspace(h: &mut Harness) -> Entity<Workspace> {
    use hoshi_core::{UsageLimits, UsageWindow, UsageWindowKind};
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    h.details.update(&mut h.cx, |details, cx| {
        details.editors = Some(vec![Editor::Vscode]);
        details.set_open(true, cx);
    });
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.usage_limits_in_details = true;
        workspace.settings.providers.codex.added = true;
        workspace.settings.providers.codex.enabled = true;
        workspace.providers.usage_limits.insert(
            crate::providers::CODEX.to_owned(),
            UsageLimits {
                windows: vec![UsageWindow {
                    kind: UsageWindowKind::Session,
                    model: None,
                    used_percent: 40,
                    window_minutes: 300,
                    resets_at: None,
                }],
                banked_resets: None,
                account: None,
                extra_usage: None,
            },
        );
        workspace.start_draft(Some("p".into()), cx);
        workspace.choices.model.provider = crate::providers::CODEX.to_owned();
        cx.notify();
    });
    workspace
}

fn wait_for_workspace(h: &mut Harness, what: &str, done: impl Fn(&Workspace) -> bool) {
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        redraw(&mut h.cx);
        if workspace.read_with(&h.cx, |workspace, _| done(workspace)) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
fn a_new_thread_in_a_project_shows_the_card_without_a_thread(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-draft", 1200.);
    let workspace = draft_workspace(&mut h);
    wait_for_workspace(&mut h, "the project's branch", |workspace| {
        workspace
            .project_branches
            .get("p")
            .cloned()
            .flatten()
            .as_deref()
            == Some("feature")
    });

    assert!(h.cx.debug_bounds("thread-details-card").is_some());
    assert!(h.cx.debug_bounds("details-editor-row").is_some());
    assert!(h.cx.debug_bounds("details-draft-branch").is_some());
    assert!(h.cx.debug_bounds("details-git-arrow").is_none());
    assert!(h.cx.debug_bounds("details-usage-0").is_some());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.choices.model.provider = hoshi_core::DEFAULT_PROVIDER.to_owned();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_none());

    workspace.update(&mut h.cx, |workspace, cx| workspace.start_draft(None, cx));
    wait_for(&mut h, "the new chat's folder", |details| {
        details.chat_folders.len() == 1
    });
    assert!(h.cx.debug_bounds("thread-details-card").is_some());
    let draft_id = workspace.read_with(&h.cx, |workspace, _| {
        workspace.draft.as_ref().unwrap().thread_id.clone()
    });
    let folder = h.details.read_with(&h.cx, |details, _| {
        details.chat_folders.get(&draft_id).cloned()
    });
    assert!(folder.is_some_and(|folder| folder.ends_with(&draft_id)));
    assert!(h.cx.debug_bounds("details-editor-row").is_some());
    assert!(h.cx.debug_bounds("details-draft-branch").is_none());
}

#[gpui_kit::test]
fn limits_show_only_while_the_provider_reports_them_for_how_it_signs_in(cx: &mut TestAppContext) {
    use hoshi_core::AntigravitySignInMethod;
    let mut h = harness(cx, "details-limits-method", 1200.);
    let workspace = draft_workspace(&mut h);
    workspace.update(&mut h.cx, |workspace, cx| {
        let antigravity = &mut workspace.settings.providers.antigravity;
        antigravity.added = true;
        antigravity.enabled = true;
        let limits = workspace.providers.usage_limits[crate::providers::CODEX].clone();
        workspace
            .providers
            .usage_limits
            .insert(crate::providers::ANTIGRAVITY.to_owned(), limits);
        workspace.choices.model.provider = crate::providers::ANTIGRAVITY.to_owned();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("details-usage-0").is_some());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.providers.antigravity.sign_in = AntigravitySignInMethod::GeminiApiKey;
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("details-usage-0").is_none(),
        "an API key's limits are on Google's page"
    );
}

#[gpui_kit::test]
fn a_new_threads_card_goes_with_its_project(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-draft-removed", 1200.);
    let workspace = draft_workspace(&mut h);
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_some());

    let engine = workspace.read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ProjectRemove {
            project_id: "p".into(),
        })
        .unwrap();
    wait_for_workspace(&mut h, "the removal", |workspace| {
        workspace.model.project("p").is_none()
    });
    assert!(h.cx.debug_bounds("thread-details-card").is_none());
    h.details.update(&mut h.cx, |details, cx| {
        assert!(!details.open_in_target(cx));
    });
}

#[gpui_kit::test]
fn an_error_stays_with_the_new_thread_it_happened_in(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-draft-error", 1200.);
    let workspace = draft_workspace(&mut h);
    h.details.update(&mut h.cx, |details, cx| {
        details.error = Some("failed".into());
        cx.notify();
    });
    workspace.update(&mut h.cx, |workspace, cx| workspace.start_draft(None, cx));
    redraw(&mut h.cx);
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    redraw(&mut h.cx);
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.error.is_none())
    );
}

#[gpui_kit::test]
fn a_narrow_new_thread_shows_the_details_from_a_popover(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-draft-narrow", 700.);
    draft_workspace(&mut h);
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_none());

    h.details.update(&mut h.cx, |details, cx| {
        details.popover_open = true;
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("popover-popup").is_some());
    assert!(h.cx.debug_bounds("details-editor-row").is_some());
}

#[gpui_kit::test]
fn a_late_failure_stays_off_the_next_new_thread(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-draft-late", 1200.);
    let workspace = draft_workspace(&mut h);
    redraw(&mut h.cx);
    h.details.update(&mut h.cx, |details, cx| {
        details.run(
            || {
                Err(hoshi_core::CommandError::Internal {
                    detail: "failed".into(),
                })
            },
            cx,
        )
    });
    workspace.update(&mut h.cx, |workspace, cx| workspace.start_draft(None, cx));
    redraw(&mut h.cx);
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.error.is_none())
    );

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    redraw(&mut h.cx);
    h.details.update(&mut h.cx, |details, cx| {
        details.run(
            || {
                Err(hoshi_core::CommandError::Internal {
                    detail: "failed".into(),
                })
            },
            cx,
        )
    });
    redraw(&mut h.cx);
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.error.is_some())
    );
}

#[gpui_kit::test]
fn a_failure_from_the_shortcut_opens_the_card_to_tell_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-shortcut-failure", 1200.);
    h.details
        .update(&mut h.cx, |details, cx| details.set_open(false, cx));
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_none());
    h.details.update(&mut h.cx, |details, cx| {
        details.run(
            || {
                Err(hoshi_core::CommandError::Internal {
                    detail: "failed".into(),
                })
            },
            cx,
        )
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_some());
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.error.is_some())
    );
}

#[gpui_kit::test]
fn only_the_latest_launch_tells_its_failure(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-superseded", 1200.);
    h.details.update(&mut h.cx, |details, cx| {
        details.set_open(false, cx);
        details.run(
            || {
                Err(hoshi_core::CommandError::Internal {
                    detail: "failed".into(),
                })
            },
            cx,
        );
        details.run(|| Ok(()), cx);
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("thread-details-card").is_none());
    assert!(
        h.details
            .read_with(&h.cx, |details, _| details.error.is_none())
    );
}

#[gpui_kit::test]
fn the_compact_button_shows_whether_or_not_compacting_is_worth_it_yet(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-compact", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    for used_tokens in [3_000, 150_000] {
        workspace.update(&mut h.cx, |workspace, cx| {
            workspace.context_usages.insert(
                "t".into(),
                hoshi_core::ContextUsage {
                    used_tokens,
                    max_tokens: Some(200_000),
                    cache_ttl_secs: None,
                    cache_expires_at: None,
                },
            );
            cx.notify();
        });
        redraw(&mut h.cx);
        assert!(
            h.cx.debug_bounds("details-compact").is_some(),
            "the button shows at {used_tokens} tokens"
        );
    }

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.context_usages.insert(
            "t".into(),
            hoshi_core::ContextUsage {
                used_tokens: 42_000,
                max_tokens: None,
                cache_ttl_secs: None,
                cache_expires_at: None,
            },
        );
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("details-context").is_some(),
        "an unknown window still shows the tokens used"
    );

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.set_context_meter(hoshi_core::ContextMeterPlace::Composer, cx)
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("details-context").is_none(),
        "the context shows under the composer instead"
    );
}

#[gpui_kit::test]
fn a_finished_thread_without_a_branch_shows_its_pull_request_branch_without_git_actions(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "details-removed-branch", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let project = PathBuf::from(workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.project("p").unwrap().workspace_root.clone()
    }));
    std::fs::write(project.join("notes.txt"), "dirty\n").unwrap();
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: Some("fix/cache-key".into()),
        });
        cx.notify();
    });
    wait_for(&mut h, "the checkout and changes", |details| {
        details.statuses.contains_key("t") && details.changes.get("t").is_some_and(|c| c.files > 0)
    });
    assert!(h.cx.debug_bounds("details-branch-row").is_some());
    assert!(h.cx.debug_bounds("details-git-arrow").is_some());
    assert!(h.cx.debug_bounds("details-git-quick").is_some());
    assert!(h.cx.debug_bounds("details-diff").is_some());

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: None,
        });
        workspace.pull_requests.insert(
            "t".into(),
            hoshi_core::PullRequest {
                forge: hoshi_core::ForgeKind::Github,
                number: 42,
                title: "Fix cache key".into(),
                url: "https://github.com/acme/shop/pull/42".into(),
                author: Some("dev".into()),
                head_branch: "fix/cache-key".into(),
                head_sha: None,
                base_branch: "main".into(),
                state: hoshi_core::PullRequestState::Merged,
                checks: None,
                unresolved_comments: 0,
                open_tasks: 0,
                changes_requested: false,
                turn: None,
                conflicts: false,
                additions: 1,
                deletions: 0,
                updated_at: "2026-12-08T12:00:00Z".into(),
            },
        );
        cx.notify();
    });
    redraw(&mut h.cx);

    assert!(
        h.cx.debug_bounds("details-branch-removed-row").is_some(),
        "historical branch renders dimmed in details"
    );
    assert!(h.cx.debug_bounds("details-branch-row").is_none());
    assert!(h.cx.debug_bounds("details-git-arrow").is_none());
    assert!(h.cx.debug_bounds("details-git-quick").is_none());
    assert!(h.cx.debug_bounds("details-diff").is_none());
}

#[gpui_kit::test]
fn a_detached_head_with_an_open_pull_request_keeps_git_actions_and_detached_label(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "details-detached-open-pr", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let project = PathBuf::from(workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.project("p").unwrap().workspace_root.clone()
    }));
    std::fs::write(project.join("notes.txt"), "rebase\n").unwrap();
    git(&project, &["checkout", "-q", "--detach", "HEAD"]);
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: None,
        });
        workspace.pull_requests.insert(
            "t".into(),
            hoshi_core::PullRequest {
                forge: hoshi_core::ForgeKind::Github,
                number: 43,
                title: "Open work".into(),
                url: "https://github.com/acme/shop/pull/43".into(),
                author: Some("dev".into()),
                head_branch: "feat/open".into(),
                head_sha: None,
                base_branch: "main".into(),
                state: hoshi_core::PullRequestState::Open,
                checks: None,
                unresolved_comments: 0,
                open_tasks: 0,
                changes_requested: false,
                turn: None,
                conflicts: false,
                additions: 1,
                deletions: 0,
                updated_at: "2026-12-08T12:00:00Z".into(),
            },
        );
        cx.notify();
    });
    wait_for(&mut h, "the detached checkout", |details| {
        details
            .statuses
            .get("t")
            .is_some_and(|status| status.branch.is_none())
    });

    assert!(h.cx.debug_bounds("details-branch-row").is_some());
    assert!(h.cx.debug_bounds("details-branch-removed-row").is_none());
    assert!(h.cx.debug_bounds("details-git-arrow").is_some());
    assert!(h.cx.debug_bounds("details-diff").is_some());
}

#[gpui_kit::test]
fn a_detached_head_with_a_finished_pull_request_keeps_git_actions_and_detached_label(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "details-detached-finished-pr", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let project = PathBuf::from(workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.project("p").unwrap().workspace_root.clone()
    }));
    std::fs::write(project.join("notes.txt"), "detached\n").unwrap();
    git(&project, &["checkout", "-q", "--detach", "HEAD"]);
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.project_branches.insert("p".into(), None);
        workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: None,
        });
        workspace.pull_requests.insert(
            "t".into(),
            hoshi_core::PullRequest {
                forge: hoshi_core::ForgeKind::Github,
                number: 44,
                title: "Merged work".into(),
                url: "https://github.com/acme/shop/pull/44".into(),
                author: Some("dev".into()),
                head_branch: "fix/merged".into(),
                head_sha: None,
                base_branch: "main".into(),
                state: hoshi_core::PullRequestState::Merged,
                checks: None,
                unresolved_comments: 0,
                open_tasks: 0,
                changes_requested: false,
                turn: None,
                conflicts: false,
                additions: 1,
                deletions: 0,
                updated_at: "2026-12-08T12:00:00Z".into(),
            },
        );
        cx.notify();
    });
    wait_for(&mut h, "the detached checkout", |details| {
        details
            .statuses
            .get("t")
            .is_some_and(|status| status.branch.is_none())
    });

    assert!(h.cx.debug_bounds("details-branch-row").is_some());
    assert!(h.cx.debug_bounds("details-branch-removed-row").is_none());
    assert!(h.cx.debug_bounds("details-git-arrow").is_some());
    assert!(h.cx.debug_bounds("details-diff").is_some());
}

#[gpui_kit::test]
fn the_branch_row_keeps_what_was_committed_apart_from_local_changes(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-branch-total", 1200.);
    let committed = |details: &ThreadDetails| {
        details
            .branch_changes
            .get("t")
            .and_then(|changes| changes.as_ref())
            .map(|changes| (changes.summary.additions, changes.summary.deletions))
    };
    wait_for(&mut h, "a branch without commits", |details| {
        details.changes.contains_key("t") && committed(details) == Some((0, 0))
    });
    assert!(h.cx.debug_bounds("details-branch-total").is_some());
    assert!(h.cx.debug_bounds("details-diff").is_some());

    let project = h.details.read_with(&h.cx, |details, cx| {
        let workspace = details.workspace.read(cx);
        PathBuf::from(&workspace.model.project("p").unwrap().workspace_root)
    });
    git(&project, &["commit", "-qam", "second"]);
    h.details.update(&mut h.cx, |details, cx| {
        details.load_checkout("t".into(), true, cx)
    });
    wait_for(&mut h, "the commit counted on the branch", |details| {
        details.changes["t"].files == 0 && committed(details) == Some((2, 1))
    });
    assert!(h.cx.debug_bounds("details-diff").is_none());

    let shown = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = shown.clone();
    let details = h.details.clone();
    let _subscription = h.cx.update(|_, cx| {
        cx.subscribe(&details, move |_, event: &super::DetailsEvent, _| {
            seen.borrow_mut().push(event.clone())
        })
    });
    let total = h.cx.debug_bounds("details-branch-total").unwrap();
    h.cx.simulate_click(total.center(), Modifiers::default());
    redraw(&mut h.cx);
    assert_eq!(
        *shown.borrow(),
        [super::DetailsEvent::ShowSurface {
            thread_id: "t".into(),
            surface: super::Surface::Diff(hoshi_core::DiffScope::Branch),
        }]
    );
}

#[gpui_kit::test]
fn the_branch_total_follows_the_project_root_and_never_another_checkout(cx: &mut TestAppContext) {
    let mut h = harness(cx, "details-root-switch", 1200.);
    let workspace = h
        .details
        .read_with(&h.cx, |details, _| details.workspace.clone());
    let project = PathBuf::from(workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.project("p").unwrap().workspace_root.clone()
    }));
    let switch = |h: &mut Harness, args: &[&str], root: Option<&str>| {
        git(&project, args);
        workspace.update(&mut h.cx, |workspace, cx| {
            workspace.model.apply(&hoshi_core::Event::ThreadBranchSet {
                thread_id: "t".into(),
                branch: Some("feature".into()),
            });
            workspace
                .project_branches
                .insert("p".into(), root.map(str::to_owned));
            cx.notify();
        });
    };
    let read = |details: &ThreadDetails| {
        let changes = details.branch_changes.get("t")?.as_ref()?;
        Some(changes.branch.clone())
    };

    switch(&mut h, &["checkout", "-q", "--detach"], None);
    wait_for(&mut h, "the detached checkout", |details| {
        read(details) == Some(None)
            && details
                .statuses
                .get("t")
                .is_some_and(|status| status.branch.is_none())
    });
    assert!(h.cx.debug_bounds("details-branch-row").is_some());
    assert!(h.cx.debug_bounds("details-branch-total").is_none());

    switch(&mut h, &["checkout", "-q", "feature"], Some("feature"));
    wait_for(&mut h, "the thread's branch again", |details| {
        read(details) == Some(Some("feature".into()))
    });
    assert!(h.cx.debug_bounds("details-branch-total").is_some());
}
