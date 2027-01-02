//! The composer against a real engine on a scratch home, with no provider.

use super::Composer;
use crate::state::{self, Workspace};
use gpui_kit::component::theme::ThemeMode;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Point, TestAppContext, VisualTestContext, WindowBounds,
    WindowOptions, px, size,
};
use hoshi_core::{
    AccessMode, Command, Effort, Event, ItemContent, Question, QuestionOption, RequestStatus,
    ThreadItem, ThreadWorkspace,
};
use std::path::PathBuf;
use std::sync::Arc;

struct Harness {
    cx: VisualTestContext,
    composer: Entity<Composer>,
    workspace: Entity<Workspace>,
    thread_id: String,
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hoshi-native-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("project/src")).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("project/src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.join("project/README.md"), "# readme").unwrap();
    dir
}

fn harness(cx: &mut TestAppContext, name: &str) -> Harness {
    cx.executor().allow_parking();
    let home = scratch(name);
    let (notify, notifications) = state::channel();
    let engine = Arc::new(hoshi_engine::Engine::open(&home.join("home"), notify).unwrap());
    engine
        .dispatch(Command::ProjectCreate {
            project_id: "p".into(),
            title: "project".into(),
            workspace_root: home.join("project").to_string_lossy().into_owned(),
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
        hoshi_ui::theme::apply(ThemeMode::Dark, cx);
    });
    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(engine, notifications, cx)));
    workspace.update(cx, |workspace, cx| workspace.open_thread("t", cx));
    let (window, composer) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(800.), px(400.)),
            })),
            ..Default::default()
        };
        let workspace = workspace.clone();
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Composer::new(workspace, window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    cx.run_until_parked();
    composer.update_in(&mut cx, |composer, window, cx| composer.focus(window, cx));
    cx.run_until_parked();
    Harness {
        cx,
        composer,
        workspace,
        thread_id: "t".into(),
    }
}

fn value(harness: &mut Harness) -> String {
    harness
        .composer
        .read_with(&harness.cx, |composer, cx| composer.text(cx))
}

#[gpui_kit::test]
fn clicking_editor_padding_accepts_typing(cx: &mut TestAppContext) {
    let mut h = harness(cx, "editor-padding");
    let bounds = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.bounds());
    for y in [bounds.top() + px(2.), bounds.bottom() - px(2.)] {
        h.cx.update(|window, cx| window.blur(cx));
        h.cx.run_until_parked();
        h.cx.simulate_click(
            gpui_kit::point(bounds.center().x, y),
            gpui_kit::Modifiers::none(),
        );
        h.cx.run_until_parked();
        h.cx.simulate_input("a");
        assert_eq!(value(&mut h), "a");
        h.cx.simulate_keystrokes("backspace");
        assert_eq!(value(&mut h), "");
    }
}

#[gpui_kit::test]
fn shift_enter_breaks_the_line_and_enter_sends(cx: &mut TestAppContext) {
    let mut h = harness(cx, "send");
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second");
    assert_eq!(value(&mut h), "first\nsecond");

    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "");
    let sent = h.workspace.read_with(&h.cx, |workspace, cx| {
        workspace.open.as_ref().map(|open| {
            open.read(cx)
                .items
                .iter()
                .filter_map(|item| match &item.content {
                    ItemContent::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
    });
    assert_eq!(sent, Some(vec!["first\nsecond".to_owned()]));
    assert_eq!(h.thread_id, "t");
}

#[gpui_kit::test]
fn typing_past_the_max_height_keeps_the_caret_in_view(cx: &mut TestAppContext) {
    let mut h = harness(cx, "follow");
    for line in 0..30 {
        if line > 0 {
            h.cx.simulate_keystrokes("shift-enter");
        }
        h.cx.simulate_input("line");
        h.cx.run_until_parked();
    }
    h.cx.update(|window, _| window.refresh());
    h.cx.run_until_parked();

    let (caret, view, offset) = h.composer.read_with(&h.cx, |composer, cx| {
        (
            composer.editor.read(cx).caret_bounds(cx).unwrap(),
            composer.editor_scroll.bounds(),
            composer.editor_scroll.offset(),
        )
    });
    assert!(offset.y < px(0.));
    assert!(caret.top() >= view.top() && caret.bottom() <= view.bottom());

    h.composer.read_with(&h.cx, |composer, _| {
        composer.editor_scroll.set_offset(Point::default())
    });
    h.cx.update(|window, _| window.refresh());
    h.cx.run_until_parked();
    let offset = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.offset());
    assert_eq!(offset.y, px(0.));

    h.cx.simulate_keystrokes("left");
    h.cx.update(|window, _| window.refresh());
    h.cx.run_until_parked();
    let (caret, view) = h.composer.read_with(&h.cx, |composer, cx| {
        (
            composer.editor.read(cx).caret_bounds(cx).unwrap(),
            composer.editor_scroll.bounds(),
        )
    });
    assert!(caret.top() >= view.top() && caret.bottom() <= view.bottom());
}

#[gpui_kit::test]
fn wheel_scrolling_right_after_typing_stays_where_it_was_scrolled(cx: &mut TestAppContext) {
    let mut h = harness(cx, "wheel");
    for line in 0..30 {
        if line > 0 {
            h.cx.simulate_keystrokes("shift-enter");
        }
        h.cx.simulate_input("line");
        h.cx.run_until_parked();
    }
    h.composer.read_with(&h.cx, |composer, _| {
        composer.editor_scroll.set_offset(Point::default())
    });
    h.cx.update(|window, _| window.refresh());
    h.cx.run_until_parked();

    let offset = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.offset());
    assert_eq!(offset.y, px(0.));
}

#[gpui_kit::test]
fn down_leaves_a_code_block_for_a_line_below(cx: &mut TestAppContext) {
    let mut h = harness(cx, "fence");
    h.cx.simulate_input("```tsx");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("const a = 1");
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("down");
    h.cx.simulate_input("after");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "```tsx\nconst a = 1\n```\n\nafter");
}

#[gpui_kit::test]
fn an_attached_file_is_saved_and_goes_with_the_message(cx: &mut TestAppContext) {
    let mut h = harness(cx, "attach");
    let source = std::env::temp_dir().join(format!("notes-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&source, "remember the milk").unwrap();
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.attach_paths(vec![source], window, cx)
    });
    h.cx.run_until_parked();
    let saved = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .attachments
            .first()
            .and_then(|attachment| attachment.saved.clone())
    });
    assert!(
        matches!(&saved, Some(hoshi_core::MessageAttachment::File { name, .. }) if name.starts_with("notes-")),
        "{saved:?}"
    );

    h.cx.simulate_input("read it");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    let left = h
        .composer
        .read_with(&h.cx, |composer, _| composer.attachments.len());
    assert_eq!(left, 0);
    let sent = h.workspace.read_with(&h.cx, |workspace, cx| {
        workspace.open.as_ref().and_then(|open| {
            open.read(cx)
                .items
                .iter()
                .find_map(|item| match &item.content {
                    ItemContent::UserMessage { attachments, .. } => Some(attachments.clone()),
                    _ => None,
                })
        })
    });
    assert_eq!(sent, saved.map(|saved| vec![saved]));
}

#[gpui_kit::test]
fn a_threads_draft_keeps_its_chips_and_files_while_another_thread_is_open(cx: &mut TestAppContext) {
    let mut h = harness(cx, "draft-chips");
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "u".into(),
            project_id: Some("p".into()),
            title: "other".into(),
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
    h.cx.simulate_input("read ");
    let source = std::env::temp_dir().join(format!("notes-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&source, "remember the milk").unwrap();
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.attach_paths(vec![source], window, cx)
    });
    h.cx.run_until_parked();
    let shown = |h: &mut Harness| {
        h.composer.read_with(&h.cx, |composer, cx| {
            (
                composer.text(cx),
                composer.editor.read(cx).tokens(cx).len(),
                composer.attachments.len(),
            )
        })
    };
    let before = shown(&mut h);
    assert_eq!((before.1, before.2), (1, 1), "{before:?}");

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("u", cx));
    h.cx.run_until_parked();
    assert_eq!(shown(&mut h), (String::new(), 0, 0));
    let kept = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .drafts
            .get("t")
            .map(|draft| draft.attachments.len())
    });
    assert_eq!(kept, Some(1));

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    h.cx.run_until_parked();
    assert_eq!(shown(&mut h), before);
}

#[gpui_kit::test]
fn a_file_still_saving_when_the_thread_changes_joins_its_draft(cx: &mut TestAppContext) {
    let mut h = harness(cx, "draft-saving");
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "u".into(),
            project_id: Some("p".into()),
            title: "other".into(),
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
    h.cx.simulate_input("read ");
    let source = std::env::temp_dir().join(format!("notes-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&source, "remember the milk").unwrap();
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.attach_paths(vec![source], window, cx)
    });
    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("u", cx));
    h.cx.run_until_parked();
    let kept = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .drafts
            .get("t")
            .map(|draft| draft.attachments.len())
    });
    assert_eq!(kept, Some(1));

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    h.cx.run_until_parked();
    let back = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .attachments
            .iter()
            .filter(|attachment| attachment.saved.is_some())
            .count()
    });
    assert_eq!(back, 1);
}

fn paste_screenshot(h: &mut Harness) {
    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    let screenshot = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Bmp, bmp);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&screenshot));
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();
}

#[gpui_kit::test]
fn a_pasted_screenshot_is_attached_as_a_png_and_text_still_pastes(cx: &mut TestAppContext) {
    let mut h = harness(cx, "paste");
    paste_screenshot(&mut h);
    let saved = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .attachments
            .iter()
            .map(|attachment| (attachment.name.clone(), attachment.saved.clone()))
            .collect::<Vec<_>>()
    });
    assert!(
        matches!(
            saved.as_slice(),
            [(shown, Some(hoshi_core::MessageAttachment::Image { name, mime_type, .. }))]
                if shown == "image.png" && name == "image.png" && mime_type == "image/png"
        ),
        "{saved:?}"
    );
    assert_eq!(value(&mut h), "");

    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("plain".into()));
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "plain");
}

