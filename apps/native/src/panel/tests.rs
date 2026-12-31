use super::{DEFAULT_WIDTH, MAX_WIDTH, RightPanel, SurfaceKind, SurfaceView};
use crate::state::{self, Workspace};
use gpui_kit::base::SelectableText;
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, ClipboardItem, Context, Entity, IntoElement, Modifiers, MouseButton,
    ParentElement as _, Point, Render, Styled as _, TestAppContext, VisualTestContext, Window,
    WindowBounds, WindowOptions, div, point, prelude::FluentBuilder as _, px, size,
};
use hoshi_core::{AccessMode, Command, ThreadWorkspace};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WIDTH: f32 = 1000.;

/// The chat on the left, the panel on the right, as the window lays them out.
struct Shell {
    panel: Entity<RightPanel>,
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let maximized = self.panel.read(cx).is_maximized("t");
        let workspace = self.panel.read(cx).workspace.clone();
        let thread_open = workspace.read(cx).open_thread_id(cx).is_some();
        div()
            .size_full()
            .flex()
            .when(!maximized, |this| {
                this.child(div().flex_1().child(SelectableText::new("chat", "chat")))
            })
            .when(thread_open, |this| this.child(self.panel.clone()))
    }
}

struct Harness {
    notify: hoshi_engine::Notify,
    cx: VisualTestContext,
    panel: Entity<RightPanel>,
    workspace: Entity<Workspace>,
    dir: PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let status = Process::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn repository(name: &str, big: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hoshi-native-panel-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["config", "user.name", "hoshi"]);
    git(&project, &["config", "user.email", "hoshi@example.com"]);
    git(&project, &["config", "core.autocrlf", "false"]);
    std::fs::write(project.join("notes.txt"), "one\ntwo\n").unwrap();
    let lines = |word: &str| {
        (0..big)
            .map(|n| format!("{word} {n}\n"))
            .collect::<String>()
    };
    std::fs::write(project.join("big.txt"), lines("old")).unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    std::fs::write(project.join("notes.txt"), "one\nthree\nfour\n").unwrap();
    if big > 0 {
        std::fs::write(project.join("big.txt"), lines("new")).unwrap();
    }
    dir
}

fn harness(cx: &mut TestAppContext, name: &str, big: usize) -> Harness {
    harness_with(cx, name, big, false)
}

/// With `saves`, the panel keeps `panel.json` in the test's home.
fn harness_with(cx: &mut TestAppContext, name: &str, big: usize, saves: bool) -> Harness {
    cx.executor().allow_parking();
    let dir = repository(name, big);
    let (notify, notifications) = state::channel();
    let engine = Arc::new(hoshi_engine::Engine::open(&dir.join("home"), notify.clone()).unwrap());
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
        cx.set_reduce_motion(true);
        hoshi_ui::theme::apply(ThemeMode::Dark, cx);
    });
    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(engine, notifications, cx)));
    if saves {
        let settings = dir.join("home").join("settings.json");
        workspace.update(cx, |workspace, _| workspace.settings_path = Some(settings));
    }
    workspace.update(cx, |workspace, cx| workspace.open_thread("t", cx));
    let kept = workspace.clone();
    let (window, panel) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(WIDTH), px(600.)),
            })),
            ..Default::default()
        };
        let mut panel = None;
        let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
            let shown = cx.new(|cx| RightPanel::new(workspace.clone(), window, cx));
            panel = Some(shown.clone());
            cx.new(|_| Shell { panel: shown })
        })
        .unwrap();
        (window, panel.unwrap())
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    redraw(&mut cx);
    Harness {
        notify,
        cx,
        panel,
        workspace: kept,
        dir,
    }
}

/// The keys that send what a pull request's editor holds.
const SUBMIT: &str = if cfg!(target_os = "macos") {
    "cmd-enter"
} else {
    "ctrl-enter"
};

fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }
}

