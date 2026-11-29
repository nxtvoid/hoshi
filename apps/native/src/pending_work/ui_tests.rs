use crate::HoshiWindow;
use crate::state::{self, Workspace};
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Modifiers, Point, TestAppContext, VisualTestContext,
    WindowBounds, WindowOptions, px, size,
};
use hoshi_core::{AccessMode, Command, Event, ThreadWorkspace};
use hoshi_engine::Engine;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Harness {
    cx: VisualTestContext,
    workspace: Entity<Workspace>,
    _window: Entity<HoshiWindow>,
}

fn thread(id: &str, title: &str) -> Command {
    Command::ThreadCreate {
        thread_id: id.into(),
        project_id: Some("p".into()),
        title: title.into(),
        workspace: ThreadWorkspace::Local,
        provider: hoshi_core::default_provider(),
        model: None,
        effort: None,
        fast_mode: false,
        ultracode: false,
        access_mode: AccessMode::default(),
        plan_mode: false,
    }
}

fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }
}

fn shows(h: &mut Harness, selector: &str) -> bool {
    let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    h.cx.debug_bounds(selector).is_some()
}

fn wait_for(h: &mut Harness, what: &str, done: impl Fn(&mut Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        redraw(&mut h.cx);
        if done(h) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Thread `t` rests, open in a window, while `c`, the task it delegated, waits for the user's
/// changes to its plan: hoshi restarted with the task still to answer.
fn harness(cx: &mut TestAppContext) -> Harness {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("hoshi-pending-{}", uuid::Uuid::new_v4()));
    let home = dir.join("home");
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    {
        let (notify, _) = state::channel();
        let engine = Engine::open(&home, notify).unwrap();
        engine
            .dispatch(Command::ProjectCreate {
                project_id: "p".into(),
                title: "project".into(),
                workspace_root: dir.join("project").to_string_lossy().into_owned(),
            })
            .unwrap();
        engine.dispatch(thread("t", "Ship the release")).unwrap();
        engine.dispatch(thread("c", "Fix CI")).unwrap();
    }
    let mut store = hoshi_store::Store::open(&home.join("state.sqlite")).unwrap();
    store
        .append(
            &[
                Event::ThreadDelegated {
                    thread_id: "c".into(),
                    parent_thread_id: "t".into(),
                    shares_worktree: false,
                },
                Event::ThreadAccessSet {
                    thread_id: "c".into(),
                    access_mode: AccessMode::default(),
                    plan_mode: true,
                },
            ],
            "2026-11-20T10:00:00Z",
        )
        .unwrap();
    drop(store);
    let (notify, notifications) = state::channel();
    let engine = Arc::new(Engine::open(&home, notify).unwrap());
    cx.update(|cx| {
        gpui_kit::init(cx);
        hoshi_ui::DialogLayer::init(cx);
        crate::terminal::init(cx);
        crate::sidebar::init(cx);
        crate::palette::init(cx);
        crate::thread_header::init(cx);
        crate::markdown::init(engine.clone(), home.clone(), cx);
        hoshi_ui::theme::apply(ThemeMode::Light, cx);
    });
    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(engine, notifications, cx)));
    let (window, shown) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(1200.), px(800.)),
            })),
            ..Default::default()
        };
        let mut shown = None;
        let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
            let view = cx.new(|cx| HoshiWindow::new(workspace.clone(), window, cx));
            shown = Some(view.clone());
            view
        })
        .unwrap();
        (window, shown.unwrap())
    });
    let mut h = Harness {
        cx: VisualTestContext::from_window(window, cx),
        workspace,
        _window: shown,
    };
    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    wait_for(&mut h, "the work still pending", |h| {
        shows(h, "pending-work")
    });
    h
}

#[gpui_kit::test]
fn a_resting_thread_stops_its_tasks_from_the_row_at_its_end_not_the_composer(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    assert!(shows(&mut h, "pending-work-details"));
    assert!(shows(&mut h, "pending-work-stop"));
    assert!(shows(&mut h, "composer-send"));
    assert!(!shows(&mut h, "composer-stop"));
    assert!(shows(&mut h, "thread-status-waiting-t"));

    let stop = h.cx.debug_bounds("pending-work-stop").unwrap().center();
    h.cx.simulate_click(stop, Modifiers::none());
    wait_for(&mut h, "the task to stop", |h| !shows(h, "pending-work"));

    let cancelled = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .model
            .thread("c")
            .is_some_and(|task| task.task_cancelled)
    });
    assert!(cancelled);
    assert!(shows(&mut h, "composer-send"));
    assert!(!shows(&mut h, "thread-status-waiting-t"));
}