#[gpui_kit::test]
fn a_pasted_image_with_file_and_bitmap_entries_attaches_only_once(cx: &mut TestAppContext) {
    let mut h = harness(cx, "paste-dedup");
    let shot = std::env::temp_dir().join(format!("hoshi-shot-{}.png", uuid::Uuid::new_v4()));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(&shot, &png).unwrap();

    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    let bitmap = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Bmp, bmp);

    let expected = shot.file_name().unwrap().to_string_lossy().into_owned();
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem {
        entries: vec![
            gpui_kit::ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(
                vec![shot.clone()].into(),
            )),
            gpui_kit::ClipboardEntry::Image(bitmap),
        ],
    });
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();

    let names = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(names, [expected]);
    let _ = std::fs::remove_file(&shot);
}

#[gpui_kit::test]
fn empty_paste_as_text_preserves_the_cross_block_selection(cx: &mut TestAppContext) {
    let mut h = harness(cx, "empty-paste");
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    h.cx.simulate_keystrokes("secondary-a");
    redraw(&mut h);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
    h.cx.simulate_keystrokes("ctrl-shift-v");
    redraw(&mut h);
    assert_eq!(value(&mut h), "ab\ncd");
    let selected = h.composer.read_with(&h.cx, |composer, cx| {
        composer.editor.read(cx).selected_markdown(cx)
    });
    assert_eq!(selected.as_deref(), Some("ab\ncd"));
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("replacement".into()));
    h.cx.simulate_keystrokes("ctrl-shift-v");
    redraw(&mut h);
    assert_eq!(value(&mut h), "replacement");
}

#[gpui_kit::test]
fn a_large_paste_goes_as_a_file_unless_pasted_as_text(cx: &mut TestAppContext) {
    let mut h = harness(cx, "large-paste");
    let large = "x".repeat(super::attachments::PASTED_TEXT_ATTACHMENT_BYTES);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(large.clone()));
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();
    let names = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(names, ["pasted-text.txt"]);
    assert!(!value(&mut h).contains('x'));

    h.cx.simulate_keystrokes("ctrl-shift-v");
    h.cx.run_until_parked();
    assert!(value(&mut h).contains(&large));
}

#[gpui_kit::test]
fn an_image_pasted_into_text_becomes_a_chip_sent_as_its_number(cx: &mut TestAppContext) {
    let mut h = harness(cx, "chip");
    h.cx.simulate_input("look at ");
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let shot = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, png);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&shot));
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();
    h.cx.simulate_input("please");
    assert_eq!(value(&mut h), "look at [image:1] please");

    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    let sent = h.workspace.read_with(&h.cx, |workspace, cx| {
        workspace.open.as_ref().and_then(|open| {
            open.read(cx)
                .items
                .iter()
                .find_map(|item| match &item.content {
                    ItemContent::UserMessage {
                        text, attachments, ..
                    } => Some((text.clone(), attachments.len())),
                    _ => None,
                })
        })
    });
    assert_eq!(sent, Some(("look at [Image #1] please".to_owned(), 1)));
}

#[gpui_kit::test]
fn a_bmp_pasted_into_text_updates_its_chip_label_once_converted_to_png(cx: &mut TestAppContext) {
    let mut h = harness(cx, "bmp-chip");
    h.cx.simulate_input("look at ");
    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    let shot = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Bmp, bmp);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&shot));
    h.cx.simulate_keystrokes("secondary-v");
    h.cx.run_until_parked();
    h.cx.simulate_input("please");
    assert_eq!(value(&mut h), "look at [image:1] please");

    let tokens = h.composer.read_with(&h.cx, |composer, cx| {
        composer
            .editor
            .read(cx)
            .tokens(cx)
            .into_iter()
            .map(|span| {
                (
                    span.range(),
                    span.token().id().to_string(),
                    span.token().label().to_string(),
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        tokens,
        [(8..17, "attachment:1".to_owned(), "image.png".to_owned())]
    );

    let draft_labels = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .drafts
            .get(&h.thread_id)
            .map(|draft| {
                draft
                    .blocks
                    .iter()
                    .flat_map(|block| block.chips.iter().map(|chip| chip.label.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    assert_eq!(draft_labels, ["image.png"]);
}

#[gpui_kit::test]
fn a_bmp_chip_relabel_retries_once_ime_composition_ends(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;

    let mut h = harness(cx, "bmp-chip-ime");
    h.cx.simulate_input("look at ");
    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    let shot = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Bmp, bmp);

    let tokens = |h: &mut Harness| {
        h.composer.read_with(&h.cx, |composer, cx| {
            composer
                .editor
                .read(cx)
                .tokens(cx)
                .into_iter()
                .map(|span| {
                    (
                        span.range(),
                        span.token().id().to_string(),
                        span.token().label().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        })
    };

    let clipboard = gpui_kit::ClipboardItem::new_image(&shot);
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        assert!(composer.paste_attachments(&clipboard, window, cx));
        let input = composer.editor.read(cx).active_input().unwrap().clone();
        input.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "sh", None, window, cx);
        });
    });
    h.cx.run_until_parked();

    assert_eq!(
        tokens(&mut h),
        [(8..17, "attachment:1".to_owned(), "image.bmp".to_owned())]
    );
    let draft_labels = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace
            .drafts
            .get(&h.thread_id)
            .map(|draft| {
                draft
                    .blocks
                    .iter()
                    .flat_map(|block| block.chips.iter().map(|chip| chip.label.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    assert_eq!(draft_labels, ["image.png"]);

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        let input = composer.editor.read(cx).active_input().unwrap().clone();
        input.update(cx, |input, cx| {
            input.replace_text_in_range(None, "ok", window, cx);
        });
    });
    h.cx.run_until_parked();

    assert_eq!(
        tokens(&mut h),
        [(8..17, "attachment:1".to_owned(), "image.png".to_owned())]
    );

    h.cx.simulate_input(" ");
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        assert!(composer.paste_attachments(&clipboard, window, cx));
        let input = composer.editor.read(cx).active_input().unwrap().clone();
        input.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "ab", None, window, cx);
        });
    });
    h.cx.run_until_parked();

    assert_eq!(
        tokens(&mut h)[1],
        (21..30, "attachment:2".to_owned(), "image.bmp".to_owned())
    );

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        let input = composer.editor.read(cx).active_input().unwrap().clone();
        input.update(cx, |input, cx| {
            input.unmark_text(window, cx);
        });
    });
    h.cx.run_until_parked();

    assert_eq!(
        tokens(&mut h),
        [
            (8..17, "attachment:1".to_owned(), "image.png".to_owned()),
            (21..30, "attachment:2".to_owned(), "image.png".to_owned()),
        ]
    );
}

#[gpui_kit::test]
fn a_bmp_still_saving_when_the_thread_changes_updates_its_parked_chip_without_clobbering_another_thread(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "parked-bmp");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .engine
            .dispatch(Command::ThreadCreate {
                thread_id: "u".into(),
                project_id: Some("p".into()),
                title: "other".into(),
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
        let kept_file = workspace
            .engine
            .save_file("notes.txt", "text/plain", b"hello")
            .unwrap();
        let mut other_draft = crate::drafts::Draft::from_text("other [file:1] ");
        other_draft.blocks[0].chips.push(crate::drafts::Chip {
            start: 6,
            end: 14,
            id: "attachment:1".into(),
            text: "[file:1]".into(),
            label: "notes.txt".into(),
        });
        other_draft.attachments.push(crate::drafts::Attachment {
            key: 1,
            chipped: true,
            attachment: kept_file,
        });
        workspace.set_draft("u", other_draft, cx);
    });

    h.cx.simulate_input("see ");
    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .unwrap();
    let clipboard = gpui_kit::ClipboardItem::new_image(&gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Bmp,
        bmp,
    ));
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        assert!(composer.paste_attachments(&clipboard, window, cx));
    });
    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("u", cx));
    h.cx.run_until_parked();

    let (other_names, other_chip_labels) = h.composer.read_with(&h.cx, |composer, cx| {
        let names = composer
            .attachments
            .iter()
            .map(|attachment| attachment.name.clone())
            .collect::<Vec<_>>();
        let labels = composer
            .editor
            .read(cx)
            .tokens(cx)
            .into_iter()
            .map(|span| span.token().label().to_string())
            .collect::<Vec<_>>();
        (names, labels)
    });
    assert_eq!(other_names, ["notes.txt"]);
    assert_eq!(other_chip_labels, ["notes.txt"]);

    let (parked_names, parked_chip_labels) = h.workspace.read_with(&h.cx, |workspace, _| {
        let draft = workspace.drafts.get("t").unwrap();
        let names = draft
            .attachments
            .iter()
            .map(|kept| match &kept.attachment {
                hoshi_core::MessageAttachment::Image { name, .. }
                | hoshi_core::MessageAttachment::File { name, .. } => name.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>();
        let labels = draft
            .blocks
            .iter()
            .flat_map(|block| block.chips.iter().map(|chip| chip.label.clone()))
            .collect::<Vec<_>>();
        (names, labels)
    });
    assert_eq!(parked_names, ["image.png"]);
    assert_eq!(parked_chip_labels, ["image.png"]);
}

#[gpui_kit::test]
fn the_docked_editor_goes_above_its_buttons_past_one_line(cx: &mut TestAppContext) {
    let mut h = harness(cx, "tall");
    let tall = |h: &mut Harness| h.composer.read_with(&h.cx, |composer, _| composer.tall);
    h.cx.simulate_input("short");
    h.cx.run_until_parked();
    assert!(!tall(&mut h));

    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second line");
    h.cx.run_until_parked();
    assert!(tall(&mut h));

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text("", window, cx)
    });
    h.cx.run_until_parked();
    assert!(!tall(&mut h));
}

#[gpui_kit::test]
fn up_recalls_sent_prompts_and_down_steps_back_to_empty(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history");
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    h.cx.simulate_input("second");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "");

    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "second");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "first");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "first");
    h.cx.simulate_keystrokes("down");
    assert_eq!(value(&mut h), "second");
    h.cx.simulate_keystrokes("down");
    assert_eq!(value(&mut h), "");

    h.cx.simulate_input("typed");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "typed");
}

#[gpui_kit::test]
fn up_recalls_only_what_was_sent_in_the_open_thread(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-per-thread");
    h.cx.simulate_input("in the first thread");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "u".into(),
            project_id: Some("p".into()),
            title: "other".into(),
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
    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("u", cx));
    h.cx.run_until_parked();

    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "");

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.open_thread("t", cx));
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "in the first thread");
}