fn wait_until(h: &mut Harness, what: &str, done: impl Fn(&mut VisualTestContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        redraw(&mut h.cx);
        if done(&mut h.cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_rows(h: &mut Harness, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rows(h) < count {
        assert!(Instant::now() < deadline, "only {} rows", rows(h));
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn click(h: &mut Harness, selector: &'static str) {
    let bounds =
        h.cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not on screen"));
    h.cx.simulate_click(bounds.center(), Modifiers::default());
    redraw(&mut h.cx);
}

fn open(h: &Harness) -> bool {
    h.panel.read_with(&h.cx, |panel, _| panel.is_open("t"))
}

fn kinds(h: &Harness) -> Vec<SurfaceKind> {
    h.panel.read_with(&h.cx, |panel, _| {
        panel
            .surfaces("t")
            .map(|panel| {
                panel
                    .surfaces
                    .iter()
                    .map(|surface| surface.kind())
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn rows(h: &Harness) -> usize {
    h.panel.read_with(&h.cx, |panel, cx| {
        panel
            .views
            .values()
            .find_map(|view| match view {
                SurfaceView::Diff { view, .. } => Some(view.read(cx).files().read(cx).row_count()),
                _ => None,
            })
            .unwrap_or(0)
    })
}

#[gpui_kit::test]
fn the_launcher_opens_the_diff_whose_file_opens_to_its_lines(cx: &mut TestAppContext) {
    let mut h = harness(cx, "diff", 0);
    assert!(h.cx.debug_bounds("right-panel").is_none());

    h.panel.update(&mut h.cx, |panel, cx| panel.toggle("t", cx));
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("launch-D").is_some(),
        "the launcher shows"
    );

    h.cx.simulate_keystrokes("d");
    wait_until(&mut h, "the changed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    assert_eq!(kinds(&h), [SurfaceKind::Diff]);
    assert_eq!(rows(&h), 1);

    click(&mut h, "changed-file-notes.txt");
    wait_for_rows(&mut h, 4);

    click(&mut h, "surface-tab-close-0");
    assert!(!open(&h), "closing the last surface closes the panel");
    assert!(kinds(&h).is_empty());
}

#[gpui_kit::test]
fn a_letter_in_the_add_menu_opens_its_surface_at_once(cx: &mut TestAppContext) {
    let mut h = harness(cx, "add-menu", 0);
    h.panel.update(&mut h.cx, |panel, cx| panel.toggle("t", cx));
    redraw(&mut h.cx);
    h.cx.simulate_keystrokes("d");
    wait_until(&mut h, "the diff", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });

    h.panel.update(&mut h.cx, |panel, cx| {
        panel.add_menu_open = true;
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("popover-popup").is_some(),
        "the menu shows"
    );
    h.cx.simulate_keystrokes("b");
    redraw(&mut h.cx);

    assert_eq!(kinds(&h), [SurfaceKind::Diff, SurfaceKind::Browser]);
    assert!(
        h.cx.debug_bounds("popover-popup").is_none(),
        "the menu closed"
    );
}

#[gpui_kit::test]
fn ctrl_alt_b_toggles_and_closing_ends_maximized(cx: &mut TestAppContext) {
    let mut h = harness(cx, "keys", 0);
    h.cx.simulate_keystrokes("ctrl-alt-b");
    redraw(&mut h.cx);
    assert!(open(&h));
    h.panel
        .update(&mut h.cx, |panel, cx| panel.toggle_maximized(cx));
    redraw(&mut h.cx);
    assert!(h.panel.read_with(&h.cx, |panel, _| panel.is_maximized("t")));
    let panel = h.cx.debug_bounds("right-panel").expect("the panel shows");
    assert_eq!(
        panel.size.width,
        px(WIDTH),
        "maximized takes the chat's place"
    );

    h.cx.simulate_keystrokes("ctrl-alt-b");
    redraw(&mut h.cx);
    assert!(!open(&h));
    h.cx.simulate_keystrokes("ctrl-alt-b");
    redraw(&mut h.cx);
    assert!(open(&h));
    assert!(!h.panel.read_with(&h.cx, |panel, _| panel.is_maximized("t")));
}

#[gpui_kit::test]
fn dragging_the_left_edge_resizes_within_range(cx: &mut TestAppContext) {
    let mut h = harness(cx, "resize", 0);
    h.panel.update(&mut h.cx, |panel, cx| panel.toggle("t", cx));
    redraw(&mut h.cx);
    let edge = WIDTH - DEFAULT_WIDTH;
    let y = px(300.);

    h.cx.simulate_mouse_down(point(px(edge), y), MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    for x in [edge - 10., edge - 100.] {
        h.cx.simulate_mouse_move(
            point(px(x), y),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        redraw(&mut h.cx);
    }
    h.cx.simulate_mouse_up(
        point(px(edge - 100.), y),
        MouseButton::Left,
        Modifiers::default(),
    );
    redraw(&mut h.cx);
    let width = h.panel.read_with(&h.cx, |panel, _| panel.width());
    assert!(
        (width - (DEFAULT_WIDTH + 100.)).abs() <= 1.,
        "width {width}"
    );
    let panel = h.cx.debug_bounds("right-panel").expect("the panel shows");
    assert_eq!(panel.size.width, px(width));

    let edge = WIDTH - width;
    h.cx.simulate_mouse_down(point(px(edge), y), MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    for x in [edge - 10., 0.] {
        h.cx.simulate_mouse_move(
            point(px(x), y),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        redraw(&mut h.cx);
    }
    h.cx.simulate_mouse_up(point(px(0.), y), MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    assert_eq!(
        h.panel.read_with(&h.cx, |panel, _| panel.width()),
        MAX_WIDTH
    );
}

fn pull_request() -> hoshi_core::PullRequest {
    hoshi_core::PullRequest {
        forge: hoshi_core::ForgeKind::Github,
        number: 42,
        title: "Port the side panel".into(),
        url: "https://example.com/pull/42".into(),
        author: Some("nxtvoid".into()),
        head_branch: "feature".into(),
        head_sha: None,
        base_branch: "main".into(),
        state: hoshi_core::PullRequestState::Open,
        checks: Some(hoshi_core::ChecksState::Failing),
        unresolved_comments: 1,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 10,
        deletions: 2,
        updated_at: "2026-11-12T10:00:00Z".into(),
    }
}

#[test]
fn review_prompt_only_includes_threads_waiting_for_the_signed_in_author() {
    let pr = pull_request();
    let mut detail = detail();
    let reviewer = crate::sections::Logins::from([(pr.forge, "ana".into())]);
    let owner = crate::sections::Logins::from([(pr.forge, "NxtVoid".into())]);
    assert!(super::address_prompt(&pr, &reviewer, &detail).is_none());

    let mut answered = detail.review_threads[0].clone();
    answered.id = "r2".into();
    answered.comments[0].body = "Add coverage".into();
    let mut reply = answered.comments[0].clone();
    reply.author = Some("NXTVOID".into());
    reply.body = "Done".into();
    answered.comments.push(reply);
    detail.review_threads.push(answered);
    let prompt = super::address_prompt(&pr, &owner, &detail).unwrap();
    assert!(!prompt.tasks_only);
    assert!(prompt.text.contains("Rename this"));
    assert!(!prompt.text.contains("Add coverage"));
    detail.review_threads[0].resolved = true;
    assert!(super::address_prompt(&pr, &owner, &detail).is_none());
    detail.tasks.push(hoshi_core::PullRequestTask {
        id: "1".into(),
        body: "Add a test".into(),
        resolved: false,
        author: None,
        comment_id: None,
        created_at: "2026-11-12T10:00:00Z".into(),
    });
    let prompt = super::address_prompt(&pr, &owner, &detail).unwrap();
    assert!(prompt.tasks_only);
    assert!(prompt.text.contains("Add a test"));
    assert!(!prompt.text.contains("Add coverage"));
}

fn detail() -> hoshi_core::PullRequestDetail {
    hoshi_core::PullRequestDetail {
        supports: hoshi_core::PullRequestSupport::github(),
        forge_id: "PR_1".into(),
        repository: "nxtvoid/hoshi".into(),
        mergeability: hoshi_core::Mergeability::Mergeable,
        merge_methods: vec![hoshi_core::MergeMethod::Squash],
        can_edit: true,
        body: "Adds **the panel**.".into(),
        changed_files: 3,
        reviewers: vec![hoshi_core::Reviewer {
            name: "ana".into(),
            state: hoshi_core::ReviewState::Approved,
        }],
        voters: Vec::new(),
        labels: vec![hoshi_core::PullRequestLabel {
            name: "ui".into(),
            color: "0e8a16".into(),
        }],
        checks: vec![hoshi_core::PullRequestCheck {
            name: "ci".into(),
            state: hoshi_core::ChecksState::Failing,
            skipped: false,
            url: None,
        }],
        review_threads: vec![hoshi_core::ReviewThread {
            id: "r1".into(),
            path: Some("src/panel.rs".into()),
            line: Some(3),
            side: hoshi_core::DiffSide::New,
            resolved: false,
            comments: vec![hoshi_core::ReviewComment {
                id: "c1".into(),
                author: Some("ana".into()),
                body: "Rename this".into(),
                created_at: "2026-11-12T10:00:00Z".into(),
                url: "https://example.com/c/1".into(),
                source: String::new(),
                mentions: Vec::new(),
            }],
        }],
        tasks: Vec::new(),
        pending_comments: Vec::new(),
        merge_blockers: Vec::new(),
        timeline: vec![hoshi_core::TimelineItem::Commit {
            sha: "abcdef0123".into(),
            message: "feat: panel".into(),
            author: Some("nxtvoid".into()),
            created_at: "2026-11-12T10:00:00Z".into(),
            url: "https://example.com/commit/abcdef0".into(),
        }],
    }
}

#[gpui_kit::test]
fn changing_pull_requests_drops_the_previous_detail(cx: &mut TestAppContext) {
    let mut h = harness(cx, "replace-pr", 0);
    let mut pr = pull_request();
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.pull_requests.insert("t".into(), pr.clone());
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail()));
    });
    pr.number = 43;
    pr.url = "https://example.com/pull/43".into();
    (h.notify)(hoshi_engine::Notification::PullRequest(
        hoshi_core::ThreadPullRequest {
            thread_id: "t".into(),
            pull_request: Some(pr),
        },
    ));
    redraw(&mut h.cx);
    h.workspace.read_with(&h.cx, |workspace, _| {
        assert_eq!(workspace.pull_requests["t"].number, 43);
        assert!(!workspace.pull_request_details.contains_key("t"));
    });
}

#[gpui_kit::test]
fn the_pull_request_surface_shows_once_the_thread_has_one(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pull-request", 0);
    h.panel.update(&mut h.cx, |panel, cx| panel.toggle("t", cx));
    redraw(&mut h.cx);
    h.cx.simulate_keystrokes("p");
    redraw(&mut h.cx);
    assert!(kinds(&h).is_empty(), "no pull request, nothing to open");

    let workspace = h.panel.read_with(&h.cx, |panel, _| panel.workspace.clone());
    workspace.update(&mut h.cx, |workspace, cx| {
        workspace.pull_requests.insert("t".into(), pull_request());
        cx.notify();
    });
    h.cx.simulate_keystrokes("p");
    redraw(&mut h.cx);
    assert_eq!(kinds(&h), [SurfaceKind::PullRequest]);
    assert!(h.cx.debug_bounds("pr-body").is_some(), "the skeleton shows");

    workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail()));
        cx.notify();
    });
    redraw(&mut h.cx);
    let surface = h.panel.read_with(&h.cx, |panel, _| {
        panel.views.values().find_map(|view| match view {
            SurfaceView::PullRequest(view) => Some(view.clone()),
            _ => None,
        })
    });
    let surface = surface.expect("the pull request view");
    for tab in [
        super::pull_request::Tab::Timeline,
        super::pull_request::Tab::Code,
        super::pull_request::Tab::Summary,
    ] {
        surface.update(&mut h.cx, |surface, cx| surface.select(tab, cx));
        redraw(&mut h.cx);
        assert_eq!(surface.read_with(&h.cx, |surface, _| surface.tab()), tab);
    }
    assert!(h.cx.debug_bounds("pr-body").is_some());
}

#[gpui_kit::test]
fn a_long_diff_only_builds_the_lines_in_view(cx: &mut TestAppContext) {
    let mut h = harness(cx, "long", 2_000);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(&mut h, "the changed files", |cx| {
        cx.debug_bounds("changed-file-big.txt").is_some()
    });
    click(&mut h, "changed-file-big.txt");
    wait_for_rows(&mut h, 2_500);
    let started = Instant::now();
    redraw(&mut h.cx);
    let frames = started.elapsed() / 3;
    eprintln!("{} rows, {frames:?} a frame", rows(&h));
    assert!(h.cx.debug_bounds("changed-file-big.txt").is_some());
    assert!(
        h.cx.debug_bounds("changed-file-notes.txt").is_none(),
        "the file after the long diff stays unbuilt"
    );
}

fn advance(h: &mut Harness, by: Duration) {
    h.cx.executor().advance_clock(by);
    redraw(&mut h.cx);
}

#[gpui_kit::test]
fn the_panel_comes_back_after_a_restart_and_forgets_deleted_threads(cx: &mut TestAppContext) {
    let mut h = harness_with(cx, "saved", 0, true);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx);
        panel.open_surface("t", SurfaceKind::Browser, cx);
        panel.set_width(500., cx);
        panel.toggle_maximized(cx);
    });
    advance(&mut h, Duration::from_secs(1));
    let file = h.dir.join("home").join("panel.json");
    let text = std::fs::read_to_string(&file).expect("panel.json is written");
    assert!(text.contains(r#""openThreads":{"t":true}"#), "{text}");
    assert!(text.contains(r#""width":500"#), "{text}");

    let workspace = h.workspace.clone();
    let restored =
        h.cx.update(|window, cx| cx.new(|cx| RightPanel::new(workspace.clone(), window, cx)));
    restored.read_with(&h.cx, |panel, _| {
        assert!(panel.is_open("t"));
        assert!(panel.is_maximized("t"));
        assert_eq!(panel.width(), 500.);
        let surfaces = panel.surfaces("t").expect("the thread's surfaces");
        assert_eq!(
            surfaces
                .surfaces
                .iter()
                .map(|surface| surface.kind())
                .collect::<Vec<_>>(),
            [SurfaceKind::Diff, SurfaceKind::Browser]
        );
        assert_eq!(
            surfaces.active_id,
            surfaces.surfaces.get(1).map(|surface| surface.id.clone())
        );
    });

    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadDelete {
            thread_id: "t".into(),
        })
        .unwrap();
    wait_until(&mut h, "the deleted thread to leave the panel", |cx| {
        restored.read_with(cx, |panel, _| panel.surfaces("t").is_none())
    });
    advance(&mut h, Duration::from_secs(1));
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains(r#""t""#), "{text}");
}

#[gpui_kit::test]
fn the_resize_handle_moves_with_the_keyboard(cx: &mut TestAppContext) {
    let mut h = harness(cx, "resize-keys", 0);
    h.panel.update(&mut h.cx, |panel, cx| panel.toggle("t", cx));
    redraw(&mut h.cx);
    h.cx.update(|window, cx| window.focus_next(cx));
    redraw(&mut h.cx);
    let width = |h: &Harness| h.panel.read_with(&h.cx, |panel, _| panel.width());

    h.cx.simulate_keystrokes("left");
    redraw(&mut h.cx);
    assert_eq!(width(&h), DEFAULT_WIDTH + 16.);
    h.cx.simulate_keystrokes("right right");
    redraw(&mut h.cx);
    assert_eq!(width(&h), DEFAULT_WIDTH - 16.);
    h.cx.simulate_keystrokes("end");
    redraw(&mut h.cx);
    assert_eq!(width(&h), MAX_WIDTH);
    h.cx.simulate_keystrokes("home");
    redraw(&mut h.cx);
    assert_eq!(width(&h), super::MIN_WIDTH);
}

fn diff_files(h: &Harness) -> Entity<super::changes::ChangedFiles> {
    h.panel.read_with(&h.cx, |panel, cx| {
        panel
            .views
            .values()
            .find_map(|view| match view {
                SurfaceView::Diff { view, .. } => Some(view.read(cx).files().clone()),
                _ => None,
            })
            .expect("the diff view")
    })
}

fn open_notes(h: &mut Harness, rows_at_least: usize) {
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(h, "the changed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    click(h, "changed-file-notes.txt");
    wait_for_rows(h, rows_at_least);
}

fn select_notes(cx: &mut TestAppContext, name: &str, wrap: bool) -> String {
    let mut h = harness(cx, name, 0);
    h.cx.update(|_, cx| {
        hoshi_ui::theme::set_fonts(
            hoshi_ui::theme::Fonts {
                word_wrap: wrap,
                ..Default::default()
            },
            cx,
        )
    });
    open_notes(&mut h, 6);
    let header = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    let from = point(header.left() + px(120.), header.bottom() + px(4.));
    let to = point(header.right() - px(4.), header.bottom() + px(300.));
    h.cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
    redraw(&mut h.cx);
    h.cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.update(gpui_kit::base::TextSelection::selected_text)
}

#[gpui_kit::test]
fn diff_lines_are_selectable_without_their_numbers(cx: &mut TestAppContext) {
    let text = select_notes(cx, "select", true);
    assert!(
        text.ends_with("\none\ntwo\nthree\nfour"),
        "the lines in order, without numbers or signs: {text:?}"
    );
}

#[gpui_kit::test]
fn diff_lines_that_do_not_wrap_are_selectable_too(cx: &mut TestAppContext) {
    let text = select_notes(cx, "select-nowrap", false);
    assert!(
        text.ends_with("\none\ntwo\nthree\nfour"),
        "the lines in order: {text:?}"
    );
}

#[gpui_kit::test]
fn without_word_wrap_a_long_diff_scrolls_sideways(cx: &mut TestAppContext) {
    let mut h = harness(cx, "wide", 0);
    let long = "x".repeat(400);
    std::fs::write(
        h.dir.join("project").join("notes.txt"),
        format!("one\n{long}\n"),
    )
    .unwrap();
    h.cx.update(|_, cx| {
        hoshi_ui::theme::set_fonts(
            hoshi_ui::theme::Fonts {
                word_wrap: false,
                ..Default::default()
            },
            cx,
        )
    });
    open_notes(&mut h, 5);
    let thumb =
        h.cx.debug_bounds("diff-thumb-notes.txt")
            .expect("a sideways scrollbar under the file");
    let files = diff_files(&h);
    let scroll = |h: &Harness| files.read_with(&h.cx, |files, _| files.scroll_of("notes.txt"));
    assert_eq!(scroll(&h), px(0.));

    let header = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: point(header.left() + px(100.), header.bottom() + px(30.)),
        delta: gpui_kit::ScrollDelta::Pixels(point(px(-120.), px(0.))),
        ..Default::default()
    });
    redraw(&mut h.cx);
    assert_eq!(scroll(&h), px(120.));

    let start = thumb.center();
    h.cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    for x in [10., 4000.] {
        h.cx.simulate_mouse_move(
            point(start.x + px(x), start.y),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        redraw(&mut h.cx);
    }
    h.cx.simulate_mouse_up(
        point(start.x + px(4000.), start.y),
        MouseButton::Left,
        Modifiers::default(),
    );
    redraw(&mut h.cx);
    let end = scroll(&h);
    assert!(end > px(1000.), "dragged to {end:?}");
    let thumb = h.cx.debug_bounds("diff-thumb-notes.txt").unwrap();
    let panel = h.cx.debug_bounds("right-panel").unwrap();
    assert!(
        (thumb.right() - panel.right()).abs() < px(2.),
        "the thumb reaches the end"
    );
}

fn commit_notes_on_a_branch(h: &Harness) {
    let project = h.dir.join("project");
    git(&project, &["checkout", "-q", "-b", "notes"]);
    git(&project, &["commit", "-q", "-a", "-m", "notes"]);
}

#[gpui_kit::test]
fn a_slow_read_still_shows_while_the_agent_keeps_changing_files(cx: &mut TestAppContext) {
    let mut h = harness(cx, "slow-reads", 0);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(&mut h, "the changed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    commit_notes_on_a_branch(&h);
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, cx| {
        files.read_delay = Duration::from_secs(3);
        files.show(
            super::changes::Source::Thread(hoshi_core::DiffScope::Branch),
            None,
            cx,
        );
    });
    let work = |h: &mut Harness, seconds: usize| {
        for _ in 0..seconds {
            files.update(&mut h.cx, |files, cx| files.reload(cx));
            advance(h, Duration::from_secs(1));
        }
    };

    work(&mut h, 4);
    assert_eq!(rows(&h), 1, "the list shows");

    click(&mut h, "changed-file-notes.txt");
    work(&mut h, 4);
    assert!(rows(&h) > 4, "the file's lines show: {} rows", rows(&h));
}

#[gpui_kit::test]
fn an_open_branch_diff_shows_a_new_commit_once_its_checkout_changed(cx: &mut TestAppContext) {
    let mut h = harness(cx, "branch-commit", 0);
    git(&h.dir.join("project"), &["checkout", "-q", "-b", "feature"]);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_scope_diff("t", hoshi_core::DiffScope::Branch, cx)
    });
    let files = diff_files(&h);
    wait_until(&mut h, "an empty branch", |cx| {
        files.read_with(cx, |files, _| {
            matches!(files.files(), super::changes::Files::Ready(files) if files.is_empty())
        })
    });
    git(
        &h.dir.join("project"),
        &["commit", "-q", "-a", "-m", "notes"],
    );

    h.panel
        .update(&mut h.cx, |panel, cx| panel.reload_diff("t", cx));

    wait_until(&mut h, "the committed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
}

#[gpui_kit::test]
fn a_file_opened_again_shows_its_lines_at_once_then_what_changed(cx: &mut TestAppContext) {
    let mut h = harness(cx, "reopened", 0);
    open_notes(&mut h, 6);
    let shown = rows(&h);
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, _| {
        files.read_delay = Duration::from_secs(3)
    });
    click(&mut h, "changed-file-notes.txt");
    assert_eq!(rows(&h), 1);
    std::fs::write(
        h.dir.join("project").join("notes.txt"),
        "one\nthree\nfour\nfive\nsix\n",
    )
    .unwrap();

    click(&mut h, "changed-file-notes.txt");
    assert_eq!(rows(&h), shown, "the lines read before show meanwhile");

    advance(&mut h, Duration::from_secs(3));
    wait_for_rows(&mut h, shown + 2);
}

/// The diff of a repository with one changed file, once listed, whose reads then take a second.
fn slow_diff(
    cx: &mut TestAppContext,
    name: &str,
) -> (Harness, Entity<super::changes::ChangedFiles>) {
    let mut h = harness(cx, name, 0);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(&mut h, "the changed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, _| {
        files.read_delay = Duration::from_secs(1)
    });
    (h, files)
}

#[gpui_kit::test]
fn a_diff_read_before_the_last_reload_shows_but_is_not_current(cx: &mut TestAppContext) {
    let (mut h, files) = slow_diff(cx, "superseded-diff");
    let current = |h: &Harness| files.read_with(&h.cx, |files, _| files.is_current("notes.txt"));
    click(&mut h, "changed-file-notes.txt");
    advance(&mut h, Duration::from_millis(100));
    files.update(&mut h.cx, |files, cx| files.reload(cx));

    advance(&mut h, Duration::from_millis(950));
    assert!(rows(&h) > 4, "what was read shows");
    assert!(!current(&h));

    for _ in 0..10 {
        if current(&h) {
            break;
        }
        advance(&mut h, Duration::from_secs(1));
    }
    assert!(current(&h));
}

#[gpui_kit::test]
fn a_file_opened_again_during_an_old_read_is_read_once_more(cx: &mut TestAppContext) {
    let (mut h, files) = slow_diff(cx, "reopened-while-reading");
    files.update(&mut h.cx, |files, _| {
        files.read_delay = Duration::from_secs(5)
    });
    click(&mut h, "changed-file-notes.txt");
    files.update(&mut h.cx, |files, _| {
        files.read_delay = Duration::from_secs(1)
    });
    click(&mut h, "changed-file-notes.txt");
    files.update(&mut h.cx, |files, cx| files.reload(cx));
    advance(&mut h, Duration::from_secs(2));

    click(&mut h, "changed-file-notes.txt");
    advance(&mut h, Duration::from_secs(4));
    advance(&mut h, Duration::from_secs(2));

    assert!(files.read_with(&h.cx, |files, _| files.is_current("notes.txt")));
}

#[gpui_kit::test]
fn a_file_to_show_that_is_not_listed_yet_opens_with_the_next_list(cx: &mut TestAppContext) {
    use super::changes::Source;
    let (mut h, files) = slow_diff(cx, "focus-later");
    files.update(&mut h.cx, |files, cx| {
        let source = Source::Thread(hoshi_core::DiffScope::Uncommitted);
        files.show(source, Some("later.txt".into()), cx);
        files.reload(cx);
    });
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(rows(&h), 1);
    std::fs::write(h.dir.join("project").join("later.txt"), "one\n").unwrap();

    advance(&mut h, Duration::from_secs(1));
    advance(&mut h, Duration::from_secs(1));

    assert_eq!(rows(&h), 4, "both files, and the lines of the one to show");
}

#[gpui_kit::test]
fn an_open_file_missing_from_a_list_being_read_again_stays_open(cx: &mut TestAppContext) {
    let (mut h, files) = slow_diff(cx, "missing-meanwhile");
    click(&mut h, "changed-file-notes.txt");
    advance(&mut h, Duration::from_secs(1));
    let shown = rows(&h);
    assert!(shown > 4);
    let project = h.dir.join("project");
    git(&project, &["commit", "-qam", "notes"]);
    files.update(&mut h.cx, |files, cx| {
        files.reload(cx);
        files.reload(cx);
    });
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(rows(&h), 0);

    git(&project, &["reset", "-q", "--soft", "HEAD~1"]);
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(rows(&h), shown);
}

#[gpui_kit::test]
fn a_failed_list_shows_only_when_no_other_read_follows(cx: &mut TestAppContext) {
    use super::changes::Files;
    let (mut h, files) = slow_diff(cx, "failed-list");
    let failed =
        |h: &Harness| files.read_with(&h.cx, |files, _| matches!(files.files(), Files::Failed(_)));
    let git = h.dir.join("project").join(".git");
    std::fs::rename(git.join("HEAD"), git.join("HEAD.away")).unwrap();
    files.update(&mut h.cx, |files, cx| {
        files.reload(cx);
        files.reload(cx);
    });

    advance(&mut h, Duration::from_secs(1));
    assert!(!failed(&h), "the list stays while it is read once more");
    advance(&mut h, Duration::from_secs(1));
    assert!(failed(&h));

    std::fs::rename(git.join("HEAD.away"), git.join("HEAD")).unwrap();
    files.update(&mut h.cx, |files, cx| files.reload(cx));
    advance(&mut h, Duration::from_secs(1));
    assert!(!failed(&h));
    assert_eq!(rows(&h), 1);
}

#[gpui_kit::test]
fn placeholders_stand_in_only_for_reads_slow_to_come(cx: &mut TestAppContext) {
    use super::changes::Source;
    let mut h = harness(cx, "placeholders", 0);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(&mut h, "the changed file", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    commit_notes_on_a_branch(&h);
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, cx| {
        files.read_delay = Duration::from_secs(1);
        files.show(Source::Thread(hoshi_core::DiffScope::Branch), None, cx);
    });
    advance(&mut h, Duration::from_millis(100));
    assert!(h.cx.debug_bounds("changed-files-loading").is_none());
    advance(&mut h, Duration::from_millis(100));
    assert!(h.cx.debug_bounds("changed-files-loading").is_some());
    advance(&mut h, Duration::from_secs(1));
    assert!(h.cx.debug_bounds("changed-files-loading").is_none());

    click(&mut h, "changed-file-notes.txt");
    advance(&mut h, Duration::from_millis(100));
    assert!(h.cx.debug_bounds("diff-loading-notes.txt").is_none());
    advance(&mut h, Duration::from_millis(100));
    assert!(h.cx.debug_bounds("diff-loading-notes.txt").is_some());
    advance(&mut h, Duration::from_secs(1));
    assert!(h.cx.debug_bounds("diff-loading-notes.txt").is_none());
    wait_for_rows(&mut h, 6);
}

#[gpui_kit::test]
fn a_read_of_what_showed_before_does_not_land_on_another_list(cx: &mut TestAppContext) {
    use super::changes::{Files, Source};
    let mut h = harness(cx, "switched", 0);
    open_notes(&mut h, 6);
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, cx| {
        files.read_delay = Duration::from_secs(3);
        files.reload(cx);
    });
    advance(&mut h, Duration::from_secs(1));
    files.update(&mut h.cx, |files, cx| {
        files.show(Source::Turn("missing".into()), None, cx)
    });

    advance(&mut h, Duration::from_secs(2));
    files.read_with(&h.cx, |files, _| {
        assert!(matches!(files.files(), Files::Loading))
    });
    advance(&mut h, Duration::from_secs(1));
    files.read_with(&h.cx, |files, _| {
        assert!(matches!(files.files(), Files::Failed(_)))
    });
}

fn scroll_down(h: &mut Harness, by: f32) {
    let panel = h.cx.debug_bounds("right-panel").unwrap();
    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: panel.center(),
        delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-by))),
        ..Default::default()
    });
    redraw(&mut h.cx);
}

