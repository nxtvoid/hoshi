//! What frames of the whole window cost, measured headless. `cargo test -p hoshi-native
//! perf_ -- --ignored --nocapture`, with `CARGO_PROFILE_DEV_OPT_LEVEL=2` for numbers close to
//! a release build.

use crate::HoshiWindow;
use crate::state::{self, Workspace};
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, Modifiers, Point, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, WindowBounds, WindowOptions, point, px, size,
};
use hoshi_core::{
    AccessMode, Command, Event, EventEnvelope, ItemContent, Rewind, StreamDelta, StreamKind,
    ThreadItem, ThreadWorkspace,
};
use hoshi_engine::{Engine, Notification, Notify};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

const NOW: &str = "2026-11-19T10:00:00Z";

struct Harness {
    cx: VisualTestContext,
    notify: Notify,
    workspace: gpui_kit::Entity<Workspace>,
}

fn item(id: String, content: ItemContent) -> ThreadItem {
    ThreadItem {
        id,
        thread_id: "t".into(),
        created_at: NOW.into(),
        content,
    }
}

fn answer_text(turn: usize, paragraphs: usize) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Turn {turn}: what changed\n");
    for paragraph in 0..paragraphs {
        let _ = writeln!(
            out,
            "Paragraph {paragraph}. The **store** keeps `thread_items` per thread, and \
             `transcript_page` reads the latest turns. See [the docs](https://example.com/docs/{turn}) \
             and `crates/hoshi-store/src/lib.rs` for where the page ends.\n"
        );
        if paragraph % 3 == 1 {
            let _ = writeln!(out, "- `build_rows` groups work\n- `fold_turns` folds it\n");
        }
        if paragraph % 4 == 2 {
            let _ = writeln!(
                out,
                "```rust\nfn main() {{\n    println!(\"rows\");\n}}\n```\n"
            );
        }
    }
    out
}

fn user(id: String, text: String) -> ThreadItem {
    item(
        id,
        ItemContent::UserMessage {
            text,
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
    )
}

fn call(id: String, output: Option<String>) -> ThreadItem {
    item(
        id,
        ItemContent::ToolCall {
            name: "Read".into(),
            input: r#"{"file_path":"/home/dev/project/src/lib.rs"}"#.into(),
            output,
            is_error: false,
            detail: None,
            output_omitted: false,
            interrupted: false,
        },
    )
}

fn transcript(turns: usize) -> Vec<ThreadItem> {
    let mut items = Vec::new();
    for turn in 0..turns {
        items.push(user(format!("u{turn}"), format!("Look at turn {turn}.")));
        for index in 0..6 {
            items.push(call(format!("c{turn}-{index}"), Some("line\n".repeat(50))));
        }
        items.push(item(
            format!("a{turn}"),
            ItemContent::AssistantMessage {
                text: answer_text(turn, 6),
            },
        ));
    }
    items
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

/// Thread `t` open with a long transcript, among `threads` others in the sidebar.
fn harness(cx: &mut TestAppContext, threads: usize) -> Harness {
    harness_with(cx, threads, transcript(20))
}

/// Thread `t` open with `items`, among `threads` others in the sidebar.
fn harness_with(cx: &mut TestAppContext, threads: usize, items: Vec<ThreadItem>) -> Harness {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("hoshi-perf-{}", uuid::Uuid::new_v4()));
    let home = dir.join("home");
    std::fs::create_dir_all(dir.join("project")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let (notify, notifications) = state::channel();
    let engine = Arc::new(Engine::open(&home, notify.clone()).unwrap());
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "project".into(),
            workspace_root: dir.join("project").to_string_lossy().into_owned(),
        })
        .unwrap();
    engine.dispatch(thread("t", "Open thread")).unwrap();
    for index in 0..threads {
        engine
            .dispatch(thread(
                &format!("x{index}"),
                &format!("Thread number {index}"),
            ))
            .unwrap();
    }
    let mut store = hoshi_store::Store::open(&home.join("state.sqlite")).unwrap();
    let events: Vec<Event> = items
        .into_iter()
        .map(|item| Event::ItemAdded { item })
        .collect();
    store.append(&events, NOW).unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        hoshi_ui::DialogLayer::init(cx);
        crate::terminal::init(cx);
        crate::sidebar::init(cx);
        crate::palette::init(cx);
        crate::thread_header::init(cx);
        crate::markdown::init(engine.clone(), home.clone(), cx);
        hoshi_ui::theme::load_fonts(cx);
        hoshi_ui::theme::apply(ThemeMode::Dark, cx);
    });
    let shared = engine.clone();
    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(shared, notifications, cx)));
    let window = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(1400.), px(900.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| HoshiWindow::new(workspace.clone(), window, cx))
        })
        .unwrap()
        .0
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    cx.update(|window, _| window.activate_window());
    workspace.update(&mut cx, |workspace, cx| workspace.open_thread("t", cx));
    for _ in 0..20 {
        redraw(&mut cx);
        std::thread::sleep(Duration::from_millis(20));
    }
    Harness {
        cx,
        notify,
        workspace,
    }
}