#[gpui_kit::test]
fn up_skips_what_agents_and_hoshi_sent_in_the_user_s_place(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-authors");
    h.cx.simulate_input("mine");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    for (id, text, author) in [
        (
            "a",
            "a task from another thread",
            hoshi_core::MessageAuthor::Agent,
        ),
        ("h", "/compact", hoshi_core::MessageAuthor::Hoshi),
    ] {
        engine
            .dispatch(Command::MessageSend {
                thread_id: "t".into(),
                message_id: id.into(),
                text: text.into(),
                attachments: Vec::new(),
                author,
            })
            .unwrap();
    }
    h.cx.run_until_parked();

    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "mine");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "mine");
}

#[gpui_kit::test]
fn a_recalled_prompt_keeps_its_place_when_the_same_prompt_arrives(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-repeat");
    for text in ["first", "second"] {
        h.cx.simulate_input(text);
        h.cx.simulate_keystrokes("enter");
        h.cx.run_until_parked();
    }
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "second");

    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::MessageSend {
            thread_id: "t".into(),
            message_id: "again".into(),
            text: "second".into(),
            attachments: Vec::new(),
            author: hoshi_core::MessageAuthor::User,
        })
        .unwrap();
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "first");
}

#[gpui_kit::test]
fn up_past_the_oldest_page_read_reads_the_one_before(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-pages");
    for text in ["one", "two", "three"] {
        h.cx.simulate_input(text);
        h.cx.simulate_keystrokes("enter");
        h.cx.run_until_parked();
    }
    h.workspace.update(&mut h.cx, |workspace, cx| {
        let open = workspace.open.clone().unwrap();
        open.update(cx, |thread, _| {
            let two = thread
                .items
                .iter()
                .position(|item| {
                    matches!(&item.content, ItemContent::UserMessage { text, .. } if text == "two")
                })
                .unwrap();
            thread.items.drain(..two);
            thread.has_older = true;
        });
    });

    h.cx.simulate_keystrokes("up");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "two");
    h.cx.simulate_keystrokes("up");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "two");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "one");
}

#[gpui_kit::test]
fn down_empties_the_composer_once_the_recalled_prompt_is_gone(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-gone");
    h.cx.simulate_input("gone");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "gone");

    h.workspace.update(&mut h.cx, |workspace, cx| {
        let open = workspace.open.clone().unwrap();
        open.update(cx, |thread, _| thread.items.clear());
    });
    h.cx.simulate_keystrokes("down");
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn a_recalled_prompt_keeps_its_place_when_an_older_page_repeats_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-older-repeat");
    for text in ["second", "third"] {
        h.cx.simulate_input(text);
        h.cx.simulate_keystrokes("enter");
        h.cx.run_until_parked();
    }
    h.cx.simulate_keystrokes("up");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "second");

    h.workspace.update(&mut h.cx, |workspace, cx| {
        let open = workspace.open.clone().unwrap();
        open.update(cx, |thread, _| {
            let older = ["first", "second"].map(|text| {
                let mut item = thread.items[0].clone();
                item.id = format!("older-{text}");
                if let ItemContent::UserMessage { text: sent, .. } = &mut item.content {
                    *sent = text.into();
                }
                item
            });
            thread.items.splice(0..0, older);
        });
    });
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "first");
}

#[gpui_kit::test]
fn a_recalled_prompt_keeps_its_place_as_older_messages_load_above(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-older");
    for text in ["first", "second"] {
        h.cx.simulate_input(text);
        h.cx.simulate_keystrokes("enter");
        h.cx.run_until_parked();
    }
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "second");

    h.workspace.update(&mut h.cx, |workspace, cx| {
        let open = workspace.open.clone().unwrap();
        open.update(cx, |thread, _| {
            let mut older = thread.items[0].clone();
            older.id = "older".into();
            if let ItemContent::UserMessage { text, .. } = &mut older.content {
                *text = "older".into();
            }
            thread.items.insert(0, older);
        });
    });
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "first");
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "older");
}

#[gpui_kit::test]
fn arrows_typed_elsewhere_leave_the_composer_alone(cx: &mut TestAppContext) {
    let mut h = harness(cx, "history-unfocused");
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    h.cx.update(|window, cx| window.blur(cx));
    h.cx.simulate_keystrokes("up");
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn a_partial_model_match_keeps_the_add_action_and_the_matching_row(cx: &mut TestAppContext) {
    let mut h = harness(cx, "custom-picker");
    h.workspace.update(&mut h.cx, |w, cx| {
        w.engine
            .set_adapter(Some(Arc::new(hoshi_providers::ClaudeCodeAdapter::new(
                Some("missing-test-cli".into()),
                None,
            ))));
        w.toggle_custom_model("example-model".into(), cx);
    });
    h.cx.simulate_input("/mod");
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    h.cx.simulate_input("example");
    h.cx.run_until_parked();
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(h.cx.debug_bounds("model-row-0").is_some());
    let add = h.cx.debug_bounds("custom-model").unwrap().center();
    h.cx.simulate_click(add, gpui_kit::Modifiers::none());
    h.cx.run_until_parked();
    h.workspace.read_with(&h.cx, |w, _| {
        assert_eq!(
            w.settings.providers.claude_code.custom_models,
            ["example-model", "example"]
        );
    });
}

#[gpui_kit::test]
fn a_slash_command_hoshi_runs_opens_the_model_picker(cx: &mut TestAppContext) {
    let mut h = harness(cx, "slash");
    h.cx.simulate_input("/mod");
    h.cx.run_until_parked();
    let first = h
        .composer
        .read_with(&h.cx, |composer, _| composer.suggestions().first().cloned());
    assert!(
        matches!(
            first,
            Some(super::Suggestion::Command {
                action: Some(super::suggestions::ComposerAction::Model),
                ..
            })
        ),
        "{first:?}"
    );

    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "");
    let open = h.composer.read_with(&h.cx, |composer, _| composer.menu);
    assert_eq!(open, Some(super::FooterMenu::Model));
}

#[gpui_kit::test]
fn an_at_mention_becomes_a_chip_the_prompt_writes_as_a_path(cx: &mut TestAppContext) {
    let mut h = harness(cx, "mention");
    h.cx.simulate_input("read @mai");
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let offered = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .suggestions()
            .iter()
            .filter_map(|item| match item {
                super::Suggestion::Path(entry) => Some(entry.path.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert!(offered.contains(&"src/main.rs".to_owned()), "{offered:?}");

    let index = offered
        .iter()
        .position(|path| path == "src/main.rs")
        .unwrap();
    for _ in 0..index {
        h.cx.simulate_keystrokes("down");
    }
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "read @src/main.rs");
    let editor = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor().clone());
    let tokens = editor.read_with(&h.cx, |editor, cx| {
        editor
            .tokens(cx)
            .iter()
            .map(|span| (span.range(), span.token().label().to_string()))
            .collect::<Vec<_>>()
    });
    assert_eq!(tokens, vec![(5..17, "main.rs".to_owned())]);

    h.cx.simulate_keystrokes("backspace");
    h.cx.simulate_keystrokes("backspace");
    assert_eq!(value(&mut h), "read");
}

#[gpui_kit::test]
fn a_model_mention_names_the_model_and_leaves_the_threads(cx: &mut TestAppContext) {
    let mut h = harness(cx, "model-mention");
    let model = |slug: &str, name: &str| hoshi_core::ModelInfo {
        slug: slug.into(),
        name: name.into(),
        short_name: name.into(),
        legacy: false,
        secondary: false,
        is_new: false,
        update_required: false,
        efforts: Vec::new(),
        default_effort: None,
        fast_mode: false,
        ultracode: false,
    };
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![hoshi_core::ProviderModels {
            provider: "codex".into(),
            default_model: None,
            models: vec![
                model("gpt-6.1", "GPT-6.1"),
                model("gpt-6.1-mini", "GPT-6.1 Mini"),
            ],
            compacts_idle_threads: false,
        }];
    });
    let before = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.model.thread("t").cloned())
        .map(|thread| (thread.provider, thread.model));
    h.cx.simulate_input("review it @gpt:codex");
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let offered = h.composer.read_with(&h.cx, |composer, _| {
        composer
            .suggestions()
            .iter()
            .map(|item| match item {
                super::Suggestion::Model(mention) => mention.model.slug.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(offered, ["gpt-6.1", "gpt-6.1-mini"]);

    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "review it model:codex/gpt-6.1");
    let editor = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor().clone());
    let labels = editor.read_with(&h.cx, |editor, cx| {
        editor
            .tokens(cx)
            .iter()
            .map(|span| span.token().label().to_string())
            .collect::<Vec<_>>()
    });
    assert_eq!(labels, ["GPT-6.1"]);
    let after = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.model.thread("t").cloned())
        .map(|thread| (thread.provider, thread.model));
    assert_eq!(before, after);
}

fn catalog(provider: &str, models: &[(&str, &str)]) -> hoshi_core::ProviderModels {
    hoshi_core::ProviderModels {
        provider: provider.into(),
        default_model: None,
        models: models
            .iter()
            .map(|(slug, name)| hoshi_core::ModelInfo {
                slug: (*slug).into(),
                name: (*name).into(),
                short_name: (*name).into(),
                legacy: false,
                secondary: false,
                is_new: false,
                update_required: false,
                efforts: Vec::new(),
                default_effort: None,
                fast_mode: false,
                ultracode: false,
            })
            .collect(),
        compacts_idle_threads: false,
    }
}

fn offered(h: &mut Harness) -> Vec<String> {
    h.composer.read_with(&h.cx, |composer, _| {
        composer
            .suggestions()
            .iter()
            .map(|item| match item {
                super::Suggestion::Model(mention) => format!("model {}", mention.model.slug),
                super::Suggestion::Path(entry) => format!("path {}", entry.path),
                _ => String::new(),
            })
            .collect()
    })
}

#[gpui_kit::test]
fn letters_naming_only_a_provider_keep_files_first(cx: &mut TestAppContext) {
    let mut h = harness(cx, "provider-letters");
    let root = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.project("p").unwrap().workspace_root.clone()
    });
    std::fs::create_dir_all(std::path::Path::new(&root).join("config")).unwrap();
    std::fs::write(std::path::Path::new(&root).join("config/app.toml"), "").unwrap();
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![
            catalog("claudeCode", &[("claude-sonnet-5-5", "Claude Sonnet 5.5")]),
            catalog("codex", &[("gpt-6.1", "GPT-6.1")]),
            catalog("copilot", &[("claude-opus-5.5", "Claude Opus 5.5")]),
        ];
    });
    h.cx.simulate_input("read @co");
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let offered = offered(&mut h);
    assert!(
        offered
            .first()
            .is_some_and(|first| first.starts_with("path ")),
        "{offered:?}"
    );
    assert!(
        !offered.iter().any(|item| item.starts_with("model ")),
        "{offered:?}"
    );
}