/// Two files open, both longer than the view, and where the list begins.
fn two_long_diffs(cx: &mut TestAppContext, name: &str) -> (Harness, gpui_kit::Pixels) {
    let mut h = harness(cx, name, 60);
    let long: String = (0..80).map(|n| format!("note {n}\n")).collect();
    std::fs::write(h.dir.join("project").join("notes.txt"), long).unwrap();
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    wait_until(&mut h, "the changed files", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    let top = h.cx.debug_bounds("changed-file-big.txt").unwrap().top();
    click(&mut h, "changed-file-notes.txt");
    wait_for_rows(&mut h, 80);
    click(&mut h, "changed-file-big.txt");
    wait_for_rows(&mut h, 200);
    redraw(&mut h.cx);
    (h, top)
}

#[gpui_kit::test]
fn the_header_of_the_file_in_view_stays_until_the_next_one_pushes_it(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "pinned");
    assert!(h.cx.debug_bounds("pinned-file-big.txt").is_none());

    scroll_down(&mut h, 300.);
    let pinned = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    assert_eq!(pinned.top(), top);

    for _ in 0..100 {
        let next = h.cx.debug_bounds("changed-file-notes.txt");
        if next.is_some_and(|next| next.top() < top + px(200.)) {
            break;
        }
        scroll_down(&mut h, 100.);
    }
    let next = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    scroll_down(&mut h, f32::from(next.top() - top) - 10.);
    let next = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    let pushed = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    assert!((next.top() - top - px(10.)).abs() < px(1.), "{next:?}");
    assert!((pushed.bottom() - next.top()).abs() < px(1.), "{pushed:?}");

    scroll_down(&mut h, 100.);
    assert!(h.cx.debug_bounds("pinned-file-big.txt").is_none());
    let pinned = h.cx.debug_bounds("pinned-file-notes.txt").unwrap();
    assert_eq!(pinned.top(), top);
}

#[gpui_kit::test]
fn closing_a_file_from_its_pinned_header_keeps_it_in_view(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "pinned-close");
    scroll_down(&mut h, 600.);
    let before = rows(&h);

    click(&mut h, "pinned-file-big.txt");

    assert!(rows(&h) < before - 100, "the file closed");
    assert!(h.cx.debug_bounds("pinned-file-big.txt").is_none());
    let header = h.cx.debug_bounds("changed-file-big.txt").unwrap();
    assert_eq!(header.top(), top);
    let next = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    assert!(next.top() < header.bottom() + px(2.));
}

#[gpui_kit::test]
fn a_wider_panel_pins_the_file_that_its_shorter_lines_bring_to_the_top(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pinned-resize", 1);
    let project = h.dir.join("project");
    std::fs::write(project.join("big.txt"), "word ".repeat(600)).unwrap();
    let long: String = (0..80).map(|n| format!("note {n}\n")).collect();
    std::fs::write(project.join("notes.txt"), long).unwrap();
    h.cx.update(|_, cx| {
        hoshi_ui::theme::set_fonts(
            hoshi_ui::theme::Fonts {
                word_wrap: true,
                ..Default::default()
            },
            cx,
        )
    });
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx);
        panel.set_width(super::MIN_WIDTH, cx);
    });
    wait_until(&mut h, "the changed files", |cx| {
        cx.debug_bounds("changed-file-notes.txt").is_some()
    });
    let top = h.cx.debug_bounds("changed-file-big.txt").unwrap().top();
    click(&mut h, "changed-file-notes.txt");
    wait_for_rows(&mut h, 80);
    click(&mut h, "changed-file-big.txt");
    wait_for_rows(&mut h, 86);
    for _ in 0..100 {
        let next = h.cx.debug_bounds("changed-file-notes.txt");
        if next.is_some_and(|next| next.top() < top + px(100.)) {
            break;
        }
        scroll_down(&mut h, 50.);
    }
    assert!(h.cx.debug_bounds("pinned-file-big.txt").is_some());

    h.panel
        .update(&mut h.cx, |panel, cx| panel.set_width(MAX_WIDTH, cx));
    redraw(&mut h.cx);

    let next = h.cx.debug_bounds("changed-file-notes.txt");
    assert!(next.is_none_or(|next| next.top() < top), "{next:?}");
    let pinned = h.cx.debug_bounds("pinned-file-notes.txt").unwrap();
    assert_eq!(pinned.top(), top);
}