/// Runs `test` with the platform's text system and the bundled fonts, so frames include shaping.
fn on_platform_text(test: impl FnOnce(&mut TestAppContext) + std::panic::UnwindSafe + 'static) {
    gpui_kit::run_test_once(
        0,
        Box::new(move |dispatcher| {
            let mut cx = TestAppContext::build_with_text_system(dispatcher, None, platform_text());
            test(&mut cx);
            cx.run_until_parked();
            cx.update(|cx| {
                cx.background_executor().forbid_parking();
                cx.quit();
            });
            cx.run_until_parked();
        }),
    );
}

/// A headless Windows platform has no text system, and the Mac one must be created on the main
/// thread, which tests don't run on.
fn platform_text() -> std::sync::Arc<dyn gpui_kit::PlatformTextSystem> {
    #[cfg(target_os = "macos")]
    return std::sync::Arc::new(gpui_apple::AppleTextSystem::new());
    #[cfg(not(target_os = "macos"))]
    gpui_kit::platform::current_platform(cfg!(not(windows))).text_system()
}

fn threads() -> usize {
    std::env::var("PERF_THREADS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(18)
}

fn send(h: &mut Harness, event: Event) {
    (h.notify)(Notification::Event(EventEnvelope { sequence: 0, event }));
    redraw(&mut h.cx);
}

/// Frames the window's animations ask for, as the platform would deliver them.
fn animation_frames(h: &mut Harness, name: &str) {
    let mut frames = Vec::new();
    let mut asked = 0;
    for _ in 0..120 {
        let start = Instant::now();
        asked += h.cx.update(|window, cx| window.simulate_next_frame(cx));
        h.cx.update(|window, cx| window.draw(cx).clear(cx));
        frames.push(start.elapsed());
    }
    let mean = frames.iter().sum::<Duration>() / frames.len() as u32;
    eprintln!(
        "{name}: animation callbacks={asked}/120 frames, mean frame={mean:?}, at 60 fps={:?}/s",
        if asked > 0 { mean * 60 } else { Duration::ZERO }
    );
}

#[test]
#[ignore]
fn perf_idle_window() {
    on_platform_text(|cx| {
        let mut h = harness(cx, threads());
        animation_frames(&mut h, "idle");
    });
}

#[test]
#[ignore]
fn perf_idle_window_with_an_unseen_thread() {
    on_platform_text(|cx| {
        let mut h = harness(cx, threads());
        send(
            &mut h,
            Event::TurnCompleted {
                thread_id: "x0".into(),
                turn_id: "turn-1".into(),
                outcome: hoshi_core::TurnOutcome::Completed,
                at: chrono::Utc::now().to_rfc3339(),
            },
        );
        animation_frames(&mut h, "unseen thread");
        timed_frames(&mut h, "unseen thread");
    });
}

/// A second of frames that timers ask for, as the clock moves on.
fn timed_frames(h: &mut Harness, name: &str) {
    const STEP: Duration = Duration::from_millis(1);
    let start = Instant::now();
    for _ in 0..1000 {
        h.cx.executor().advance_clock(STEP);
        h.cx.run_until_parked();
    }
    eprintln!(
        "{name}: a second of timed frames cost {:?}",
        start.elapsed()
    );
}

#[test]
#[ignore]
fn perf_idle_window_while_other_threads_run() {
    on_platform_text(|cx| {
        let mut h = harness(cx, threads());
        for index in 0..4 {
            let thread_id = format!("x{index}");
            send(
                &mut h,
                Event::TurnStarted {
                    thread_id: thread_id.clone(),
                    turn_id: format!("turn-{index}"),
                    at: NOW.into(),
                    model: None,
                },
            );
            send(
                &mut h,
                Event::ItemAdded {
                    item: ThreadItem {
                        thread_id,
                        ..call(format!("c-other-{index}"), None)
                    },
                },
            );
        }
        animation_frames(&mut h, "other threads running");
        timed_frames(&mut h, "other threads running");
        h.cx.deactivate_window();
        timed_frames(&mut h, "other threads running, window in the background");
        h.cx.update(|window, _| window.activate_window());
        let mut batches = Vec::new();
        for index in 0..200 {
            let start = Instant::now();
            (h.notify)(Notification::Stream(vec![StreamDelta {
                thread_id: "x0".into(),
                item_id: "hidden-reply".into(),
                kind: StreamKind::Text,
                delta: format!("word {index} "),
            }]));
            h.cx.run_until_parked();
            batches.push(start.elapsed());
        }
        let mean = batches.iter().sum::<Duration>() / batches.len() as u32;
        eprintln!("a hidden thread's stream batch: mean={mean:?}");
        let workspace = h.workspace.clone();
        workspace.update(&mut h.cx, |workspace, cx| workspace.open_thread("x0", cx));
        redraw(&mut h.cx);
        workspace.update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
        redraw(&mut h.cx);
        let mut batches = Vec::new();
        for index in 0..200 {
            let start = Instant::now();
            (h.notify)(Notification::Stream(vec![StreamDelta {
                thread_id: "x0".into(),
                item_id: "hidden-reply".into(),
                kind: StreamKind::Text,
                delta: format!("word {index} "),
            }]));
            h.cx.run_until_parked();
            batches.push(start.elapsed());
        }
        let mean = batches.iter().sum::<Duration>() / batches.len() as u32;
        eprintln!("a recently visited thread's stream batch: mean={mean:?}");
    });
}

#[test]
#[ignore]
fn perf_window_while_a_tool_runs() {
    on_platform_text(|cx| {
        let mut h = harness(cx, threads());
        send(
            &mut h,
            Event::TurnStarted {
                thread_id: "t".into(),
                turn_id: "turn".into(),
                at: NOW.into(),
                model: None,
            },
        );
        send(
            &mut h,
            Event::ItemAdded {
                item: user("u-live".into(), "Go on".into()),
            },
        );
        send(
            &mut h,
            Event::ItemAdded {
                item: call("c-live".into(), None),
            },
        );
        animation_frames(&mut h, "tool running");
        timed_frames(&mut h, "tool running");
    });
}

#[test]
#[ignore]
fn perf_window_streaming() {
    on_platform_text(|cx| stream_reply(cx, 30));
}

#[test]
#[ignore]
fn perf_window_streaming_a_long_reply() {
    on_platform_text(|cx| stream_reply(cx, 200));
}

/// Streams a reply of `paragraphs` into the open thread, 60 characters at a time.
fn stream_reply(cx: &mut TestAppContext, paragraphs: usize) {
    let mut h = harness(cx, threads());
    send(
        &mut h,
        Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: NOW.into(),
            model: None,
        },
    );
    let reply = answer_text(99, paragraphs);
    let chars: Vec<char> = reply.chars().collect();
    let mut batches = Vec::new();
    for chunk in chars.chunks(60) {
        let start = Instant::now();
        (h.notify)(Notification::Stream(vec![StreamDelta {
            thread_id: "t".into(),
            item_id: "live".into(),
            kind: StreamKind::Text,
            delta: chunk.iter().collect(),
        }]));
        h.cx.run_until_parked();
        batches.push(start.elapsed());
    }
    let last = &batches[batches.len() - batches.len() / 10..];
    let last_mean = last.iter().sum::<Duration>() / last.len() as u32;
    let mean = batches.iter().sum::<Duration>() / batches.len() as u32;
    batches.sort();
    eprintln!(
        "streaming {} bytes: batches={} mean={mean:?} p90={:?} last tenth mean={last_mean:?}",
        reply.len(),
        batches.len(),
        batches[batches.len() * 9 / 10]
    );
}