#[gpui_kit::test]
fn models_lead_and_files_start_a_section_of_their_own(cx: &mut TestAppContext) {
    let mut h = harness(cx, "models-and-files");
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![catalog("codex", &[("maia-1", "Maia 1")])];
    });
    h.cx.simulate_input("read @mai");
    h.cx.run_until_parked();
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let listed = offered(&mut h);
    assert_eq!(listed[0], "model maia-1");
    assert!(
        listed.contains(&"path src/main.rs".to_owned()),
        "{listed:?}"
    );
    assert_eq!(
        listed
            .iter()
            .filter(|item| item.starts_with("model "))
            .count(),
        1
    );
    let (section, active) = h.composer.read_with(&h.cx, |composer, _| {
        (
            super::suggestions::files_section(composer.suggestions()),
            composer.active,
        )
    });
    assert_eq!(section, Some(1));
    assert_eq!(active, 0);

    h.cx.simulate_input("n");
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let listed = offered(&mut h);
    assert!(
        listed.iter().all(|item| item.starts_with("path ")),
        "{listed:?}"
    );
    let section = h.composer.read_with(&h.cx, |composer, _| {
        super::suggestions::files_section(composer.suggestions())
    });
    assert_eq!(section, None);
}

#[gpui_kit::test]
fn a_new_query_drops_the_previous_empty_result_message(cx: &mut TestAppContext) {
    let mut h = harness(cx, "stale-status");
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![catalog("codex", &[("maia-1", "Maia 1")])];
    });
    h.cx.simulate_input("read @zzq");
    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();
    let status = h
        .composer
        .read_with(&h.cx, |composer, _| composer.status.clone());
    assert!(status.is_some());

    h.cx.simulate_keystrokes("backspace backspace backspace");
    h.cx.simulate_input("mai");
    h.cx.run_until_parked();

    let (listed, status) = h.composer.read_with(&h.cx, |composer, _| {
        (composer.suggestions().len(), composer.status.clone())
    });
    assert_eq!(listed, 1);
    assert_eq!(status, None);
}

#[gpui_kit::test]
fn finishing_the_file_search_keeps_the_highlighted_model(cx: &mut TestAppContext) {
    let mut h = harness(cx, "keep-highlight");
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![catalog(
            "codex",
            &[("maia-1", "Maia 1"), ("maia-2", "Maia 2")],
        )];
    });
    h.cx.simulate_input("read @mai");
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("down");
    let active = h.composer.read_with(&h.cx, |composer, _| composer.active);
    assert_eq!(active, 1);

    h.cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    h.cx.run_until_parked();

    let active = h.composer.read_with(&h.cx, |composer, _| composer.active);
    assert_eq!(active, 1);
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "read model:codex/maia-2");
}

/// Puts a request in the read model as if the agent had asked it. The engine never saw it,
/// so answering it fails with `RequestNotPending`: that failure proves the answer went out.
fn ask(h: &mut Harness, id: &str, content: ItemContent) {
    let item = ThreadItem {
        id: id.into(),
        thread_id: h.thread_id.clone(),
        created_at: "2026-11-12T10:00:00Z".into(),
        content,
    };
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::ItemAdded { item });
        cx.notify();
    });
    h.cx.run_until_parked();
}

fn state(h: &mut Harness) -> (String, Option<String>) {
    h.composer.read_with(&h.cx, |composer, _| {
        (
            composer.placeholder.to_string(),
            composer.error.as_ref().map(ToString::to_string),
        )
    })
}

fn question(labels: &[&str]) -> Question {
    Question {
        header: "Pick".into(),
        question: "Which one?".into(),
        options: labels
            .iter()
            .map(|label| QuestionOption {
                label: (*label).into(),
                description: String::new(),
                preview: None,
            })
            .collect(),
        multi_select: false,
    }
}

#[gpui_kit::test]
fn typed_text_declines_a_pending_approval(cx: &mut TestAppContext) {
    let mut h = harness(cx, "approval");
    ask(
        &mut h,
        "r1",
        ItemContent::Approval {
            tool_call_id: None,
            tool_name: "Bash".into(),
            input: r#"{"command":"rm -rf build"}"#.into(),
            reason: None,
            can_accept_for_session: true,
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        },
    );
    assert_eq!(state(&mut h).0, crate::m::request_approval_placeholder());

    h.cx.simulate_input("use cargo clean instead");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "");
    let error = state(&mut h).1.unwrap_or_default();
    assert_eq!(error, crate::m::error_request_not_pending());
}

#[gpui_kit::test]
fn an_image_keeps_the_selected_answer(cx: &mut TestAppContext) {
    let mut h = harness(cx, "selected-image");
    let mut first = question(&["red", "blue"]);
    first.multi_select = true;
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![first, question(&["big", "small"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: vec![],
        },
    );
    h.cx.simulate_keystrokes("1");
    h.cx.run_until_parked();
    paste_screenshot(&mut h);
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.sending.insert("q1".into());
        let request = composer.pending_request(cx).unwrap();
        composer.pick_option(&request, "blue", true, window, cx);
        assert_eq!(composer.progress["q1"].selected, ["red"]);
        composer.remove_attachment(composer.attachments[0].key, window, cx);
        assert_eq!(composer.attachments.len(), 1);
        composer.sending.remove("q1");
        composer.sending.insert("other-request".into());
    });
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    h.composer.read_with(&h.cx, |composer, _| {
        let progress = &composer.progress["q1"];
        assert_eq!(progress.answers, ["red"]);
        assert_eq!(progress.attachments[0].len(), 1);
    });
}

#[gpui_kit::test]
fn image_only_answers_survive_back_and_rejected_submission(cx: &mut TestAppContext) {
    let mut h = harness(cx, "question-back");
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![question(&["red", "blue"]), question(&["big", "small"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );
    paste_screenshot(&mut h);
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    h.composer.read_with(&h.cx, |composer, _| {
        assert_eq!(composer.progress["q1"].answers, ["[Image #1]"]);
        assert!(composer.attachments.is_empty());
    });
    h.cx.simulate_input("second");
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        let request = composer.pending_request(cx).unwrap();
        composer.back(&request, window, cx);
    });
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "");
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        assert_eq!(composer.attachments.len(), 1);
        let request = composer.pending_request(cx).unwrap();
        composer.pick_option(&request, "red", false, window, cx);
    });
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "second");
    paste_screenshot(&mut h);
    let text = value(&mut h);
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), text);
    h.composer.read_with(&h.cx, |composer, _| {
        assert!(composer.error.is_some());
        assert_eq!(composer.attachments.len(), 1);
        assert!(composer.progress["q1"].attachments[0].is_empty());
    });
}

#[gpui_kit::test]
fn custom_answers_take_only_their_own_images(cx: &mut TestAppContext) {
    let mut h = harness(cx, "answer-image");
    h.cx.simulate_input("later");
    paste_screenshot(&mut h);
    let original = value(&mut h);
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![
                question(&["red", "blue"]),
                question(&["big", "small"]),
                question(&["yes", "no"]),
            ],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );
    assert_eq!(value(&mut h), "");
    h.cx.simulate_keystrokes("1");
    h.cx.run_until_parked();
    paste_screenshot(&mut h);
    h.cx.simulate_input("match this");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "");
    h.composer.read_with(&h.cx, |composer, cx| {
        let progress = &composer.progress["q1"];
        assert_eq!(progress.answers, ["red", "match this"]);
        assert!(progress.attachments[0].is_empty());
        assert_eq!(progress.attachments[1].len(), 1);
        assert!(composer.attachments.is_empty());
        let draft = &composer.workspace.read(cx).drafts[&h.thread_id];
        assert_eq!(draft.attachments.len(), 1);
        assert_ne!(draft.attachments[0].attachment, progress.attachments[1][0]);
    });
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![
                question(&["red", "blue"]),
                question(&["big", "small"]),
                question(&["yes", "no"]),
            ],
            status: RequestStatus::Resolved,
            answers: Some(vec!["red".into(), "match this".into(), "yes".into()]),
            answer_attachments: Vec::new(),
        },
    );
    assert_eq!(value(&mut h), original);
    assert_eq!(
        h.composer
            .read_with(&h.cx, |composer, _| composer.attachments.len()),
        1
    );
}