#[gpui_kit::test]
fn the_wheel_over_a_pinned_header_scrolls_the_list_and_not_what_it_covers(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "pinned-wheel");
    h.cx.update(|_, cx| {
        hoshi_ui::theme::set_fonts(
            hoshi_ui::theme::Fonts {
                word_wrap: false,
                ..Default::default()
            },
            cx,
        )
    });
    let long = "x".repeat(400);
    let added: String = (0..80).map(|_| format!("+{long}\n")).collect();
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, cx| {
        files.show_diff("a.txt", &format!("@@ -0,0 +1,80 @@\n{added}"), cx)
    });
    redraw(&mut h.cx);
    scroll_down(&mut h, 300.);
    let wheel = |h: &mut Harness, x: f32, y: f32| {
        let pinned = h.cx.debug_bounds("pinned-file-a.txt").unwrap();
        h.cx.simulate_event(gpui_kit::ScrollEvent {
            position: pinned.center(),
            delta: gpui_kit::ScrollDelta::Pixels(point(px(x), px(y))),
            ..Default::default()
        });
        redraw(&mut h.cx);
    };

    wheel(&mut h, -120., 0.);
    assert_eq!(
        files.read_with(&h.cx, |files, _| files.scroll_of("a.txt")),
        px(0.)
    );

    wheel(&mut h, 0., 295.);
    assert!(h.cx.debug_bounds("pinned-file-a.txt").is_some());
    wheel(&mut h, 0., 50.);
    assert!(h.cx.debug_bounds("pinned-file-a.txt").is_none());
    let header = h.cx.debug_bounds("changed-file-a.txt").unwrap();
    assert_eq!(header.top(), top);
}

#[gpui_kit::test]
fn a_pull_requests_diff_pins_its_header_too(cx: &mut TestAppContext) {
    use super::pull_request::Tab;
    let mut h = harness(cx, "pr-pinned", 0);
    let surface = pull_request_surface(&mut h, Arc::new(FakeForge::default()));
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    let added: String = (0..80).map(|n| format!("+line {n}\n")).collect();
    files.update(&mut h.cx, |files, cx| {
        files.show_diff("src/other.rs", &format!("@@ -0,0 +1,80 @@\n{added}"), cx)
    });
    redraw(&mut h.cx);
    let top =
        h.cx.debug_bounds("changed-file-src/other.rs")
            .unwrap()
            .top();

    scroll_down(&mut h, 300.);

    let pinned = h.cx.debug_bounds("pinned-file-src/other.rs").unwrap();
    assert_eq!(pinned.top(), top);
}

fn selected(h: &mut Harness) -> String {
    h.cx.update(gpui_kit::base::TextSelection::selected_text)
}

fn drag(h: &mut Harness, to: Point<gpui_kit::Pixels>) {
    h.cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
    redraw(&mut h.cx);
}

fn press_at(h: &mut Harness, at: Point<gpui_kit::Pixels>) {
    h.cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
}

/// Checks that `text` is whole lines of the old side of `big.txt` in a row, up to `last`.
fn assert_old_lines(text: &str, last: usize, at_least: usize) {
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= at_least, "{text}");
    let first = last + 1 - lines.len();
    for (line, number) in lines.iter().zip(first..) {
        assert_eq!(*line, format!("old {number}"));
    }
}

/// Presses past the end of a line near the bottom, which is `old {number}`.
fn press_low(h: &mut Harness, top: gpui_kit::Pixels) -> (Point<gpui_kit::Pixels>, usize) {
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let from = point(left + px(300.), top + px(400.));
    press_at(h, from);
    drag(h, point(left + px(94.), from.y));
    let line = selected(h);
    let number = line.trim_start_matches("old ").parse().expect("a line");
    (from, number)
}

#[gpui_kit::test]
fn a_selection_dragged_past_the_top_keeps_the_lines_that_left_the_view(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-far");
    scroll_down(&mut h, 900.);
    let (from, last) = press_low(&mut h, top);
    drag(&mut h, point(from.x - px(206.), top - px(30.)));
    for _ in 0..60 {
        advance(&mut h, Duration::from_millis(50));
    }

    let text = selected(&mut h);
    assert!(text.ends_with(&format!("\nold {last}")), "{text}");
    assert!(text.contains("old 0\nold 1\n"), "{text}");
    assert_eq!(text.matches("\nold ").count(), last + 1, "{text}");
}

#[gpui_kit::test]
fn a_selection_stays_after_its_lines_scroll_away(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-scrolled");
    scroll_down(&mut h, 600.);
    let (from, last) = press_low(&mut h, top);
    let to = point(from.x - px(206.), top + px(100.));
    drag(&mut h, to);
    h.cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    let before = selected(&mut h);
    assert_old_lines(&before, last, 10);

    scroll_down(&mut h, 2000.);
    assert_eq!(selected(&mut h), before);

    std::fs::write(h.dir.join("project").join("a.txt"), "first\n").unwrap();
    let files = diff_files(&h);
    files.update(&mut h.cx, |files, cx| files.reload(cx));
    wait_until(&mut h, "the new file", |cx| {
        files.read_with(cx, |files, _| files.has("a.txt"))
    });
    assert_eq!(
        selected(&mut h),
        before,
        "a file listed before moves nothing"
    );
}

#[gpui_kit::test]
fn a_selection_dragged_onto_the_pinned_header_stops_below_it(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-pinned");
    scroll_down(&mut h, 600.);
    let (from, last) = press_low(&mut h, top);
    let pinned = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    let x = from.x - px(206.);
    drag(&mut h, point(x, pinned.bottom() + px(1.)));
    let below = selected(&mut h);
    assert_old_lines(&below, last, 10);

    drag(&mut h, point(x, pinned.bottom() - px(4.)));

    assert_eq!(selected(&mut h), below);
}

#[gpui_kit::test]
fn a_double_click_selects_a_word_and_dragging_it_extends_by_words(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-words");
    scroll_down(&mut h, 600.);
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let at = point(left + px(112.), top + px(200.));
    h.cx.simulate_click(at, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.simulate_event(gpui_kit::MouseDownEvent {
        position: at,
        button: MouseButton::Left,
        click_count: 2,
        ..Default::default()
    });
    redraw(&mut h.cx);
    assert_eq!(selected(&mut h), "old");

    drag(&mut h, point(at.x, at.y + px(60.)));
    let text = selected(&mut h);
    assert!(
        text.starts_with("old ") && text.ends_with("\nold"),
        "{text}"
    );
}

fn double_press(h: &mut Harness, at: Point<gpui_kit::Pixels>) {
    h.cx.simulate_click(at, Modifiers::default());
    redraw(&mut h.cx);
    h.cx.simulate_event(gpui_kit::MouseDownEvent {
        position: at,
        button: MouseButton::Left,
        click_count: 2,
        ..Default::default()
    });
    redraw(&mut h.cx);
}

#[gpui_kit::test]
fn the_wheel_keeps_the_word_a_selection_by_words_began_in(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-words-wheel");
    scroll_down(&mut h, 600.);
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let at = point(left + px(112.), top + px(200.));
    double_press(&mut h, at);
    let to = point(at.x, at.y + px(60.));
    drag(&mut h, to);
    let first = |text: &str| text.lines().next().unwrap().to_owned();
    let before = selected(&mut h);

    for _ in 0..4 {
        h.cx.simulate_event(gpui_kit::ScrollEvent {
            position: to,
            delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-45.))),
            ..Default::default()
        });
        redraw(&mut h.cx);
        assert_eq!(first(&selected(&mut h)), first(&before));
    }
    drag(&mut h, point(to.x, to.y + px(1.)));
    let after = selected(&mut h);
    assert_eq!(first(&after), first(&before));
    assert!(
        after.lines().count() > before.lines().count() + 6,
        "{after}"
    );
}

#[gpui_kit::test]
fn a_selection_from_a_comment_takes_only_the_lines_below_it(cx: &mut TestAppContext) {
    use super::pull_request::Tab;
    let mut h = harness(cx, "select-remark", 0);
    let surface = pull_request_surface(&mut h, Arc::new(FakeForge::default()));
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    let added: String = (1..9).map(|n| format!("+line {n}\n")).collect();
    files.update(&mut h.cx, |files, cx| {
        files.show_diff("src/panel.rs", &format!("@@ -0,0 +1,8 @@\n{added}"), cx)
    });
    redraw(&mut h.cx);
    let reply = h.cx.debug_bounds("reply-r1").unwrap();
    let row = |h: &mut Harness, line: u32| {
        let selector: &'static str =
            Box::leak(format!("comment-line-src/panel.rs:New:{line}").into_boxed_str());
        h.cx.debug_bounds(selector).unwrap()
    };
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let mut y = row(&mut h, 3).bottom() + px(8.);
    let from = loop {
        assert!(y < reply.top(), "the comment has text");
        let at = (0..30)
            .map(|step| point(left + px(20. + 6. * step as f32), y))
            .find(|at| {
                h.cx.update(|window, cx| {
                    window.dispatch_event(
                        gpui_kit::PlatformInput::MouseMove(gpui_kit::MouseMoveEvent {
                            position: *at,
                            pressed_button: None,
                            modifiers: Modifiers::default(),
                        }),
                        cx,
                    );
                    gpui_kit::base::TextSelection::is_selectable_at(*at, window, cx)
                })
            });
        if let Some(at) = at {
            break at;
        }
        y += px(4.);
    };
    press_at(&mut h, from);
    let below = row(&mut h, 5).center();

    drag(&mut h, point(left + px(300.), below.y));

    let text = selected(&mut h);
    assert!(text.contains("line 4\nline 5"), "{text}");
    for above in ["line 1", "line 2", "line 3", "line 6"] {
        assert!(!text.contains(above), "{text}");
    }
}

#[gpui_kit::test]
fn a_selection_goes_with_the_line_it_ended_in(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-lost");
    scroll_down(&mut h, 600.);
    let (from, _) = press_low(&mut h, top);
    let to = point(from.x - px(206.), top + px(100.));
    drag(&mut h, to);
    h.cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
    assert!(!selected(&mut h).is_empty());
    let files = diff_files(&h);
    let big = h.dir.join("project").join("big.txt");
    let changed = std::fs::read_to_string(&big).unwrap();
    let kept: String = (0..60).map(|n| format!("old {n}\n")).collect();

    for text in [format!("new\n{kept}"), changed] {
        std::fs::write(&big, text).unwrap();
        let shown = rows(&h);
        files.update(&mut h.cx, |files, cx| files.reload(cx));
        wait_until(&mut h, "the diff read again", |cx| {
            files.read_with(cx, |files, _| {
                files.is_current("big.txt") && files.row_count() != shown
            })
        });
        assert_eq!(selected(&mut h), "");
    }
}

#[gpui_kit::test]
fn a_line_picked_before_is_not_picked_under_the_pinned_header(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-covered");
    scroll_down(&mut h, 600.);
    let (from, last) = press_low(&mut h, top);
    let pinned = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    let at = point(from.x - px(206.), pinned.bottom() + px(30.));
    drag(&mut h, at);
    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-40.))),
        ..Default::default()
    });
    redraw(&mut h.cx);
    drag(&mut h, point(at.x, pinned.bottom() + px(1.)));
    let below = selected(&mut h);
    assert_old_lines(&below, last, 5);

    drag(&mut h, point(at.x, at.y - px(40.)));

    assert_eq!(selected(&mut h), below);
}

#[gpui_kit::test]
fn a_double_click_works_on_a_line_the_pinned_header_covers_in_part(cx: &mut TestAppContext) {
    let (mut h, _) = two_long_diffs(cx, "select-half");
    scroll_down(&mut h, 600.);
    let pinned = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    for _ in 0..7 {
        scroll_down(&mut h, 3.);
        let at = point(left + px(112.), pinned.bottom() + px(2.));
        double_press(&mut h, at);
        assert_eq!(selected(&mut h), "old");
        h.cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        redraw(&mut h.cx);
    }
}

fn release(h: &mut Harness, at: Point<gpui_kit::Pixels>) {
    h.cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
    redraw(&mut h.cx);
}

fn shift_click(h: &mut Harness, at: Point<gpui_kit::Pixels>) {
    h.cx.simulate_click(at, Modifiers::shift());
    redraw(&mut h.cx);
}

fn wheel_at(h: &mut Harness, at: Point<gpui_kit::Pixels>, x: f32, y: f32) {
    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: at,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(x), px(y))),
        ..Default::default()
    });
    redraw(&mut h.cx);
}

fn set_word_wrap(h: &mut Harness, word_wrap: bool) {
    h.cx.update(|_, cx| {
        let fonts = hoshi_ui::theme::Fonts {
            word_wrap,
            ..Default::default()
        };
        hoshi_ui::theme::set_fonts(fonts, cx)
    });
}

/// Writes `big.txt` and waits for its open diff to show it.
fn rewrite_big(h: &mut Harness, text: &str) {
    let files = diff_files(h);
    let shown = rows(h);
    std::fs::write(h.dir.join("project").join("big.txt"), text).unwrap();
    files.update(&mut h.cx, |files, cx| files.reload(cx));
    wait_until(h, "the diff read again", |cx| {
        files.read_with(cx, |files, _| {
            files.is_current("big.txt") && files.row_count() != shown
        })
    });
}