/// Replies the size of a document each, as when the agent wrote one.
fn long_replies(count: usize, paragraphs: usize) -> Vec<ThreadItem> {
    let mut items = Vec::new();
    for turn in 0..count {
        items.push(user(format!("u{turn}"), format!("Write document {turn}.")));
        items.push(item(
            format!("a{turn}"),
            ItemContent::AssistantMessage {
                text: answer_text(turn, paragraphs),
            },
        ));
    }
    items
}

#[test]
#[ignore]
fn perf_window_scrolling_long_replies() {
    on_platform_text(|cx| {
        let mut h = harness_with(cx, threads(), long_replies(3, 150));
        let at = point(px(900.), px(450.));
        h.cx.simulate_mouse_move(at, None, Modifiers::none());
        redraw(&mut h.cx);
        let mut frames = Vec::new();
        for _ in 0..200 {
            let start = Instant::now();
            h.cx.simulate_event(ScrollEvent {
                position: at,
                delta: ScrollDelta::Pixels(point(px(0.), px(60.))),
                ..Default::default()
            });
            h.cx.run_until_parked();
            frames.push(start.elapsed());
        }
        let mean = frames.iter().sum::<Duration>() / frames.len() as u32;
        frames.sort();
        eprintln!(
            "scrolling 3 replies of {} bytes: frames={} mean={mean:?} p90={:?} max={:?}",
            answer_text(0, 150).len(),
            frames.len(),
            frames[frames.len() * 9 / 10],
            frames[frames.len() - 1]
        );
    });
}