#[gpui_kit::test]
fn digits_answer_questions_one_by_one(cx: &mut TestAppContext) {
    let mut h = harness(cx, "questions");
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![question(&["red", "blue"]), question(&["small", "big"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );
    assert_eq!(state(&mut h).0, crate::m::request_question_placeholder());

    h.cx.simulate_keystrokes("2");
    h.cx.run_until_parked();
    let progress = h
        .composer
        .read_with(&h.cx, |composer, _| composer.progress.get("q1").cloned());
    assert_eq!(
        progress.map(|progress| (progress.index, progress.answers)),
        Some((1, vec!["blue".to_owned()]))
    );
    assert_eq!(value(&mut h), "", "the digit picked, it was not typed");

    h.cx.simulate_keystrokes("1");
    h.cx.run_until_parked();
    let error = state(&mut h).1.unwrap_or_default();
    assert_eq!(error, crate::m::error_request_not_pending());
}

#[gpui_kit::test]
fn digits_typed_elsewhere_leave_the_question_unanswered(cx: &mut TestAppContext) {
    let mut h = harness(cx, "questions-unfocused");
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![question(&["red", "blue"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );

    h.cx.update(|window, cx| window.blur(cx));
    h.cx.simulate_keystrokes("2");
    h.cx.run_until_parked();
    let progress = h
        .composer
        .read_with(&h.cx, |composer, _| composer.progress.get("q1").cloned());
    assert!(progress.is_none());
    assert_eq!(state(&mut h).1, None);
}

#[gpui_kit::test]
fn a_long_question_wraps_inside_the_window(cx: &mut TestAppContext) {
    let mut h = harness(cx, "long-question");
    let long = Question {
        question: "Which of these should the note save? ".repeat(20),
        ..question(&["one", "two"])
    };
    ask(
        &mut h,
        "q1",
        ItemContent::Questions {
            questions: vec![long, question(&["red", "blue"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );
    h.cx.update(|window, cx| window.draw(cx).clear(cx));

    let text = h.cx.debug_bounds("question-text").unwrap();
    assert!(text.right() <= px(800.), "{text:?}");
    assert!(text.size.height > px(40.), "{text:?}");
}

#[gpui_kit::test]
fn a_draft_becomes_a_thread_of_its_project_with_its_first_message(cx: &mut TestAppContext) {
    let mut h = harness(cx, "draft");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    h.composer.update(&mut h.cx, |composer, cx| {
        composer.set_access(AccessMode::Ask, false, cx)
    });
    h.cx.run_until_parked();
    h.cx.simulate_input("start here");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    let (thread, sent, draft) = h.workspace.read_with(&h.cx, |workspace, cx| {
        let open = workspace
            .open
            .as_ref()
            .expect("the new thread opens")
            .read(cx);
        let thread = workspace.model.thread(&open.thread_id).cloned().unwrap();
        let sent: Vec<String> = open
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ItemContent::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        (thread, sent, workspace.draft.clone())
    });
    assert_ne!(thread.id, "t");
    assert_eq!(thread.project_id.as_deref(), Some("p"));
    assert_eq!(thread.access_mode, AccessMode::Ask);
    assert_eq!(sent, vec!["start here".to_owned()]);
    assert_eq!(draft, None);
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn a_delegated_tasks_request_shows_above_and_typing_still_goes_to_the_thread(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "delegated");
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "c".into(),
            project_id: Some("p".into()),
            title: "Fix CI".into(),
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
    h.cx.run_until_parked();
    h.thread_id = "c".into();
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.model.apply(&Event::ThreadDelegated {
            thread_id: "c".into(),
            parent_thread_id: "t".into(),
            shares_worktree: false,
        });
    });
    ask(
        &mut h,
        "r1",
        ItemContent::Approval {
            tool_call_id: None,
            tool_name: "Bash".into(),
            input: r#"{"command":"cargo test"}"#.into(),
            reason: None,
            can_accept_for_session: false,
            status: RequestStatus::Pending,
            decision: None,
            feedback: None,
        },
    );
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(h.cx.debug_bounds("delegated-request").is_some());
    assert_ne!(state(&mut h).0, crate::m::request_approval_placeholder());

    h.cx.simulate_input("carry on");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(user_messages(&mut h), vec!["carry on".to_owned()]);
    assert_eq!(state(&mut h).1, None);
}

#[gpui_kit::test]
fn the_footer_sets_the_threads_access_and_effort(cx: &mut TestAppContext) {
    let mut h = harness(cx, "footer");
    h.composer.update(&mut h.cx, |composer, cx| {
        composer.set_access(AccessMode::Ask, true, cx);
        composer.set_model(|choice| choice.effort = Some(Effort::High), cx);
    });
    h.cx.run_until_parked();

    let thread = h.workspace.read_with(&h.cx, |workspace, _| {
        workspace.model.thread("t").cloned().unwrap()
    });
    assert_eq!(thread.access_mode, AccessMode::Ask);
    assert!(thread.plan_mode);
    assert_eq!(thread.effort, Some(Effort::High));
}

#[gpui_kit::test]
fn stale_question_drafts_are_pruned_on_startup(cx: &mut TestAppContext) {
    let mut h = harness(cx, "stale-drafts");
    let home = std::env::temp_dir().join(format!("drafts-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let mut drafts = std::collections::HashMap::new();
    drafts.insert(
        "question:t:0:closed".to_owned(),
        crate::drafts::Draft::from_text("old"),
    );
    drafts.insert("t".to_owned(), crate::drafts::Draft::from_text("keep"));
    crate::drafts::save(&home, &drafts).unwrap();
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.load_drafts(&home, cx);
        assert_eq!(workspace.drafts.len(), 1);
        assert!(workspace.drafts.contains_key("t"));
    });
    h.cx.run_until_parked();
}

#[gpui_kit::test]
fn new_thread_choices_outlive_a_restart(cx: &mut TestAppContext) {
    let mut h = harness(cx, "choices");
    let home = std::env::temp_dir().join(format!("hoshi-native-choices-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.load_drafts(&home, cx));
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    h.composer.update(&mut h.cx, |composer, cx| {
        composer.set_access(AccessMode::FullAccess, true, cx);
        composer.set_model(|choice| choice.fast_mode = true, cx);
    });
    h.cx.run_until_parked();

    let saved = crate::choices::load(&home);
    assert_eq!(saved.access_mode, AccessMode::FullAccess);
    assert!(saved.plan_mode);
    let kept = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.last_used.clone());
    assert_eq!(saved, kept);
}

#[gpui_kit::test]
fn fixed_defaults_start_each_draft_and_a_change_in_one_stays_in_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "fixed-defaults");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.new_threads.access_mode = Some(AccessMode::FullAccess);
        workspace.settings.new_threads.workspace =
            Some(hoshi_core::NewThreadWorkspace::NewWorktree);
        workspace.start_draft(Some("p".into()), cx)
    });
    let access = |h: &mut Harness| {
        h.workspace.read_with(&h.cx, |workspace, _| {
            (
                workspace.choices.access_mode,
                workspace.last_used.access_mode,
                workspace.choices.worktree,
            )
        })
    };
    assert_eq!(
        access(&mut h),
        (AccessMode::FullAccess, AccessMode::default(), true)
    );

    h.composer.update(&mut h.cx, |composer, cx| {
        composer.set_access(AccessMode::Ask, false, cx)
    });
    assert_eq!(access(&mut h), (AccessMode::Ask, AccessMode::Ask, true));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.start_draft(Some("p".into()), cx)
    });
    assert_eq!(
        access(&mut h),
        (AccessMode::FullAccess, AccessMode::Ask, true)
    );

    h.workspace
        .update(&mut h.cx, |workspace, cx| workspace.start_draft(None, cx));
    assert!(!access(&mut h).2);
}

fn user_messages(h: &mut Harness) -> Vec<String> {
    h.workspace.read_with(&h.cx, |workspace, cx| {
        workspace
            .open
            .as_ref()
            .map(|open| {
                open.read(cx)
                    .items
                    .iter()
                    .filter_map(|item| match &item.content {
                        ItemContent::UserMessage { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn stale_cache(h: &mut Harness) {
    h.cx.run_until_parked();
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.models = vec![hoshi_core::ProviderModels {
            provider: hoshi_core::default_provider(),
            compacts_idle_threads: true,
            ..Default::default()
        }];
        workspace.context_usages.insert(
            "t".into(),
            hoshi_core::ContextUsage {
                used_tokens: 250_000,
                max_tokens: Some(1_000_000),
                cache_ttl_secs: Some(300),
                cache_expires_at: Some(1),
            },
        );
        cx.notify();
    });
    h.cx.run_until_parked();
}

#[gpui_kit::test]
fn a_send_after_the_cache_ran_out_compacts_first(cx: &mut TestAppContext) {
    let mut h = harness(cx, "compact-first");
    stale_cache(&mut h);
    let due = h
        .composer
        .read_with(&h.cx, |composer, cx| composer.compaction(cx));
    assert_eq!(
        due,
        Some(super::context::Due {
            tokens: 250_000,
            compact: true
        })
    );

    h.cx.simulate_input("carry on");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(value(&mut h), "");
    assert_eq!(user_messages(&mut h), ["/compact", "carry on"]);
}

#[gpui_kit::test]
fn a_held_message_shows_above_the_composer_and_edit_puts_it_back(cx: &mut TestAppContext) {
    let mut h = harness(cx, "held");
    let held = hoshi_core::HeldMessage {
        thread_id: "t".into(),
        message_id: "m1".into(),
        text: "carry on".into(),
        attachments: Vec::new(),
    };
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.held_messages.insert("t".into(), held.clone());
        cx.notify();
    });
    h.cx.run_until_parked();
    let shown = h
        .composer
        .update(&mut h.cx, |composer, cx| composer.render_held(cx).is_some());
    assert!(shown);

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.fill(held, window, cx)
    });
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "carry on");

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.held_messages.clear();
        cx.notify();
    });
    let shown = h
        .composer
        .update(&mut h.cx, |composer, cx| composer.render_held(cx).is_some());
    assert!(!shown);
}

#[gpui_kit::test]
fn no_chip_shows_when_idle_threads_never_compact_or_the_provider_does_not(cx: &mut TestAppContext) {
    let mut h = harness(cx, "compact-never");
    stale_cache(&mut h);
    let due = |h: &mut Harness| {
        h.composer
            .read_with(&h.cx, |composer, cx| composer.compaction(cx))
    };
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.settings.providers.idle_compaction = hoshi_core::IdleCompaction::Never;
    });
    assert_eq!(due(&mut h), None);

    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.settings.providers.idle_compaction =
            hoshi_core::IdleCompaction::BeforeCacheExpires;
    });
    assert!(due(&mut h).is_some());

    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models[0].compacts_idle_threads = false;
    });
    assert_eq!(due(&mut h), None);
}

#[gpui_kit::test]
fn keeping_the_history_sends_without_compacting(cx: &mut TestAppContext) {
    let mut h = harness(cx, "keep-history");
    stale_cache(&mut h);
    h.composer.update(&mut h.cx, |composer, cx| {
        composer.kept_history.insert("t".into());
        cx.notify();
    });

    h.cx.simulate_input("carry on");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();

    assert_eq!(user_messages(&mut h), ["carry on"]);
}

fn pull_request(state: hoshi_core::PullRequestState, unresolved: u32) -> hoshi_core::PullRequest {
    hoshi_core::PullRequest {
        forge: hoshi_core::ForgeKind::Github,
        number: 42,
        title: "Login".into(),
        url: "https://github.com/nxtvoid/demo/pull/42".into(),
        author: None,
        head_branch: "feat/login".into(),
        head_sha: None,
        base_branch: "main".into(),
        state,
        checks: None,
        unresolved_comments: unresolved,
        open_tasks: 0,
        changes_requested: false,
        turn: None,
        conflicts: false,
        additions: 0,
        deletions: 0,
        updated_at: "2026-11-16T10:00:00Z".into(),
    }
}

/// Sets the thread's branch and its project root's, once the engine has told its own read
/// of the root, which would land over them.
fn on_branch(h: &mut Harness, branch: &str, root: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    h.cx.run_until_parked();
    while !h.workspace.read_with(&h.cx, |workspace, _| {
        workspace.project_branches.contains_key("p")
    }) {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine never read the root's branch"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.cx.run_until_parked();
    }
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::ThreadBranchSet {
            thread_id: "t".into(),
            branch: Some(branch.into()),
        });
        workspace
            .project_branches
            .insert("p".into(), Some(root.into()));
        cx.notify();
    });
    redraw(h);
}