#[gpui_kit::test]
fn a_selection_released_after_the_wheel_ends_under_the_pointer(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-wheel-release");
    scroll_down(&mut h, 900.);
    let (from, last) = press_low(&mut h, top);
    let to = point(from.x - px(206.), top + px(200.));
    drag(&mut h, to);
    let before = selected(&mut h).lines().count();

    wheel_at(&mut h, to, 0., 100.);
    release(&mut h, to);

    let text = selected(&mut h);
    assert_old_lines(&text, last, before + 4);
}

#[gpui_kit::test]
fn dragging_by_words_onto_the_pinned_header_stops_below_it(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-words-pinned");
    scroll_down(&mut h, 600.);
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let at = point(left + px(112.), top + px(200.));
    double_press(&mut h, at);
    let pinned = h.cx.debug_bounds("pinned-file-big.txt").unwrap();
    drag(&mut h, point(at.x, pinned.bottom() + px(1.)));
    let below = selected(&mut h);
    assert!(below.lines().count() > 4, "{below}");

    for y in [12., 8., 4., 1.] {
        drag(&mut h, point(at.x, pinned.top() + px(y)));
        let text = selected(&mut h);
        assert_eq!(text.lines().count(), below.lines().count(), "{text}");
    }
}

#[gpui_kit::test]
fn a_selection_does_not_pass_to_the_line_that_takes_its_place(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-replaced");
    let changed: String = (0..60).map(|n| format!("new {n}\n")).collect();
    let partly: String = (0..60)
        .map(|n| format!("{} {n}\n", if n < 10 { "old" } else { "new" }))
        .collect();
    scroll_down(&mut h, 600.);
    let (from, _) = press_low(&mut h, top);
    release(&mut h, from);
    assert!(!selected(&mut h).is_empty());
    rewrite_big(&mut h, &partly);
    assert_eq!(selected(&mut h), "");

    let at = point(from.x, top + px(300.));
    h.cx.simulate_click(at, Modifiers::default());
    redraw(&mut h.cx);
    rewrite_big(&mut h, &changed);
    shift_click(&mut h, point(at.x, at.y - px(100.)));
    assert_eq!(selected(&mut h), "");
}

#[gpui_kit::test]
fn a_selection_from_the_chat_stays_when_the_diff_scrolls(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-chat");
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    press_at(&mut h, point(px(4.), px(8.)));
    let to = point(left + px(300.), top + px(200.));
    drag(&mut h, to);
    release(&mut h, to);
    let before = selected(&mut h);
    assert!(
        before.contains("chat") && before.contains("old 0\nold 1\n"),
        "{before}"
    );

    for _ in 0..3 {
        scroll_down(&mut h, 60.);
        assert_eq!(selected(&mut h), before);
    }
}

#[gpui_kit::test]
fn a_shift_click_after_scrolling_sideways_selects_what_passed(cx: &mut TestAppContext) {
    let mut h = harness(cx, "select-sideways", 0);
    let long = "0123456789".repeat(40);
    std::fs::write(
        h.dir.join("project").join("notes.txt"),
        format!("one\n{long}\n"),
    )
    .unwrap();
    set_word_wrap(&mut h, false);
    open_notes(&mut h, 5);
    let header = h.cx.debug_bounds("changed-file-notes.txt").unwrap();
    let left = header.left() + px(200.);
    let at = (0..12)
        .map(|step| point(left, header.bottom() + px(10. * step as f32 + 5.)))
        .find(|at| {
            press_at(&mut h, *at);
            drag(&mut h, point(at.x + px(60.), at.y));
            release(&mut h, *at + point(px(60.), px(0.)));
            let text = selected(&mut h);
            !text.is_empty() && long.contains(&text)
        })
        .expect("the long line");
    h.cx.simulate_click(at, Modifiers::default());
    redraw(&mut h.cx);
    assert_eq!(selected(&mut h), "");

    wheel_at(&mut h, at, -120., 0.);
    shift_click(&mut h, at);

    let text = selected(&mut h);
    assert!(text.len() > 5 && long.contains(&text), "{text:?}");
}

#[gpui_kit::test]
fn scrolling_another_file_sideways_keeps_where_a_selection_began(cx: &mut TestAppContext) {
    let mut h = harness(cx, "select-other-sideways", 1);
    let words = |letter: &str| {
        (0..100)
            .map(|n| format!("{letter}{n:03} "))
            .collect::<String>()
    };
    let project = h.dir.join("project");
    std::fs::write(project.join("big.txt"), words("b")).unwrap();
    std::fs::write(project.join("notes.txt"), words("w")).unwrap();
    set_word_wrap(&mut h, false);
    open_notes(&mut h, 4);
    click(&mut h, "changed-file-big.txt");
    wait_for_rows(&mut h, 8);
    let left = h.cx.debug_bounds("right-panel").unwrap().left() + px(300.);
    let top = h.cx.debug_bounds("changed-file-big.txt").unwrap().bottom();
    let mut row_of = |letter: &str| {
        (0..40)
            .map(|step| point(left, top + px(8. * step as f32 + 4.)))
            .find(|at| {
                double_press(&mut h, *at);
                release(&mut h, *at);
                let text = selected(&mut h);
                text.len() == 4 && text.starts_with(letter)
            })
            .expect("the long line")
    };
    let (other, at) = (row_of("b"), row_of("w"));
    let word = selected(&mut h);

    wheel_at(&mut h, other, -120., 0.);
    shift_click(&mut h, point(at.x - px(80.), at.y));
    let text = selected(&mut h);
    assert!(text.len() > 4 && text.ends_with(&word), "{text:?}");

    h.cx.simulate_click(at, Modifiers::default());
    redraw(&mut h.cx);
    wheel_at(&mut h, other, -120., 0.);
    shift_click(&mut h, point(at.x - px(120.), at.y));
    assert!(selected(&mut h).len() > 5);
}

#[gpui_kit::test]
fn a_selection_by_words_extends_after_a_long_jump_and_back(cx: &mut TestAppContext) {
    let (mut h, top) = two_long_diffs(cx, "select-words-jump");
    scroll_down(&mut h, 600.);
    let left = h.cx.debug_bounds("right-panel").unwrap().left();
    let at = point(left + px(112.), top + px(300.));
    let above = point(at.x, at.y - px(100.));
    double_press(&mut h, at);
    release(&mut h, at);
    shift_click(&mut h, above);
    let expected = selected(&mut h);
    assert!(expected.lines().count() > 4, "{expected}");

    double_press(&mut h, at);
    release(&mut h, at);
    assert_eq!(selected(&mut h), "old");
    scroll_down(&mut h, 2000.);
    scroll_down(&mut h, -2000.);
    shift_click(&mut h, above);

    let text = selected(&mut h);
    let ending = expected.lines().rev().take(2).collect::<Vec<_>>();
    assert_eq!(text.lines().rev().take(2).collect::<Vec<_>>(), ending);
    press_at(&mut h, point(left + px(94.), above.y));
    drag(&mut h, point(left + px(300.), above.y));
    assert_eq!(text.lines().next().unwrap(), selected(&mut h));
}

#[gpui_kit::test]
fn a_drag_below_the_panel_leaves_the_unseen_rest_of_a_long_line(cx: &mut TestAppContext) {
    let mut h = harness(cx, "select-long-line", 3);
    let long = "word ".repeat(1200);
    std::fs::write(h.dir.join("project").join("big.txt"), &long).unwrap();
    set_word_wrap(&mut h, true);
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx);
        panel.set_width(super::MIN_WIDTH, cx);
    });
    wait_until(&mut h, "the changed files", |cx| {
        cx.debug_bounds("changed-file-big.txt").is_some()
    });
    click(&mut h, "changed-file-big.txt");
    wait_for_rows(&mut h, 6);
    let header = h.cx.debug_bounds("changed-file-big.txt").unwrap();
    let panel = h.cx.debug_bounds("right-panel").unwrap();
    press_at(
        &mut h,
        point(header.left() + px(94.), header.bottom() + px(30.)),
    );

    drag(
        &mut h,
        point(header.left() + px(120.), panel.bottom() + px(2.)),
    );

    let text = selected(&mut h);
    let taken = text.lines().last().unwrap().len();
    assert!(taken > 200 && taken < long.len() / 2, "{taken}");
}

/// The forge as far as the panel's actions go: it records each change.
#[derive(Default)]
struct FakeForge {
    actions: std::sync::Mutex<Vec<hoshi_core::PullRequestAction>>,
    refuse: std::sync::Mutex<Option<String>>,
}

impl super::pull_request::PullRequestForge for FakeForge {
    fn act(
        &self,
        _: &str,
        url: &str,
        forge_id: &str,
        action: &hoshi_core::PullRequestAction,
    ) -> Result<(), hoshi_core::CommandError> {
        assert_eq!(url, pull_request().url);
        assert_eq!(forge_id, "PR_1");
        if let Some(detail) = self.refuse.lock().unwrap().take() {
            return Err(hoshi_core::CommandError::ForgeRejected { detail });
        }
        self.actions.lock().unwrap().push(action.clone());
        Ok(())
    }

    fn reviewer_candidates(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Vec<hoshi_core::ReviewerCandidate>, hoshi_core::CommandError> {
        Ok(["nxtvoid", "ana", "bo"]
            .map(|login| hoshi_core::ReviewerCandidate {
                id: format!("id-{login}"),
                login: login.into(),
                name: None,
                shares_login: false,
            })
            .to_vec())
    }

    fn labels(
        &self,
        _: &str,
    ) -> Result<Vec<hoshi_core::PullRequestLabel>, hoshi_core::CommandError> {
        Ok(vec![
            hoshi_core::PullRequestLabel {
                name: "ui".into(),
                color: "0e8a16".into(),
            },
            hoshi_core::PullRequestLabel {
                name: "bug".into(),
                color: "d73a4a".into(),
            },
        ])
    }
}

fn pull_request_surface(
    h: &mut Harness,
    forge: Arc<FakeForge>,
) -> Entity<super::pull_request::PullRequestSurface> {
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.pull_requests.insert("t".into(), pull_request());
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail()));
        cx.notify();
    });
    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::PullRequest, cx)
    });
    redraw(&mut h.cx);
    let surface = h
        .panel
        .read_with(&h.cx, |panel, _| {
            panel.views.values().find_map(|view| match view {
                SurfaceView::PullRequest(view) => Some(view.clone()),
                _ => None,
            })
        })
        .expect("the pull request view");
    surface.update(&mut h.cx, |surface, _| surface.set_forge(forge));
    surface
}

fn actions(forge: &FakeForge) -> Vec<hoshi_core::PullRequestAction> {
    forge.actions.lock().unwrap().clone()
}

#[gpui_kit::test]
fn a_message_the_agent_does_not_get_says_so(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pr-message-refused", 0);
    let surface = pull_request_surface(&mut h, Arc::new(FakeForge::default()));
    surface.update(&mut h.cx, |surface, cx| {
        surface.address_comments("Address them".into(), cx)
    });
    redraw(&mut h.cx);
    assert_eq!(
        surface.read_with(&h.cx, |surface, _| surface.error().map(str::to_owned)),
        Some(crate::m::forge_error_unavailable())
    );
    assert!(h.cx.debug_bounds("pr-error").is_some(), "the error shows");
}

#[gpui_kit::test]
fn switching_prs_replaces_the_code_view_and_unlinking_drops_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pr-code-switch", 0);
    let surface = pull_request_surface(&mut h, Arc::new(FakeForge::default()));
    surface.update(&mut h.cx, |s, cx| {
        s.select(super::pull_request::Tab::Code, cx)
    });
    let first = surface.read_with(&h.cx, |s, _| s.code_id().unwrap());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        let pr = workspace.pull_requests.get_mut("t").unwrap();
        pr.number = 52;
        pr.url = "https://example.com/pull/52".into();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert_ne!(surface.read_with(&h.cx, |s, _| s.code_id().unwrap()), first);
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.pull_requests.remove("t");
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(surface.read_with(&h.cx, |s, _| s.code_id().is_none()));
}

#[gpui_kit::test]
fn drafts_survive_refresh_but_cannot_be_saved_to_another_pr(cx: &mut TestAppContext) {
    use super::pull_request::Editing;
    let mut h = harness(cx, "pr-draft-switch", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    let reply = Editing::Reply("r1".into());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_body(window, cx);
        surface.type_into(&Editing::Body, "Draft body", window, cx);
        surface.start_reply("r1".into(), window, cx);
        surface.type_into(&reply, "Draft reply", window, cx);
    });
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.pull_requests.get_mut("t").unwrap().updated_at = "2026-12-02T09:00:00Z".into();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(surface.read_with(&h.cx, |s, _| s.is_editing(&Editing::Body)
        && s.is_editing(&reply)));
    h.workspace.update(&mut h.cx, |workspace, _| {
        let pr = workspace.pull_requests.get_mut("t").unwrap();
        pr.number = 43;
        pr.url = "https://example.com/pull/43".into();
    });
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.save(Editing::Body, window, cx);
        assert!(!surface.is_pending());
    });
    h.workspace.update(&mut h.cx, |_, cx| cx.notify());
    redraw(&mut h.cx);
    assert!(
        surface.read_with(&h.cx, |s, _| !s.is_editing(&Editing::Body)
            && !s.is_editing(&reply))
    );
    assert!(actions(&forge).is_empty());
}

