use crate::HoshiWindow;
use crate::panel::SurfaceKind;
use crate::state::{self, Workspace};
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Modifiers, MouseButton, Pixels, Point, TestAppContext,
    VisualTestContext, WindowBounds, WindowOptions, point, px, size,
};
use hoshi_core::{
    AccessMode, BrowserPage, Command, Event, ItemContent, Rewind, ThreadItem, ThreadWorkspace,
};
use hoshi_engine::Engine;
use std::sync::Arc;

struct Harness {
    cx: VisualTestContext,
    window: Entity<HoshiWindow>,
    workspace: Entity<Workspace>,
}

impl Harness {
    fn bounds(&mut self, selector: &'static str) -> Option<Bounds<Pixels>> {
        self.cx.debug_bounds(selector)
    }

    /// Draws only what asks to be drawn, as the app does between frames.
    fn settle(&mut self) {
        self.cx.run_until_parked();
    }

    /// Draws everything afresh.
    fn refresh(&mut self) {
        for _ in 0..3 {
            self.cx.update(|_, cx| cx.refresh_windows());
            self.cx.run_until_parked();
        }
    }

    fn chat_width(&self) -> f64 {
        let mini = self
            .window
            .read_with(&self.cx, |window, _| window.mini.clone());
        mini.read_with(&self.cx, |mini, _| mini.chat.container.width)
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        self.settle();
        let middle = point((from.x + to.x) / 2., (from.y + to.y) / 2.);
        for at in [middle, to] {
            self.cx
                .simulate_mouse_move(at, Some(MouseButton::Left), Modifiers::default());
            self.settle();
        }
        self.cx
            .simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        self.settle();
    }

    fn panel(&self) -> Entity<crate::panel::RightPanel> {
        self.window
            .read_with(&self.cx, |window, _| window.panel.clone())
    }
}

fn item(id: &str, content: ItemContent) -> ThreadItem {
    ThreadItem {
        id: id.into(),
        thread_id: "t".into(),
        created_at: "2026-11-15T10:00:00Z".into(),
        content,
    }
}

fn agent_page() -> BrowserPage {
    BrowserPage {
        thread_id: "t".into(),
        open: true,
        url: "http://localhost:5173/".into(),
        title: "app".into(),
        errors: 0,
        by_agent: true,
        agent_point: None,
        opened: true,
        fitted: Some(true),
    }
}

/// Thread `t`, with one answered turn, open in a wide window with the agent's page floating.
fn harness(cx: &mut TestAppContext) -> Harness {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("hoshi-mini-window-{}", uuid::Uuid::new_v4()));
    let home = dir.join("home");
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let (notify, _engine_notifications) = state::channel();
    let (_, notifications) = state::channel();
    let engine = Arc::new(Engine::open(&home, notify).unwrap());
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
            title: "Checkout".into(),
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
    let mut store = hoshi_store::Store::open(&home.join("state.sqlite")).unwrap();
    store
        .append(
            &[
                Event::ItemAdded {
                    item: item(
                        "u1",
                        ItemContent::UserMessage {
                            text: "Fix the checkout".into(),
                            attachments: Vec::new(),
                            steer: false,
                            task_result: None,
                            pull_request_update: None,
                            issue_update: None,
                            resumed: None,
                            rewind: Some(Rewind::Start),
                            dropped: false,
                            model_switch: None,
                            author: hoshi_core::MessageAuthor::User,
                        },
                    ),
                },
                Event::ItemAdded {
                    item: item(
                        "a1",
                        ItemContent::AssistantMessage {
                            text: "Fixed.".into(),
                        },
                    ),
                },
            ],
            "2026-11-15T10:00:02Z",
        )
        .unwrap();
    drop(store);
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
                size: size(px(1600.), px(900.)),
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
        window: shown,
        workspace,
    };
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.browser.float_agent_pages = true;
        workspace.open_thread("t", cx)
    });
    h.refresh();
    let browsers = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.browsers.clone());
    browsers.update(&mut h.cx, |browsers, cx| {
        browsers.receive_page(agent_page(), cx);
        browsers.open_mini("t", cx);
    });
    h.refresh();
    assert!(h.bounds("mini-browser").is_some(), "the page floats");
    assert!(h.bounds("answer-a1").is_some(), "the transcript shows");
    h
}

#[gpui_kit::test]
fn closing_the_panel_lays_the_chat_and_the_floating_page_out_again(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let panel = h.panel();
    panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    h.settle();
    let narrow = (h.bounds("mini-browser"), h.bounds("answer-a1"));

    panel.update(&mut h.cx, |panel, cx| panel.close("t", cx));
    h.settle();
    let settled = (h.bounds("mini-browser"), h.bounds("answer-a1"));
    h.refresh();
    let fresh = (h.bounds("mini-browser"), h.bounds("answer-a1"));
    assert_ne!(narrow.0, fresh.0, "the panel moved the floating page");
    assert_ne!(narrow.1, fresh.1, "the panel took room from the chat");
    assert_eq!(settled, fresh);
}

#[gpui_kit::test]
fn a_page_moved_by_the_user_stays_by_the_right_edge_when_the_panel_closes(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let panel = h.panel();
    panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    h.settle();
    let handle = h.bounds("mini-browser-handle").unwrap().center();
    h.drag(handle, handle - point(px(40.), px(30.)));
    let moved = h.bounds("mini-browser").unwrap();
    let narrow_chat = h.chat_width();
    let narrow_answer = h.bounds("answer-a1").unwrap();

    panel.update(&mut h.cx, |panel, cx| panel.close("t", cx));
    h.settle();
    let wide_chat = h.chat_width();
    assert!(wide_chat > narrow_chat);
    let player = h.bounds("mini-browser").unwrap();
    let shift = f64::from(f32::from(player.right() - moved.right()));
    assert!(
        (shift - (wide_chat - narrow_chat)).abs() < 0.5,
        "{moved:?} -> {player:?}"
    );
    assert_eq!(player.top(), moved.top());
    let answer = h.bounds("answer-a1").unwrap();
    assert!(
        answer.left() > narrow_answer.left(),
        "the chat takes the room back"
    );
    assert!(answer.right() < player.left());
}

#[gpui_kit::test]
fn a_page_left_over_a_narrow_chat_goes_beside_it_when_the_panel_closes_and_back_after(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    let panel = h.panel();
    panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    h.settle();
    let handle = h.bounds("mini-browser-handle").unwrap().center();
    h.drag(handle, handle - point(px(600.), px(30.)));
    let left = h.bounds("mini-browser").unwrap();

    panel.update(&mut h.cx, |panel, cx| panel.close("t", cx));
    h.settle();
    let player = h.bounds("mini-browser").unwrap();
    assert!(
        (f32::from(player.right()) - (1600. - 12.)).abs() < 0.5,
        "{player:?}"
    );
    let answer = h.bounds("answer-a1").unwrap();
    assert!(answer.right() < player.left());

    panel.update(&mut h.cx, |panel, cx| {
        panel.open_surface("t", SurfaceKind::Diff, cx)
    });
    h.settle();
    assert_eq!(h.bounds("mini-browser"), Some(left));
}