#[gpui_kit::test]
fn the_branch_notice_waits_for_a_message_and_goes_once_the_root_is_back(cx: &mut TestAppContext) {
    let mut h = harness(cx, "branch-notice");
    on_branch(&mut h, "feat/login", "main");
    assert!(
        !shows(&mut h, "branch-notice"),
        "an idle thread is left alone"
    );

    h.cx.simulate_input("go on");
    redraw(&mut h);
    assert!(shows(&mut h, "branch-notice"));

    on_branch(&mut h, "feat/login", "feat/login");
    assert!(!shows(&mut h, "branch-notice"));
}

#[gpui_kit::test]
fn reviewing_someone_elses_pull_request_does_not_show_a_review_notice(cx: &mut TestAppContext) {
    let mut h = harness(cx, "reviewer-notice");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        let mut pr = pull_request(hoshi_core::PullRequestState::Open, 1);
        pr.author = Some("owner".into());
        workspace.logins.insert(pr.forge, "reviewer".into());
        workspace.pull_requests.insert("t".into(), pr);
        cx.notify();
    });
    redraw(&mut h);
    assert!(!shows(&mut h, "review-notice"));
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .logins
            .insert(hoshi_core::ForgeKind::Github, "Owner".into());
        cx.notify();
    });
    redraw(&mut h);
    assert!(shows(&mut h, "review-notice"));
}

#[gpui_kit::test]
fn open_review_comments_offer_their_address_while_the_agent_rests(cx: &mut TestAppContext) {
    let mut h = harness(cx, "review-notice");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.pull_requests.insert(
            "t".into(),
            pull_request(hoshi_core::PullRequestState::Open, 2),
        );
        cx.notify();
    });
    redraw(&mut h);
    assert!(shows(&mut h, "review-notice"));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: "2026-11-16T10:00:00Z".into(),
            model: None,
        });
        cx.notify();
    });
    redraw(&mut h);
    assert!(!shows(&mut h, "review-notice"), "not while the agent works");
}

#[gpui_kit::test]
fn a_stop_holds_until_its_turn_ends(cx: &mut TestAppContext) {
    let mut h = harness(cx, "stopping");
    let since = |h: &mut Harness| {
        h.workspace
            .read_with(&h.cx, |workspace, _| workspace.stopping_since("t"))
    };
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: "2026-11-16T10:00:00Z".into(),
            model: None,
        });
        workspace.mark_stopping("t", cx);
    });
    assert!(since(&mut h).is_some());

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::TurnCompleted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            outcome: hoshi_core::TurnOutcome::Interrupted,
            at: "2026-11-16T10:00:05Z".into(),
        });
        cx.notify();
    });
    assert!(since(&mut h).is_none());
}

fn redraw(h: &mut Harness) {
    h.cx.run_until_parked();
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn shows(h: &mut Harness, selector: &'static str) -> bool {
    h.cx.debug_bounds(selector).is_some()
}

fn queue(
    entries: &[(&str, hoshi_core::MessageSender)],
    can_resume: bool,
) -> hoshi_core::ThreadQueue {
    hoshi_core::ThreadQueue {
        thread_id: "t".into(),
        messages: entries
            .iter()
            .map(|(id, sender)| hoshi_core::QueueEntry {
                message_id: (*id).into(),
                text: format!("queued {id}"),
                attachments: Vec::new(),
                held: true,
                sender: *sender,
            })
            .collect(),
        can_resume,
    }
}

#[gpui_kit::test]
fn queued_messages_list_above_the_composer_and_an_empty_one_offers_resume(cx: &mut TestAppContext) {
    use hoshi_core::MessageSender::{Hoshi, User};
    let mut h = harness(cx, "queue");
    redraw(&mut h);
    assert!(!shows(&mut h, "queued-messages"));
    assert!(shows(&mut h, "composer-send"));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .queues
            .insert("t".into(), queue(&[("m1", User), ("m2", Hoshi)], true));
        cx.notify();
    });
    redraw(&mut h);
    assert!(shows(&mut h, "queued-messages"));
    assert!(shows(&mut h, "queue-send-m1"));
    assert!(
        !shows(&mut h, "queue-send-m2"),
        "hoshi's own news has no Send now"
    );
    assert!(shows(&mut h, "queue-remove-m2"));
    assert!(shows(&mut h, "composer-resume"));
    assert!(!shows(&mut h, "composer-send"));

    h.cx.simulate_input("more");
    redraw(&mut h);
    assert!(shows(&mut h, "composer-send"), "written text sends");
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text("", window, cx)
    });

    let remove = h.cx.debug_bounds("queue-remove-m1").unwrap().center();
    h.cx.simulate_click(remove, gpui_kit::Modifiers::none());
    h.cx.run_until_parked();
    assert_eq!(state(&mut h).1, Some(crate::m::queue_message_gone()));
}

#[gpui_kit::test]
fn send_now_waits_for_the_running_turn_and_resume_for_an_idle_thread(cx: &mut TestAppContext) {
    let mut h = harness(cx, "queue-busy");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.queues.insert(
            "t".into(),
            queue(&[("m1", hoshi_core::MessageSender::User)], true),
        );
        workspace.model.apply(&Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: "2026-11-15T10:00:00Z".into(),
            model: None,
        });
        cx.notify();
    });
    redraw(&mut h);
    assert!(shows(&mut h, "queued-messages"));
    assert!(!shows(&mut h, "queue-send-m1"));
    assert!(!shows(&mut h, "composer-resume"));
}

#[gpui_kit::test]
fn picking_a_permission_closes_its_menu(cx: &mut TestAppContext) {
    let mut h = harness(cx, "access-menu");
    h.composer.update(&mut h.cx, |composer, cx| {
        composer.set_menu(super::footer::FooterMenu::Access, true, cx)
    });
    redraw(&mut h);
    assert!(shows(&mut h, "menu-item-access-FullAccess"));
    h.cx.simulate_keystrokes("end enter");
    redraw(&mut h);
    let access = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.choices.access_mode);
    assert_eq!(access, hoshi_core::AccessMode::FullAccess, "the pick took");
    let menu = h.composer.read_with(&h.cx, |composer, _| composer.menu);
    assert_eq!(menu, None);
}

#[gpui_kit::test]
fn the_picker_lists_every_provider_of_a_started_thread(cx: &mut TestAppContext) {
    let mut h = harness(cx, "picker-providers");
    let catalog = |provider: String, slug: &str| hoshi_core::ProviderModels {
        provider,
        models: vec![hoshi_core::ModelInfo {
            slug: slug.into(),
            name: slug.into(),
            short_name: slug.into(),
            legacy: false,
            secondary: false,
            is_new: false,
            update_required: false,
            efforts: Vec::new(),
            default_effort: None,
            fast_mode: false,
            ultracode: false,
        }],
        ..Default::default()
    };
    let started = Event::SessionAttached {
        thread_id: "t".into(),
        session_id: "s".into(),
    };
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.models = vec![
            catalog(hoshi_core::default_provider(), "opus"),
            catalog("codex".into(), "gpt"),
        ];
        workspace.model.apply(&started);
        cx.notify();
    });
    let listed = |h: &mut Harness| {
        h.composer.read_with(&h.cx, |composer, cx| {
            composer
                .picker_catalogs(cx)
                .into_iter()
                .map(|catalog| catalog.provider)
                .collect::<Vec<_>>()
        })
    };
    let every = vec![hoshi_core::default_provider(), "codex".to_owned()];
    assert_eq!(listed(&mut h), every);

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "turn".into(),
            at: "2026-11-13T10:00:00Z".into(),
            model: None,
        });
        cx.notify();
    });
    assert_eq!(listed(&mut h), every, "while its agent works too");

    h.cx.update(|window, cx| {
        h.composer.update(cx, |composer, cx| {
            super::model_picker::PickerHost::pick_model(
                composer,
                "codex".into(),
                "gpt".into(),
                window,
                cx,
            )
        })
    });
    h.cx.run_until_parked();
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    let thread = engine
        .snapshot()
        .threads
        .into_iter()
        .find(|thread| thread.id == "t")
        .unwrap();
    assert_eq!(thread.provider, "codex");
    assert_eq!(thread.model.as_deref(), Some("gpt"));
}

#[gpui_kit::test]
fn a_pending_provider_switch_shows_in_the_composer_until_cancelled(cx: &mut TestAppContext) {
    let mut h = harness(cx, "handoff");
    redraw(&mut h);
    assert!(!shows(&mut h, "handoff-pending"));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::ThreadModelSet {
            thread_id: "t".into(),
            provider: hoshi_core::default_provider(),
            model: Some("sonnet".into()),
            effort: None,
            fast_mode: false,
            ultracode: false,
        });
        workspace.model.apply(&Event::ThreadModelPending {
            thread_id: "t".into(),
            choice: Some(hoshi_core::ModelChoice {
                provider: "codex".into(),
                model: Some("gpt".into()),
                effort: None,
                fast_mode: false,
                ultracode: false,
            }),
        });
        cx.notify();
    });
    redraw(&mut h);
    assert!(shows(&mut h, "handoff-pending"));
    let text = h.workspace.read_with(&h.cx, |workspace, _| {
        crate::m::handoff_pending(
            super::handoff::model_name(workspace, &hoshi_core::default_provider(), Some("sonnet")),
            super::handoff::model_name(workspace, "codex", Some("gpt")),
        )
    });
    assert_eq!(text, "Context handoff pending · sonnet → gpt");
    let footer = h.composer.read_with(&h.cx, |composer, cx| {
        composer.target(cx).map(|target| target.choice.provider)
    });
    assert_eq!(
        footer.as_deref(),
        Some("codex"),
        "the footer shows the model the next message uses"
    );

    let cancel = h.cx.debug_bounds("handoff-cancel").unwrap().center();
    h.cx.simulate_click(cancel, gpui_kit::Modifiers::none());
    h.cx.run_until_parked();
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    let kept = engine
        .snapshot()
        .threads
        .into_iter()
        .find(|thread| thread.id == "t")
        .and_then(|thread| thread.model);
    assert_eq!(
        kept.as_deref(),
        Some("sonnet"),
        "the current model went back"
    );
}