#[gpui_kit::test]
fn detail_cleared_preserves_unsent_drafts_on_same_url_and_clears_error_on_return(
    cx: &mut TestAppContext,
) {
    use super::pull_request::Editing;
    let mut h = harness(cx, "pr-detail-cleared-drafts", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge);
    let reply = Editing::Reply("r1".into());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_body(window, cx);
        surface.type_into(&Editing::Body, "Draft body", window, cx);
        surface.start_reply("r1".into(), window, cx);
        surface.type_into(&reply, "Draft reply", window, cx);
    });

    (h.notify)(hoshi_engine::Notification::PullRequestDetailCleared(
        "t".into(),
    ));
    redraw(&mut h.cx);
    h.workspace.read_with(&h.cx, |workspace, _| {
        assert_eq!(workspace.pull_request_detail_revisions.get("t"), Some(&1));
        assert!(!workspace.pull_request_details.contains_key("t"));
    });
    assert!(surface.read_with(&h.cx, |s, _| s.is_editing(&Editing::Body)
        && s.is_editing(&reply)));

    let url = pull_request().url;
    h.workspace.update(&mut h.cx, |workspace, cx| {
        assert!(!workspace.apply_cached_pull_request_detail("t", &url, 0, detail(), cx));
        assert!(!workspace.pull_request_details.contains_key("t"));
    });

    (h.notify)(hoshi_engine::Notification::PullRequestDetail(
        hoshi_core::ThreadPullRequestDetail {
            thread_id: "t".into(),
            detail: None,
        },
    ));
    redraw(&mut h.cx);
    h.workspace.read_with(&h.cx, |workspace, _| {
        assert_eq!(workspace.pull_request_details.get("t"), Some(&None));
    });

    (h.notify)(hoshi_engine::Notification::PullRequestDetailCleared(
        "t".into(),
    ));
    redraw(&mut h.cx);
    h.workspace.update(&mut h.cx, |workspace, cx| {
        assert_eq!(workspace.pull_request_detail_revisions.get("t"), Some(&2));
        assert!(!workspace.pull_request_details.contains_key("t"));
        assert!(!workspace.apply_cached_pull_request_detail("t", &url, 1, detail(), cx));
        assert!(workspace.apply_cached_pull_request_detail("t", &url, 2, detail(), cx));
        assert!(
            workspace
                .pull_request_details
                .get("t")
                .and_then(Option::as_ref)
                .is_some()
        );
    });
    assert!(surface.read_with(&h.cx, |s, _| s.is_editing(&Editing::Body)
        && s.is_editing(&reply)));
}

#[gpui_kit::test]
fn a_reply_goes_to_its_review_thread_and_a_refusal_shows_the_forges_words(cx: &mut TestAppContext) {
    use super::pull_request::Editing;
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-reply", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    let reply = Editing::Reply("r1".into());

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_reply("r1".into(), window, cx);
        surface.type_into(&reply, "Renamed it", window, cx);
    });
    redraw(&mut h.cx);
    *forge.refuse.lock().unwrap() = Some("Thread is outdated".into());
    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert_eq!(
        surface.read_with(&h.cx, |surface, _| surface.error().map(str::to_owned)),
        Some("Thread is outdated".into())
    );
    assert!(h.cx.debug_bounds("pr-error").is_some(), "the error shows");
    assert!(surface.read_with(&h.cx, |surface, _| surface.is_editing(&reply)));

    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge),
        [PullRequestAction::ReplyToThread {
            thread_id: "r1".into(),
            body: "Renamed it".into(),
        }]
    );
    assert!(h.cx.debug_bounds("pr-error").is_none(), "the error clears");
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&reply)));

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_reply("r1".into(), window, cx)
    });
    redraw(&mut h.cx);
    h.cx.simulate_keystrokes("escape");
    redraw(&mut h.cx);
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&reply)));
}

#[gpui_kit::test]
fn a_comment_being_written_follows_its_line_when_the_diff_changes(cx: &mut TestAppContext) {
    use super::pull_request::{Editing, Tab};
    use hoshi_core::{DiffPlace, DiffSide, PullRequestAction};
    let mut h = harness(cx, "pr-line-moves", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    let show = |h: &mut Harness, diff: &str| {
        files.update(&mut h.cx, |files, cx| {
            files.show_diff("src/other.rs", diff, cx)
        });
        redraw(&mut h.cx);
    };
    let at = |line| DiffPlace {
        path: "src/other.rs".into(),
        line,
        side: DiffSide::New,
    };
    let writing = |h: &Harness, line| {
        surface.read_with(&h.cx, |surface, _| {
            surface.is_editing(&Editing::Line(at(line)))
        })
    };
    show(&mut h, "@@ -1,3 +1,4 @@\n {\n+let a = 1;\n }\n {");
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_line(at(2), window, cx);
        surface.type_into(&Editing::Line(at(2)), "Why?", window, cx);
        surface.start_line(at(3), window, cx);
        surface.type_into(&Editing::Line(at(3)), "Close it", window, cx);
    });

    files.update(&mut h.cx, |files, cx| files.reload(cx));
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.send_text(Editing::Line(at(2)), false, window, cx);
    });
    show(&mut h, "@@ -1,3 +1,5 @@\n {\n+// new\n+let a = 1;\n }\n {");
    assert!(!writing(&h, 2) && writing(&h, 3) && writing(&h, 4));
    assert!(h.cx.debug_bounds("line-adrift").is_none());

    show(&mut h, "@@ -1,3 +1,4 @@\n {\n+// new\n }\n {");
    assert!(h.cx.debug_bounds("line-adrift").is_some());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        for line in [3, 4] {
            surface.send_text(Editing::Line(at(line)), false, window, cx);
        }
    });
    redraw(&mut h.cx);
    let said = |body: &str, line| PullRequestAction::CommentOnLine {
        place: at(line),
        body: body.into(),
        pending: false,
    };
    assert_eq!(
        actions(&forge),
        [said("Close it", 3)],
        "not while the diff was read again, nor without a line"
    );

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_line(at(2), window, cx);
        surface.send_text(Editing::Line(at(2)), false, window, cx);
    });
    redraw(&mut h.cx);
    assert_eq!(actions(&forge).last(), Some(&said("Why?", 2)));
    assert!(h.cx.debug_bounds("line-adrift").is_none());

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_line(at(1), window, cx);
        surface.type_into(&Editing::Line(at(1)), "Still true", window, cx);
    });
    let gone = "@@ -1,1 +1,1 @@\n-old\n+new";
    files.update(&mut h.cx, |files, cx| {
        files.show_diff("src/panel.rs", gone, cx)
    });
    redraw(&mut h.cx);
    let moved = DiffPlace {
        path: "src/panel.rs".into(),
        ..at(1)
    };
    let sent = actions(&forge).len();
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.send_text(Editing::Line(at(1)), false, window, cx);
        surface.start_line(moved.clone(), window, cx);
        surface.send_text(Editing::Line(moved.clone()), false, window, cx);
    });
    redraw(&mut h.cx);
    let expected = PullRequestAction::CommentOnLine {
        place: moved,
        body: "Still true".into(),
        pending: false,
    };
    assert_eq!(
        actions(&forge)[sent..],
        [expected],
        "its file left the diff"
    );
}

#[gpui_kit::test]
fn a_comment_being_written_keeps_its_line_through_a_superseded_diff(cx: &mut TestAppContext) {
    use super::pull_request::{Editing, Tab};
    use hoshi_core::{DiffPlace, DiffSide, PullRequestAction};
    let mut h = harness(cx, "pr-superseded", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    let place = DiffPlace {
        path: "src/other.rs".into(),
        line: 2,
        side: DiffSide::New,
    };
    let both = "@@ -1,2 +1,6 @@\n {\n+run();\n }\n+[\n+run();\n+]";
    files.update(&mut h.cx, |files, cx| {
        files.show_diff("src/other.rs", both, cx)
    });
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_line(place.clone(), window, cx);
        surface.type_into(&Editing::Line(place.clone()), "Why?", window, cx);
    });

    files.update(&mut h.cx, |files, cx| {
        let moved = "@@ -1,2 +1,5 @@\n {\n }\n+[\n+run();\n+]";
        files.show_superseded_diff("src/other.rs", moved, cx)
    });
    let send = |h: &mut Harness| {
        surface.update_in(&mut h.cx, |surface, window, cx| {
            surface.send_text(Editing::Line(place.clone()), false, window, cx);
        });
        redraw(&mut h.cx);
    };
    send(&mut h);
    assert_eq!(actions(&forge), [], "not against an old diff");

    files.update(&mut h.cx, |files, cx| {
        files.show_diff("src/other.rs", both, cx)
    });
    send(&mut h);
    let expected = PullRequestAction::CommentOnLine {
        place: place.clone(),
        body: "Why?".into(),
        pending: false,
    };
    assert_eq!(actions(&forge), [expected]);
}

#[gpui_kit::test]
fn a_comment_on_a_line_goes_at_once_or_waits_in_the_review(cx: &mut TestAppContext) {
    use super::pull_request::{Editing, Tab};
    use hoshi_core::{DiffPlace, DiffSide, PendingComment, PullRequestAction, ReviewVerdict};
    let mut h = harness(cx, "pr-line-comment", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    files.update(&mut h.cx, |files, cx| {
        let diff = "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three";
        files.show_diff("src/panel.rs", diff, cx)
    });
    redraw(&mut h.cx);
    assert_eq!(files.read_with(&h.cx, |files, _| files.row_count()), 7);
    assert!(
        h.cx.debug_bounds("reply-r1").is_some(),
        "the open thread shows under its line"
    );

    click(&mut h, "comment-line-src/panel.rs:Old:2");
    let place = DiffPlace {
        path: "src/panel.rs".into(),
        line: 2,
        side: DiffSide::Old,
    };
    let editing = Editing::Line(place.clone());
    assert!(surface.read_with(&h.cx, |surface, _| surface.is_editing(&editing)));
    assert!(
        h.cx.debug_bounds("pr-editor-line-src/panel.rs:Old:2")
            .is_some()
    );
    let write = |h: &mut Harness, text: &str| {
        surface.update_in(&mut h.cx, |surface, window, cx| {
            surface.start_line(place.clone(), window, cx);
            surface.type_into(&editing, text, window, cx);
        });
        redraw(&mut h.cx);
    };
    write(&mut h, "Why?");
    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&editing)));
    write(&mut h, "Later");
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.send_text(editing.clone(), true, window, cx)
    });
    redraw(&mut h.cx);
    let on_line = |body: &str, pending| PullRequestAction::CommentOnLine {
        place: place.clone(),
        body: body.into(),
        pending,
    };
    assert_eq!(
        actions(&forge),
        [on_line("Why?", false), on_line("Later", true)]
    );

    assert!(h.cx.debug_bounds("review-bar").is_none());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        let detail = workspace.pull_request_details.get_mut("t").unwrap();
        detail.as_mut().unwrap().pending_comments = vec![PendingComment {
            id: "p1".into(),
            thread_id: None,
            path: Some("src/panel.rs".into()),
            line: Some(2),
            side: DiffSide::Old,
            body: "Later".into(),
        }];
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("pending-comment-0").is_some());
    assert!(h.cx.debug_bounds("review-bar").is_some());

    write(&mut h, "One more");
    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge).last(),
        Some(&on_line("One more", true)),
        "GitHub takes no comment at once while a review waits"
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.type_into(&Editing::Review, "Never mind", window, cx);
        surface.discard_review(window, cx);
    });
    advance(&mut h, Duration::from_millis(500));
    press(&mut h, "enter");
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(
        actions(&forge).last(),
        Some(&PullRequestAction::DiscardReview {
            comments: vec!["p1".into()]
        })
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.submit_review(ReviewVerdict::Comment, window, cx)
    });
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge).last(),
        Some(&PullRequestAction::SubmitReview {
            verdict: ReviewVerdict::Comment,
            body: String::new(),
        }),
        "what was discarded isn't kept"
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.type_into(&Editing::Review, "Two things", window, cx);
        surface.submit_review(ReviewVerdict::RequestChanges, window, cx);
    });
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge).last(),
        Some(&PullRequestAction::SubmitReview {
            verdict: ReviewVerdict::RequestChanges,
            body: "Two things".into(),
        })
    );
}