#[gpui_kit::test]
fn pointer_drag_selects_and_deletes_across_blocks_in_the_composer(cx: &mut TestAppContext) {
    let mut h = harness(cx, "drag-select");
    h.cx.simulate_input("first line");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second line");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("third line");
    redraw(&mut h);

    let view = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.bounds());
    let from = gpui_kit::point(view.left() + px(4.), view.top() + px(12.));
    let to = gpui_kit::point(view.right() - px(4.), view.bottom() - px(4.));
    h.cx.simulate_mouse_down(
        from,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    h.cx.simulate_mouse_move(
        to,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::default(),
    );
    h.cx.simulate_mouse_up(
        to,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    redraw(&mut h);

    let selected = h.composer.read_with(&h.cx, |composer, cx| {
        composer.editor.read(cx).selected_markdown(cx)
    });
    assert_eq!(
        selected.as_deref(),
        Some("first line\nsecond line\nthird line")
    );

    h.cx.simulate_keystrokes("backspace");
    redraw(&mut h);
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn wheel_scrolling_with_fractional_offsets_never_snaps_back_to_caret(cx: &mut TestAppContext) {
    let mut h = harness(cx, "wheel-fractional");
    for line in 0..30 {
        if line > 0 {
            h.cx.simulate_keystrokes("shift-enter");
        }
        h.cx.simulate_input("line with enough content to scroll smoothly");
        h.cx.run_until_parked();
    }
    redraw(&mut h);
    redraw(&mut h);

    let max_y = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.max_offset().y);
    assert!(
        max_y > px(100.),
        "expected scrollable content, got {max_y:?}"
    );

    for step in [
        px(-17.3),
        px(-53.7),
        px(-121.6),
        px(-0.5),
        px(-188.9),
        px(-42.1),
    ] {
        let target = step.clamp(-max_y, px(0.));
        h.composer.read_with(&h.cx, |composer, _| {
            composer
                .editor_scroll
                .set_offset(gpui_kit::point(px(0.), target))
        });
        redraw(&mut h);
        redraw(&mut h);
        let actual = h
            .composer
            .read_with(&h.cx, |composer, _| composer.editor_scroll.offset().y);
        assert_eq!(
            actual, target,
            "scroll offset snapped away from {target:?} to {actual:?}"
        );
    }
}

#[gpui_kit::test]
fn wheel_scrolling_over_a_code_block_scrolls_the_composer(cx: &mut TestAppContext) {
    let mut h = harness(cx, "wheel-code");
    let mut md = String::from("```rust\n");
    for i in 0..25 {
        md.push_str(&format!("let line_{i} = {i};\n"));
    }
    md.push_str("```\n\nafter");
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text(&md, window, cx);
        composer.focus(window, cx);
    });
    redraw(&mut h);
    redraw(&mut h);

    let (view, before) = h.composer.read_with(&h.cx, |composer, _| {
        (
            composer.editor_scroll.bounds(),
            composer.editor_scroll.offset().y,
        )
    });
    assert!(
        before < px(0.),
        "caret at bottom should start scrolled down"
    );

    h.cx.simulate_event(gpui_kit::ScrollEvent {
        position: view.center(),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(80.))),
        touch_phase: gpui_kit::TouchPhase::Moved,
        ..Default::default()
    });
    redraw(&mut h);
    redraw(&mut h);

    let after = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.offset().y);
    assert!(
        after > before,
        "wheel scroll over a code block should scroll the composer (before={before:?}, after={after:?})"
    );
}

#[gpui_kit::test]
fn drag_autoscroll_scrolls_and_clears_when_mouse_moves_without_button(cx: &mut TestAppContext) {
    let mut h = harness(cx, "drag-autoscroll");
    let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text(&lines.join("\n"), window, cx);
        composer.focus(window, cx);
    });
    redraw(&mut h);
    redraw(&mut h);

    let (view, before) = h.composer.read_with(&h.cx, |composer, _| {
        (
            composer.editor_scroll.bounds(),
            composer.editor_scroll.offset().y,
        )
    });
    assert!(before < px(0.));

    let start = gpui_kit::point(view.left() + px(24.), view.bottom() - px(24.));
    let above = gpui_kit::point(view.left() + px(24.), view.top() - px(40.));
    h.cx.simulate_mouse_down(
        start,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    redraw(&mut h);
    let origin = h.composer.read_with(&h.cx, |composer, cx| {
        composer.editor.read(cx).active_input().unwrap().clone()
    });
    h.cx.simulate_mouse_move(
        above,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::none(),
    );
    redraw(&mut h);
    let selected = origin.read_with(&h.cx, |input, _| input.selected_range());
    assert!(!selected.is_empty());
    let before_tick = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.offset().y);
    h.cx.background_executor
        .advance_clock(std::time::Duration::from_millis(80));
    redraw(&mut h);

    let after = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor_scroll.offset().y);
    assert!(
        after > before_tick,
        "dragging above viewport should auto-scroll up (before={before_tick:?}, after={after:?})"
    );
    assert_eq!(
        origin.read_with(&h.cx, |input, _| input.selected_range()),
        selected
    );

    // Moving without Left button pressed (e.g. MouseUp missed outside window) stops drag & auto-scroll.
    h.cx.simulate_mouse_move(above, None, gpui_kit::Modifiers::none());
    redraw(&mut h);
    let (dragging, scrolling) = h.composer.read_with(&h.cx, |composer, cx| {
        (
            composer.editor.read(cx).is_dragging(),
            composer.drag_scroll.is_some(),
        )
    });
    assert!(!dragging);
    assert!(!scrolling);
}

fn pasted_png(edge: u32) -> gpui_kit::ClipboardItem {
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(edge, edge))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    gpui_kit::ClipboardItem {
        entries: vec![gpui_kit::ClipboardEntry::Image(
            gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, png),
        )],
    }
}

/// Asks for two images of a comment and one of another.
fn image_request(thread_id: &str) -> ThreadItem {
    let image = |id: &str| hoshi_core::CommentImage {
        id: id.into(),
        url: format!("https://bitbucket.org/acme/shop/images/{id}.png"),
    };
    let comment = |author: &str, images: &[&str]| hoshi_core::ImageComment {
        author: Some(author.into()),
        at: Some("2026-11-09T12:00:00Z".into()),
        path: Some("src/login.css".into()),
        line: Some(18),
        text: "The button is cut off".into(),
        url: "https://bitbucket.org/acme/shop/pull-requests/12".into(),
        images: images.iter().map(|id| image(id)).collect(),
    };
    ThreadItem {
        id: "r1".into(),
        thread_id: thread_id.into(),
        created_at: "2026-11-09T12:00:00Z".into(),
        content: ItemContent::ImageRequest {
            number: 12,
            comments: vec![
                comment("Ana Lee", &["41-1", "41-2"]),
                comment("Bo Diaz", &["42-1"]),
            ],
            status: hoshi_core::RequestStatus::Pending,
            given: None,
        },
    }
}

#[gpui_kit::test]
fn pasted_images_go_to_the_slots_the_agent_asked_for(cx: &mut TestAppContext) {
    let mut h = harness(cx, "image-slots");
    let request = image_request("t");
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace
            .model
            .apply(&hoshi_core::Event::ItemAdded { item: request });
        cx.notify();
    });
    redraw(&mut h);
    let filled = |h: &Harness| {
        h.composer.read_with(&h.cx, |composer, _| {
            let mut ids = composer.pasted_image_ids("r1");
            ids.sort();
            ids
        })
    };
    let paste = |h: &mut Harness| {
        h.cx.write_to_clipboard(pasted_png(4));
        h.cx.simulate_keystrokes("secondary-v");
        redraw(h);
    };

    let link = h.cx.debug_bounds("image-comment-open-0").unwrap();
    assert!(link.size.width < px(200.), "{link:?}");

    let last = h.cx.debug_bounds("image-slot-42-1").unwrap();
    h.cx.simulate_click(last.center(), gpui_kit::Modifiers::none());
    redraw(&mut h);
    paste(&mut h);
    assert_eq!(filled(&h), ["42-1"]);
    paste(&mut h);
    assert_eq!(filled(&h), ["41-1", "42-1"]);
    paste(&mut h);
    paste(&mut h);
    assert_eq!(filled(&h), ["41-1", "41-2", "42-1"]);
    let attached = h
        .composer
        .read_with(&h.cx, |composer, _| composer.attachments.len());
    assert_eq!(attached, 0);

    assert!(h.cx.debug_bounds("image-request-text-waits").is_none());
    h.cx.simulate_input("wait");
    h.cx.simulate_keystrokes("enter");
    redraw(&mut h);
    assert!(h.cx.debug_bounds("image-request-text-waits").is_some());
    let refused = |h: &Harness| {
        h.composer
            .read_with(&h.cx, |composer, _| composer.error.is_some())
    };
    assert!(!refused(&h));
    let dropped = std::env::temp_dir().join(format!("hoshi-{}.pdf", uuid::Uuid::new_v4()));
    std::fs::write(&dropped, "%PDF").unwrap();
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.attach_paths(vec![dropped.clone()], window, cx)
    });
    redraw(&mut h);
    let _ = std::fs::remove_file(&dropped);
    assert!(refused(&h));
    h.composer.update(&mut h.cx, |composer, _| {
        assert!(composer.attachments.is_empty());
        composer.error = None;
    });
    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text("", window, cx)
    });
    redraw(&mut h);
    assert!(h.cx.debug_bounds("image-request-text-waits").is_none());

    let first = h.cx.debug_bounds("image-slot-41-1").unwrap();
    let remove = first.top_right() + gpui_kit::point(px(-14.), px(14.));
    h.cx.simulate_click(remove, gpui_kit::Modifiers::none());
    redraw(&mut h);
    assert_eq!(filled(&h), ["41-2", "42-1"]);
    h.cx.simulate_keystrokes("enter");
    assert!(refused(&h), "the engine never opened this request");
    redraw(&mut h);

    h.workspace.update(&mut h.cx, |workspace, cx| {
        let mut item = workspace.model.pending_request("r1").unwrap().clone();
        if let ItemContent::ImageRequest { status, .. } = &mut item.content {
            *status = hoshi_core::RequestStatus::Cancelled;
        }
        workspace
            .model
            .apply(&hoshi_core::Event::ItemAdded { item });
        cx.notify();
    });
    redraw(&mut h);
    assert!(filled(&h).is_empty());
    paste(&mut h);
    let attached = h
        .composer
        .read_with(&h.cx, |composer, _| composer.attachments.len());
    assert_eq!(attached, 1);
}