#[gpui_kit::test]
fn a_thread_among_the_lines_grows_with_what_is_written_in_it(cx: &mut TestAppContext) {
    use super::pull_request::Tab;
    let mut h = harness(cx, "pr-line-reply", 0);
    let surface = pull_request_surface(&mut h, Arc::new(FakeForge::default()));
    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Code, cx));
    h.cx.run_until_parked();
    let files = surface.read_with(&h.cx, |surface, _| surface.changed_files().unwrap());
    files.update(&mut h.cx, |files, cx| {
        let diff = "@@ -1,4 +1,4 @@\n one\n-two\n+2\n three\n four";
        files.show_diff("src/panel.rs", diff, cx)
    });
    redraw(&mut h.cx);
    let next = "comment-line-src/panel.rs:New:4";
    // Past the end of the view when it has no bounds.
    let below = |h: &mut Harness| h.cx.debug_bounds(next).map_or(px(9999.), |b| b.top());
    let closed = below(&mut h);
    assert!(closed < px(9999.));

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_reply("r1".into(), window, cx)
    });
    redraw(&mut h.cx);
    let editor = h.cx.debug_bounds("pr-editor-reply-r1").unwrap();
    assert!(editor.bottom() <= below(&mut h), "the next line moves down");
    h.cx.simulate_keystrokes("escape");
    redraw(&mut h.cx);
    assert_eq!(below(&mut h), closed);

    h.workspace.update(&mut h.cx, |workspace, cx| {
        let detail = workspace.pull_request_details.get_mut("t").unwrap();
        let thread = &mut detail.as_mut().unwrap().review_threads[0];
        thread.comments[0].body = "One\n\nTwo\n\nThree\n\nFour".into();
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(below(&mut h) > closed);
}

#[gpui_kit::test]
fn the_title_saves_on_enter_and_comments_empty_once_sent(cx: &mut TestAppContext) {
    use super::pull_request::{Editing, Tab};
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-title", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());

    click(&mut h, "edit-title");
    assert!(surface.read_with(&h.cx, |surface, _| surface.is_editing(&Editing::Title)));
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.type_into(&Editing::Title, "  Port the right panel ", window, cx)
    });
    h.cx.simulate_keystrokes("enter");
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge),
        [PullRequestAction::Edit {
            title: "Port the right panel".into(),
            body: None,
        }]
    );
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&Editing::Title)));

    surface.update(&mut h.cx, |surface, cx| surface.select(Tab::Timeline, cx));
    redraw(&mut h.cx);
    assert!(h.cx.debug_bounds("pr-editor-comment").is_some());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.type_into(&Editing::Comment, "Looks good", window, cx);
        surface.save(Editing::Comment, window, cx);
    });
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge).last(),
        Some(&PullRequestAction::Comment {
            body: "Looks good".into()
        })
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.save(Editing::Comment, window, cx)
    });
    redraw(&mut h.cx);
    assert_eq!(actions(&forge).len(), 2, "the comment box was emptied");
}

#[gpui_kit::test]
fn chips_pickers_and_the_checkout_command(cx: &mut TestAppContext) {
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-pickers", 0);
    let forge = Arc::new(FakeForge::default());
    let mut detail = detail();
    detail.reviewers.push(hoshi_core::Reviewer {
        name: "cy".into(),
        state: hoshi_core::ReviewState::Requested,
    });
    let _surface = pull_request_surface(&mut h, forge.clone());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail));
        cx.notify();
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("remove-reviewer-ana").is_none(),
        "who already reviewed stays"
    );
    click(&mut h, "remove-reviewer-cy");
    click(&mut h, "remove-label-ui");

    click(&mut h, "request-review");
    advance(&mut h, Duration::from_millis(300));
    assert!(
        h.cx.debug_bounds("reviewer-1").is_none(),
        "only bo is left to ask"
    );
    click(&mut h, "reviewer-0");
    assert!(
        h.cx.debug_bounds("reviewer-0").is_none(),
        "the picker closes"
    );

    click(&mut h, "edit-labels");
    click(&mut h, "label-1");
    assert_eq!(
        actions(&forge),
        [
            PullRequestAction::RemoveReviewers {
                names: vec!["cy".into()]
            },
            PullRequestAction::RemoveLabel { name: "ui".into() },
            PullRequestAction::RequestReviewers {
                ids: vec!["id-bo".into()]
            },
            PullRequestAction::AddLabels {
                names: vec!["bug".into()]
            },
        ]
    );
    h.cx.simulate_keystrokes("escape");
    redraw(&mut h.cx);

    click(&mut h, "copy-checkout");
    let copied =
        h.cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("gh pr checkout 42"));
}

/// A key pressed and let go, as dialog buttons answer on release.
fn press(h: &mut Harness, key: &'static str) {
    let keystroke = gpui_kit::Keystroke::parse(key).unwrap();
    h.cx.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    h.cx.simulate_event(gpui_kit::KeyUpEvent { keystroke });
    redraw(&mut h.cx);
}

#[gpui_kit::test]
fn a_merge_confirmation_cannot_follow_a_different_pr(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pr-switch-confirm", 0);
    let forge = Arc::new(FakeForge::default());
    let _surface = pull_request_surface(&mut h, forge.clone());
    click(&mut h, "merge-menu");
    press(&mut h, "down");
    press(&mut h, "enter");
    advance(&mut h, Duration::from_millis(500));
    assert_eq!(
        h.cx.update(|window, cx| hoshi_ui::DialogLayer::open_count(window, cx)),
        1
    );
    h.workspace.update(&mut h.cx, |workspace, cx| {
        let pr = workspace.pull_requests.get_mut("t").unwrap();
        pr.number = 51;
        pr.url = "https://example.com/pull/51".into();
        cx.notify();
    });
    redraw(&mut h.cx);
    press(&mut h, "enter");
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(
        h.cx.update(|window, cx| hoshi_ui::DialogLayer::open_count(window, cx)),
        0
    );
    assert!(actions(&forge).is_empty());
}

#[gpui_kit::test]
fn merging_asks_first_then_merges_with_the_chosen_method(cx: &mut TestAppContext) {
    use hoshi_core::{MergeMethod, PullRequestAction};
    let mut h = harness(cx, "pr-merge", 0);
    let forge = Arc::new(FakeForge::default());
    let _surface = pull_request_surface(&mut h, forge.clone());

    click(&mut h, "merge-menu");
    press(&mut h, "down");
    press(&mut h, "enter");
    advance(&mut h, Duration::from_millis(500));
    assert_eq!(
        h.cx.update(|window, cx| hoshi_ui::DialogLayer::open_count(window, cx)),
        1,
        "the merge asks first"
    );
    assert!(
        actions(&forge).is_empty(),
        "nothing merges before the answer"
    );
    press(&mut h, "enter");
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(
        actions(&forge),
        [PullRequestAction::Merge {
            method: MergeMethod::Squash
        }]
    );
}

fn file_rows(h: &Harness) -> Option<(usize, usize)> {
    h.panel.read_with(&h.cx, |panel, cx| {
        panel.views.values().find_map(|view| match view {
            SurfaceView::File(view) => view.read(cx).shown_rows(cx),
            _ => None,
        })
    })
}

#[gpui_kit::test]
fn a_long_csv_opens_in_its_own_tab_and_builds_only_the_rows_in_view(cx: &mut TestAppContext) {
    let mut h = harness(cx, "table", 0);
    let path = h.dir.join("project").join("sales.csv");
    let text: String = std::iter::once("date;product;total\n".to_owned())
        .chain((0..20_000).map(|n| format!("2026-01-04;Item {n};{n},50\n")))
        .collect();
    std::fs::write(&path, text).unwrap();
    let path = path.to_string_lossy().into_owned();

    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx);
        panel.open_file("t", &path, cx);
    });
    wait_until(&mut h, "the table", |cx| {
        cx.debug_bounds("file-surface").is_some()
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while file_rows(&h).is_none() {
        assert!(Instant::now() < deadline, "the file was never read");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }

    let (rows, built) = file_rows(&h).unwrap();
    assert_eq!(rows, 20_001);
    assert!(built > 0 && built < 100, "{built} rows were built");

    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx);
        panel.open_file("t", &path, cx);
    });
    assert_eq!(kinds(&h), [SurfaceKind::Diff, SurfaceKind::File]);
}

fn wait_for_table_rows(h: &mut Harness, rows: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while file_rows(h).map(|(shown, _)| shown) != Some(rows) {
        assert!(Instant::now() < deadline, "the table never had {rows} rows");
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
fn opening_a_table_again_reads_it_again_once_it_changed(cx: &mut TestAppContext) {
    let mut h = harness(cx, "table-changed", 0);
    let path = h.dir.join("project").join("stock.csv");
    std::fs::write(&path, "item,units\nOak Table,3\n").unwrap();
    let shown = path.to_string_lossy().into_owned();

    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_table_rows(&mut h, 2);
    std::fs::write(&path, "item,units\nOak Table,3\nLamp,8\n").unwrap();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));

    wait_for_table_rows(&mut h, 3);
    assert_eq!(kinds(&h), [SurfaceKind::File]);
}

fn file_view(h: &Harness) -> Entity<super::file_surface::FileSurface> {
    h.panel.read_with(&h.cx, |panel, _| {
        panel
            .views
            .values()
            .find_map(|view| match view {
                SurfaceView::File(view) => Some(view.clone()),
                _ => None,
            })
            .expect("a file view")
    })
}

fn wait_for_source(h: &mut Harness) {
    let view = file_view(h);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !view.read_with(&h.cx, |view, _| view.source_shown()) {
        assert!(
            Instant::now() < deadline,
            "the source never showed its lines"
        );
        redraw(&mut h.cx);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui_kit::test]
fn the_source_of_a_table_read_again_shows_its_lines(cx: &mut TestAppContext) {
    let mut h = harness(cx, "source-changed", 0);
    let path = h.dir.join("project").join("stock.csv");
    std::fs::write(
        &path,
        "item,units
Oak Table,3
",
    )
    .unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_table_rows(&mut h, 2);
    file_view(&h).update(&mut h.cx, |view, cx| view.show_source(cx));
    wait_for_source(&mut h);

    std::fs::write(
        &path,
        "item,units
Oak Table,3
Lamp,8
",
    )
    .unwrap();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_table_rows(&mut h, 3);

    wait_for_source(&mut h);
}

#[gpui_kit::test]
fn cells_picked_in_a_table_copy_as_a_spreadsheet_pastes_them(cx: &mut TestAppContext) {
    let mut h = harness(cx, "sheet-copy", 0);
    let path = h.dir.join("project").join("people.tsv");
    std::fs::write(
        &path,
        "name\tcity\tage\nTest User\tLisbon\t31\nAna Example\tPorto\t27\n",
    )
    .unwrap();
    let path = path.to_string_lossy().into_owned();

    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &path, cx));
    wait_until(&mut h, "the cells", |cx| {
        cx.debug_bounds("sheet-cell-2-1").is_some()
    });
    click(&mut h, "sheet-cell-1-0");
    let corner = h.cx.debug_bounds("sheet-cell-2-1").unwrap().center();
    h.cx.simulate_click(
        corner,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    redraw(&mut h.cx);
    h.cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("before".into())));
    let copy = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    h.cx.simulate_keystrokes(copy);
    h.cx.run_until_parked();

    let copied =
        h.cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(
        copied.as_deref(),
        Some("Test User\tLisbon\nAna Example\tPorto")
    );
}

#[gpui_kit::test]
fn a_pdf_opens_in_a_tab_of_its_own_beside_a_table(cx: &mut TestAppContext) {
    let mut h = harness(cx, "pdf", 0);
    let folder = h.dir.join("project");
    let (pdf, csv) = (folder.join("report.pdf"), folder.join("sales.csv"));
    std::fs::write(&pdf, "%PDF-1.4\n").unwrap();
    std::fs::write(&csv, "date;total\n2026-01-04;3\n").unwrap();
    let (pdf, csv) = (
        pdf.to_string_lossy().into_owned(),
        csv.to_string_lossy().into_owned(),
    );

    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_file("t", &csv, cx);
        panel.open_file("t", &pdf, cx);
    });
    wait_until(&mut h, "the pdf", |cx| {
        cx.debug_bounds("pdf-surface").is_some()
    });

    assert_eq!(kinds(&h), [SurfaceKind::File, SurfaceKind::File]);
    let pdfs = h.panel.read_with(&h.cx, |panel, _| {
        panel
            .views
            .values()
            .filter(|view| matches!(view, SurfaceView::Pdf(_)))
            .count()
    });
    assert_eq!(pdfs, 1);
}

#[gpui_kit::test]
fn tasks_votes_and_own_comments_reach_the_forge(cx: &mut TestAppContext) {
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-bitbucket", 0);
    let forge = Arc::new(FakeForge::default());
    let mut detail = detail();
    detail.supports = hoshi_core::PullRequestSupport {
        tasks: true,
        edit_comments: true,
        votes: true,
        ..hoshi_core::PullRequestSupport::github()
    };
    detail.tasks = vec![hoshi_core::PullRequestTask {
        id: "7".into(),
        body: "Add a test".into(),
        resolved: false,
        author: Some("ana".into()),
        comment_id: Some("c1".into()),
        created_at: "2026-11-12T10:00:00Z".into(),
    }];
    let _surface = pull_request_surface(&mut h, forge.clone());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .logins
            .insert(hoshi_core::ForgeKind::Github, "ana".into());
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail));
        cx.notify();
    });
    redraw(&mut h.cx);

    click(&mut h, "task-toggle-7");
    click(&mut h, "delete-task-7");
    click(&mut h, "pr-approve");
    assert_eq!(
        actions(&forge),
        [
            PullRequestAction::SetTaskResolved {
                task_id: "7".into(),
                resolved: true,
            },
            PullRequestAction::DeleteTask {
                task_id: "7".into()
            },
            PullRequestAction::SetApproved { approved: false },
        ]
    );
    assert!(
        h.cx.debug_bounds("comment-actions-c1").is_some(),
        "ana's own comment has its menu"
    );
}

#[gpui_kit::test]
fn the_first_task_starts_from_the_empty_box_and_an_edit_saves_in_place(cx: &mut TestAppContext) {
    use super::pull_request::Editing;
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-task-edit", 0);
    let forge = Arc::new(FakeForge::default());
    let mut detail = detail();
    detail.supports = hoshi_core::PullRequestSupport {
        tasks: true,
        edit_comments: true,
        votes: true,
        ..hoshi_core::PullRequestSupport::github()
    };
    let surface = pull_request_surface(&mut h, forge.clone());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .logins
            .insert(hoshi_core::ForgeKind::Github, "ana".into());
        workspace
            .pull_request_details
            .insert("t".into(), Some(detail));
        cx.notify();
    });
    redraw(&mut h.cx);

    click(&mut h, "no-tasks");
    assert!(surface.read_with(&h.cx, |surface, _| surface.is_editing(&Editing::Task)));
    assert!(
        h.cx.debug_bounds("no-tasks").is_none(),
        "the editor takes its place"
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.type_into(&Editing::Task, " Add a test ", window, cx)
    });
    redraw(&mut h.cx);
    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&Editing::Task)));

    let edit = Editing::EditComment("c1".into());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.start_edit_comment("c1".into(), "Old words", window, cx);
        surface.type_into(&edit, "New words", window, cx);
    });
    redraw(&mut h.cx);
    assert!(
        h.cx.debug_bounds("comment-actions-c1").is_none(),
        "the menu hides while editing"
    );
    h.cx.simulate_keystrokes(SUBMIT);
    redraw(&mut h.cx);
    assert!(!surface.read_with(&h.cx, |surface, _| surface.is_editing(&edit)));
    assert_eq!(
        actions(&forge),
        [
            PullRequestAction::CreateTask {
                body: "Add a test".into(),
                comment_id: None,
            },
            PullRequestAction::EditComment {
                comment_id: "c1".into(),
                body: "New words".into(),
            },
        ]
    );
}

#[gpui_kit::test]
fn a_switch_asked_twice_in_a_row_reaches_the_forge_once_and_holds_nothing_back(
    cx: &mut TestAppContext,
) {
    use hoshi_core::PullRequestAction;
    let mut h = harness(cx, "pr-at-once", 0);
    let forge = Arc::new(FakeForge::default());
    let surface = pull_request_surface(&mut h, forge.clone());
    let resolve = |resolved| PullRequestAction::SetThreadResolved {
        thread_id: "r1".into(),
        resolved,
    };

    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.ask(resolve(true), window, cx);
        surface.ask(resolve(true), window, cx);
        assert!(!surface.is_pending(), "a switch holds nothing back");
        surface.ask(resolve(false), window, cx);
        surface.ask(resolve(true), window, cx);
    });
    redraw(&mut h.cx);
    let mut asked = actions(&forge);
    asked.sort_by_key(|action| format!("{action:?}"));
    assert_eq!(
        asked,
        [resolve(false), resolve(true), resolve(true)],
        "the engine keeps their order"
    );

    *forge.refuse.lock().unwrap() = Some("Thread is outdated".into());
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.ask(resolve(false), window, cx)
    });
    redraw(&mut h.cx);
    assert_eq!(
        surface.read_with(&h.cx, |surface, _| surface.error().map(str::to_owned)),
        Some("Thread is outdated".into())
    );
    surface.update_in(&mut h.cx, |surface, window, cx| {
        surface.ask(resolve(false), window, cx)
    });
    redraw(&mut h.cx);
    assert_eq!(
        actions(&forge).len(),
        4,
        "a refused switch can be asked again"
    );
}

fn markdown_view(h: &Harness) -> Entity<super::markdown_surface::MarkdownSurface> {
    h.panel.read_with(&h.cx, |panel, _| {
        panel
            .views
            .values()
            .find_map(|view| match view {
                SurfaceView::Markdown(view) => Some(view.clone()),
                _ => None,
            })
            .expect("a markdown view")
    })
}

fn wait_for_markdown(h: &mut Harness, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        redraw(&mut h.cx);
        let shown = markdown_view(h).read_with(&h.cx, |view, _| view.text());
        if shown.as_deref() == Some(text) {
            redraw(&mut h.cx);
            return;
        }
        assert!(Instant::now() < deadline, "the document never showed");
        h.cx.executor().advance_clock(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn steps(count: usize) -> String {
    (0..count)
        .map(|n| format!("## Step {n}\n\nWhat step {n} does.\n\n"))
        .collect()
}

#[gpui_kit::test]
fn a_markdown_file_follows_its_changes_and_keeps_its_place(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown", 0);
    let path = h.dir.join("project").join("plan.md");
    let text = steps(200);
    std::fs::write(&path, &text).unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, &text);
    assert!(h.cx.debug_bounds("markdown-document").is_some());

    let scroll = markdown_view(&h).read_with(&h.cx, |view, _| view.scroll().clone());
    assert!(scroll.max_offset().y > px(1000.));
    scroll.set_offset(point(px(0.), px(-900.)));
    redraw(&mut h.cx);

    let longer = steps(220);
    std::fs::write(&path, &longer).unwrap();
    wait_for_markdown(&mut h, &longer);
    assert_eq!(scroll.offset().y, px(-900.));

    std::fs::remove_file(&path).unwrap();
    for _ in 0..3 {
        h.cx.executor().advance_clock(Duration::from_secs(1));
        redraw(&mut h.cx);
    }
    let kept = markdown_view(&h).read_with(&h.cx, |view, _| view.text());
    assert_eq!(kept.as_deref(), Some(longer.as_str()));
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    redraw(&mut h.cx);
    let kept = markdown_view(&h).read_with(&h.cx, |view, _| view.text());
    assert_eq!(kept.as_deref(), Some(longer.as_str()));

    std::fs::write(&path, &text).unwrap();
    wait_for_markdown(&mut h, &text);
}

#[gpui_kit::test]
fn a_markdown_file_keeps_its_place_behind_its_source_and_other_tabs(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-place", 0);
    let path = h.dir.join("project").join("plan.md");
    let text = steps(200);
    std::fs::write(&path, &text).unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, &text);
    let scroll = markdown_view(&h).read_with(&h.cx, |view, _| view.scroll().clone());
    scroll.set_offset(point(px(0.), px(-900.)));
    redraw(&mut h.cx);

    click(&mut h, "markdown-view-source");
    redraw(&mut h.cx);
    click(&mut h, "markdown-view-document");
    redraw(&mut h.cx);
    assert_eq!(scroll.offset().y, px(-900.));

    h.panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    redraw(&mut h.cx);
    assert!(
        h.panel
            .read_with(&h.cx, |panel, _| panel.following.is_none())
    );
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    redraw(&mut h.cx);
    assert_eq!(scroll.offset().y, px(-900.));
}

#[gpui_kit::test]
fn a_markdown_file_is_no_longer_followed_once_its_thread_leaves(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-left", 0);
    let path = h.dir.join("project").join("plan.md");
    std::fs::write(&path, "# Plan\n").unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, "# Plan\n");
    let followed = |h: &Harness| {
        h.panel
            .read_with(&h.cx, |panel, _| panel.following.is_some())
    };
    assert!(followed(&h));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    redraw(&mut h.cx);
    assert!(!followed(&h));

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    redraw(&mut h.cx);
    assert!(followed(&h));
}

#[gpui_kit::test]
fn a_file_link_opens_in_the_panel_unless_ctrl_is_held(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-link", 0);
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    let (workspace, panel, home) = (h.workspace.clone(), h.panel.clone(), h.dir.join("home"));
    h.cx.update(|_, cx| {
        crate::markdown::init(engine, home, cx);
        crate::markdown::attach(&workspace, &panel, cx);
    });
    let path = h.dir.join("project").join("plan.md");
    // The linked file doesn't exist, so opening it outside starts no editor.
    let text = "[gone.md](./gone.md)\n";
    std::fs::write(&path, text).unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, text);

    let link = h.cx.debug_bounds("file-link").expect("the link").center();
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    h.cx.simulate_click(link, control);
    redraw(&mut h.cx);
    assert_eq!(kinds(&h), [SurfaceKind::File]);
    let opened = |h: &mut Harness| {
        h.cx.update(|_, cx| {
            cx.default_global::<crate::markdown::OpenedOutside>()
                .0
                .clone()
        })
    };
    let outside = opened(&mut h);
    assert_eq!(outside.len(), 1);
    assert_eq!(
        Path::new(&outside[0]),
        h.dir.join("project").join("gone.md")
    );

    h.cx.simulate_click(link, Modifiers::default());
    redraw(&mut h.cx);
    assert_eq!(kinds(&h), [SurfaceKind::File, SurfaceKind::File]);
    assert_eq!(opened(&mut h), outside);
}

#[gpui_kit::test]
fn the_source_of_a_markdown_file_shows_what_was_read_last(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-source", 0);
    let path = h.dir.join("project").join("notes.md");
    std::fs::write(&path, "# Notes\n").unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, "# Notes\n");

    click(&mut h, "markdown-view-source");
    redraw(&mut h.cx);
    let source = |h: &Harness| markdown_view(h).read_with(&h.cx, |view, cx| view.source_text(cx));
    assert!(h.cx.debug_bounds("markdown-source").is_some());
    assert_eq!(source(&h).as_deref(), Some("# Notes\n"));

    std::fs::write(&path, "# Notes\n\nOne more line\n").unwrap();
    wait_for_markdown(&mut h, "# Notes\n\nOne more line\n");
    assert_eq!(source(&h).as_deref(), Some("# Notes\n\nOne more line\n"));
}

#[gpui_kit::test]
fn a_markdown_file_too_large_to_draw_shows_its_source(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-large", 0);
    let path = h.dir.join("project").join("log.md");
    let text = steps(10_000);
    std::fs::write(&path, &text).unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    wait_for_markdown(&mut h, &text);
    assert!(h.cx.debug_bounds("markdown-source").is_some());
    assert!(h.cx.debug_bounds("markdown-view-document").is_none());
    let language =
        |h: &Harness| markdown_view(h).read_with(&h.cx, |view, cx| view.source_language(cx));
    assert_eq!(language(&h).as_deref(), Some("text"));

    std::fs::write(&path, "# Short\n").unwrap();
    wait_for_markdown(&mut h, "# Short\n");
    assert!(h.cx.debug_bounds("markdown-document").is_some());
    click(&mut h, "markdown-view-source");
    redraw(&mut h.cx);
    assert_eq!(language(&h).as_deref(), Some("markdown"));

    std::fs::write(&path, &text).unwrap();
    wait_for_markdown(&mut h, &text);
    assert_eq!(language(&h).as_deref(), Some("text"));
}

#[gpui_kit::test]
fn a_markdown_file_that_could_not_be_read_shows_once_it_can(cx: &mut TestAppContext) {
    let mut h = harness(cx, "markdown-locked", 0);
    let path = h.dir.join("project").join("plan.md");
    // A folder has a stamp but can't be read, as a file another program locks.
    std::fs::create_dir(&path).unwrap();
    let shown = path.to_string_lossy().into_owned();
    h.panel
        .update(&mut h.cx, |panel, cx| panel.open_file("t", &shown, cx));
    redraw(&mut h.cx);
    assert!(
        markdown_view(&h)
            .read_with(&h.cx, |view, _| view.text())
            .is_none()
    );

    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, "# Plan\n").unwrap();
    wait_for_markdown(&mut h, "# Plan\n");
}