#[gpui_kit::test]
fn a_delegated_tasks_images_go_where_they_are_dropped(cx: &mut TestAppContext) {
    let mut h = harness(cx, "image-drop");
    let engine = h
        .workspace
        .read_with(&h.cx, |workspace, _| workspace.engine.clone());
    engine
        .dispatch(Command::ThreadCreate {
            thread_id: "c".into(),
            project_id: Some("p".into()),
            title: "Fix CI".into(),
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
    h.cx.run_until_parked();
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.model.apply(&Event::ThreadDelegated {
            thread_id: "c".into(),
            parent_thread_id: "t".into(),
            shares_worktree: false,
        });
        workspace.model.apply(&Event::ItemAdded {
            item: image_request("c"),
        });
        cx.notify();
    });
    redraw(&mut h);
    let shot = std::env::temp_dir().join(format!("hoshi-{}.png", uuid::Uuid::new_v4()));
    image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4))
        .save(&shot)
        .unwrap();
    let state = |h: &Harness| {
        h.composer.read_with(&h.cx, |composer, _| {
            let mut ids = composer.pasted_image_ids("r1");
            ids.sort();
            (ids, composer.attachments.len())
        })
    };

    let position = h.cx.debug_bounds("image-slot-42-1").unwrap().center();
    h.cx.simulate_event(gpui_kit::FileDropEvent::Entered {
        position,
        paths: gpui_kit::ExternalPaths(vec![shot.clone()].into()),
    });
    h.cx.simulate_event(gpui_kit::FileDropEvent::Submit { position });
    redraw(&mut h);
    assert_eq!(state(&h), (vec!["42-1".to_owned()], 0));

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.attach_paths(vec![shot.clone(); 3], window, cx)
    });
    redraw(&mut h);
    let _ = std::fs::remove_file(&shot);
    let (filled, attached) = state(&h);
    assert_eq!(filled, ["41-1", "41-2", "42-1"]);
    assert_eq!(attached, 1, "the one without a slot goes to the message");
}

fn offer(h: &mut Harness, text: &str) {
    let (thread_id, text) = (h.thread_id.clone(), text.to_owned());
    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.prompt_suggestions.insert(thread_id, text.into());
        cx.notify();
    });
    h.cx.run_until_parked();
}

#[gpui_kit::test]
fn tab_right_or_a_click_writes_the_offered_prompt_without_sending_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-accept");
    offer(&mut h, "now add tests");

    for key in ["tab", "right"] {
        assert!(shows(&mut h, "offered-prompt"));
        h.cx.simulate_keystrokes(key);
        h.cx.run_until_parked();
        assert_eq!(value(&mut h), "now add tests", "{key}");
        assert!(!shows(&mut h, "offered-prompt"));

        h.composer.update_in(&mut h.cx, |composer, window, cx| {
            composer.set_text("", window, cx)
        });
        h.cx.run_until_parked();
    }

    let accept = h.cx.debug_bounds("offered-prompt-accept").unwrap();
    h.cx.simulate_click(accept.center(), gpui_kit::Modifiers::none());
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "now add tests");
    h.cx.simulate_input("!");
    assert_eq!(value(&mut h), "now add tests!", "the caret goes to its end");
    assert!(user_messages(&mut h).is_empty());
}

#[gpui_kit::test]
fn typing_hides_the_offered_prompt_and_escape_drops_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-escape");
    offer(&mut h, "now add tests");

    h.cx.simulate_input("n");
    h.cx.run_until_parked();
    assert!(!shows(&mut h, "offered-prompt"));
    h.cx.simulate_keystrokes("tab");
    assert_eq!(value(&mut h), "n");

    h.composer.update_in(&mut h.cx, |composer, window, cx| {
        composer.set_text("", window, cx);
        composer.focus(window, cx);
    });
    h.cx.run_until_parked();
    assert!(shows(&mut h, "offered-prompt"));
    h.cx.simulate_keystrokes("escape");
    h.cx.run_until_parked();
    assert!(!shows(&mut h, "offered-prompt"));
    h.cx.simulate_keystrokes("tab");
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn an_offered_prompt_gives_way_to_a_pending_question(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-question");
    offer(&mut h, "now add tests");
    ask(
        &mut h,
        "q",
        ItemContent::Questions {
            questions: vec![question(&["Yes", "No"])],
            status: RequestStatus::Pending,
            answers: None,
            answer_attachments: Vec::new(),
        },
    );
    h.cx.run_until_parked();
    assert!(!shows(&mut h, "offered-prompt"));
}

#[gpui_kit::test]
fn a_long_offered_prompt_wraps_and_the_composer_grows_with_it(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-long");
    let height = |h: &mut Harness| {
        h.composer
            .read_with(&h.cx, |composer, _| composer.editor_scroll.bounds())
            .size
            .height
    };
    let empty = height(&mut h);
    offer(&mut h, "now add tests");
    redraw(&mut h);
    assert_eq!(height(&mut h), empty);

    offer(&mut h, &"now add tests for the empty cart ".repeat(5));
    redraw(&mut h);
    assert!(height(&mut h) > empty);
    assert!(!h.composer.read_with(&h.cx, |composer, _| composer.tall));

    h.cx.simulate_keystrokes("escape");
    redraw(&mut h);
    assert_eq!(height(&mut h), empty);
}

#[gpui_kit::test]
fn an_offered_prompt_takes_the_editors_line_at_another_interface_size(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-size");
    let height = |h: &mut Harness| {
        redraw(h);
        h.composer
            .read_with(&h.cx, |composer, _| composer.editor_scroll.bounds())
            .size
            .height
    };
    let normal = height(&mut h);
    h.cx.update(|_, cx| {
        hoshi_ui::theme::set_fonts(
            hoshi_ui::theme::Fonts {
                size: px(20.),
                ..Default::default()
            },
            cx,
        )
    });
    let empty = height(&mut h);
    assert!(empty > normal);

    let line = px(20. * 1.25);
    offer(&mut h, &"now add tests for the empty cart ".repeat(5));
    let lines = (height(&mut h) - empty) / line;
    assert!(lines >= 1. && lines.fract() == 0., "{lines} lines more");
}

#[gpui_kit::test]
fn an_offered_prompt_goes_as_soon_as_the_setting_is_off(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-off");
    offer(&mut h, "now add tests");
    assert!(shows(&mut h, "offered-prompt"));

    h.workspace.update(&mut h.cx, |workspace, cx| {
        workspace.settings.general.suggest_next_prompt = false;
        cx.notify();
    });
    h.cx.run_until_parked();

    assert!(!shows(&mut h, "offered-prompt"));
    h.cx.simulate_keystrokes("tab");
    assert_eq!(value(&mut h), "");
}

fn chip_labels(h: &Harness) -> Vec<String> {
    let editor = h
        .composer
        .read_with(&h.cx, |composer, _| composer.editor().clone());
    editor.read_with(&h.cx, |editor, cx| {
        editor
            .tokens(cx)
            .iter()
            .map(|span| span.token().label().to_string())
            .collect()
    })
}

#[gpui_kit::test]
fn models_an_offered_prompt_names_show_and_are_written_as_chips(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-models");
    h.workspace.update(&mut h.cx, |workspace, _| {
        workspace.models = vec![catalog("codex", &[("maia-1", "Maia 1")])];
    });
    let text = "ask model:codex/maia-1 high, then (model:antigravity/unlisted).";
    offer(&mut h, text);
    redraw(&mut h);
    assert!(shows(&mut h, "offered-model:codex/maia-1"));
    assert!(shows(&mut h, "offered-model:antigravity/unlisted"));

    h.cx.simulate_keystrokes("tab");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), text, "the agent still reads the whole id");
    assert_eq!(chip_labels(&h), ["Maia 1", "unlisted"]);
    h.cx.simulate_input("!");
    assert_eq!(value(&mut h), format!("{text}!"));
}

#[gpui_kit::test]
fn the_offered_prompts_key_never_wraps_alone(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-key");
    let mut wrapped = false;
    for length in 1..120 {
        let text = format!("{} model:codex/maia-1", "a ".repeat(length).trim());
        offer(&mut h, &text);
        redraw(&mut h);
        let word = h.cx.debug_bounds("offered-model:codex/maia-1").unwrap();
        let key = h.cx.debug_bounds("offered-prompt-accept").unwrap();
        assert!(key.left() >= word.right(), "{length}");
        assert!(
            (key.center().y - word.center().y).abs() < px(4.),
            "{length}"
        );
        let first = h.cx.debug_bounds("offered-prompt").unwrap();
        wrapped |= word.top() > first.top() + px(20.);
    }
    assert!(wrapped, "some length takes the word to a second line");
}

#[gpui_kit::test]
fn an_offered_prompt_draws_nested_models_once_and_leaves_inline_code_alone(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx, "offered-nested");
    let text = "ask model:codex/a(model:codex/b) about `use model:codex/c`";
    offer(&mut h, text);
    redraw(&mut h);
    assert!(shows(&mut h, "offered-model:codex/a(model:codex/b)"));
    assert!(!shows(&mut h, "offered-model:codex/c"));

    h.cx.simulate_keystrokes("tab");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), text);
    assert_eq!(chip_labels(&h), ["a(model:codex/b)"]);
}

#[gpui_kit::test]
fn a_sent_prompt_keeps_its_models_whole_and_up_recalls_their_chips(cx: &mut TestAppContext) {
    let mut h = harness(cx, "recall-models");
    let text = "ask model:codex/maia-1 high";
    offer(&mut h, text);
    h.cx.simulate_keystrokes("tab");
    h.cx.simulate_keystrokes("enter");
    h.cx.run_until_parked();
    assert_eq!(user_messages(&mut h), [text]);
    assert_eq!(value(&mut h), "");

    h.cx.simulate_keystrokes("up");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), text);
    assert_eq!(chip_labels(&h), ["maia-1"]);
    h.cx.simulate_keystrokes("down");
    h.cx.run_until_parked();
    assert_eq!(value(&mut h), "");
}

#[gpui_kit::test]
fn a_long_word_before_an_offered_model_wraps_inside_the_composer(cx: &mut TestAppContext) {
    let mut h = harness(cx, "offered-long-word");
    offer(&mut h, &format!("{},model:codex/maia-1", "a".repeat(240)));
    redraw(&mut h);
    let line = h.cx.debug_bounds("offered-prompt").unwrap();
    let model = h.cx.debug_bounds("offered-model:codex/maia-1").unwrap();
    let key = h.cx.debug_bounds("offered-prompt-accept").unwrap();
    assert!(model.right() <= key.left());
    assert!(key.right() <= line.right());
}
