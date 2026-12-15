use super::{BlockKind, RichEditor, RichEditorEvent};
use gpui_kit::{
    AppContext as _, Bounds, Entity, Point, TestAppContext, VisualTestContext, WindowBounds,
    WindowOptions, px, size,
};
use std::cell::RefCell;
use std::rc::Rc;

struct Harness {
    cx: VisualTestContext,
    editor: Entity<RichEditor>,
    submitted: Rc<RefCell<usize>>,
}

fn harness(cx: &mut TestAppContext) -> Harness {
    harness_with_width(cx, px(600.))
}

fn harness_with_width(cx: &mut TestAppContext, width: gpui_kit::Pixels) -> Harness {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::apply(gpui_kit::component::theme::ThemeMode::Dark, cx);
    });
    let submitted = Rc::new(RefCell::new(0));
    let (window, editor) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(width, px(400.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| RichEditor::new(window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    let counter = submitted.clone();
    cx.update(|_, cx| {
        cx.subscribe(&editor, move |_, event: &RichEditorEvent, _| {
            if *event == RichEditorEvent::Submit {
                *counter.borrow_mut() += 1;
            }
        })
        .detach();
    });
    let keys = editor.downgrade();
    cx.update(|_, cx| {
        cx.intercept_keystrokes(move |event, window, cx| {
            let handled = keys
                .update(cx, |editor, cx| {
                    editor.handle_key(&event.keystroke, window, cx)
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        })
        .detach();
    });
    editor.update_in(&mut cx, |editor, window, cx| editor.focus(window, cx));
    cx.run_until_parked();
    Harness {
        cx,
        editor,
        submitted,
    }
}

fn markdown(h: &mut Harness) -> String {
    h.editor.read_with(&h.cx, |editor, cx| editor.markdown(cx))
}

fn kinds(h: &mut Harness) -> Vec<BlockKind> {
    h.editor.read_with(&h.cx, |editor, cx| {
        editor
            .blocks(cx)
            .into_iter()
            .map(|block| block.kind)
            .collect()
    })
}

#[gpui_kit::test]
fn markdown_typed_at_the_start_turns_into_blocks(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("> quoted");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("again");
    h.cx.simulate_keystrokes("shift-enter shift-enter");
    h.cx.simulate_input("- item");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("next");
    h.cx.run_until_parked();

    assert_eq!(markdown(&mut h), "> quoted\n> again\n\n- item\n- next");
    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Quote,
            BlockKind::Quote,
            BlockKind::Bullet,
            BlockKind::Bullet
        ]
    );
}

#[gpui_kit::test]
fn a_fence_opens_a_code_block_where_enter_breaks_lines(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("```tsx");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("const a = 1");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("a");
    h.cx.run_until_parked();

    assert_eq!(*h.submitted.borrow(), 0);
    assert_eq!(markdown(&mut h), "```tsx\nconst a = 1\na\n```");

    h.cx.simulate_keystrokes("ctrl-enter");
    assert_eq!(*h.submitted.borrow(), 1);
}

#[gpui_kit::test]
fn down_and_right_leave_a_code_block_for_a_line_below(cx: &mut TestAppContext) {
    for key in ["down", "right"] {
        let mut h = harness(cx);
        h.cx.simulate_input("```tsx");
        h.cx.simulate_keystrokes("enter");
        h.cx.simulate_input("const a = 1");
        h.cx.simulate_keystrokes("enter");
        h.cx.simulate_input("a");
        h.cx.run_until_parked();
        h.cx.simulate_keystrokes(key);
        h.cx.simulate_input("after");
        h.cx.run_until_parked();

        assert_eq!(
            markdown(&mut h),
            "```tsx\nconst a = 1\na\n```\n\nafter",
            "{key}"
        );
    }
}

#[gpui_kit::test]
fn a_code_block_set_last_opens_a_line_below_on_down(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown(
            "```tsx
const a = 1
```",
            window,
            cx,
        );
        editor.focus(window, cx);
    });
    h.cx.run_until_parked();
    h.cx.simulate_keystrokes("ctrl-end down");
    h.cx.simulate_input("after");
    h.cx.run_until_parked();

    assert_eq!(
        markdown(&mut h),
        "```tsx
const a = 1
```

after"
    );
}

#[gpui_kit::test]
fn enter_submits_and_backspace_at_the_start_joins_blocks(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second");
    assert_eq!(markdown(&mut h), "first\nsecond");

    h.cx.simulate_keystrokes("home backspace");
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "firstsecond");

    h.cx.simulate_keystrokes("enter");
    assert_eq!(*h.submitted.borrow(), 1);
}

#[gpui_kit::test]
fn backspace_at_the_start_of_a_list_item_makes_it_a_paragraph(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("1. step");
    h.cx.simulate_keystrokes("home backspace");
    h.cx.run_until_parked();
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
    assert_eq!(markdown(&mut h), "step");
}

#[gpui_kit::test]
fn markdown_set_from_outside_reads_back_the_same(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let text = "hello **bold** *it* `code` ~~gone~~\n\n> quote\n\n```rust\nfn main() {}\n```\n\n1. a\n2. b";
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown(text, window, cx)
    });
    assert_eq!(markdown(&mut h), text);
    let snapshot = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("", window, cx);
        editor.restore(snapshot, window, cx);
    });
    assert_eq!(markdown(&mut h), text);
}

#[gpui_kit::test]
fn enter_in_the_language_search_picks_the_first_match(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("```tsx");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("let a = 1;");
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        let id = editor.blocks[0].id;
        editor.open_language_picker(Some(id), window, cx);
        editor
            .language_search
            .update(cx, |search, cx| search.set_value("rus", window, cx));
        editor.pick_first_language(window, cx);
    });
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "```rust\nlet a = 1;\n```");
    assert_eq!(*h.submitted.borrow(), 0);
}

#[gpui_kit::test]
fn select_all_spans_every_block_and_clears_them_at_once(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("> quoted");
    h.cx.simulate_keystrokes(&format!("{} backspace", primary("a")));
    h.cx.run_until_parked();
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
    assert_eq!(markdown(&mut h), "");

    h.cx.simulate_input("one");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("two");
    h.cx.simulate_keystrokes(&format!("{} x", primary("a")));
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "x");

    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("y");
    h.cx.simulate_keystrokes(&format!("{} right z", primary("a")));
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "x\nyz");
}

#[gpui_kit::test]
fn a_snapshot_brings_back_blocks_and_chips(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let blocks = vec![
        super::BlockSnapshot {
            kind: BlockKind::Heading(2),
            text: "Plan".into(),
            chips: Vec::new(),
        },
        super::BlockSnapshot {
            kind: BlockKind::Paragraph,
            text: "see [image:3] and #12".into(),
            chips: vec![
                super::ChipData {
                    range: 4..13,
                    id: "attachment:3".into(),
                    text: "[image:3]".into(),
                    label: "Image".into(),
                },
                super::ChipData {
                    range: 18..21,
                    id: "pr:12".into(),
                    text: "#99".into(),
                    label: "#99".into(),
                },
            ],
        },
    ];
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(blocks.clone(), window, cx)
    });
    h.cx.run_until_parked();
    let back = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(back[0], blocks[0]);
    assert_eq!(back[1].text, "see [image:3] and #12");
    assert_eq!(
        back[1].chips,
        vec![blocks[1].chips[0].clone()],
        "a chip whose text no longer matches stays plain text"
    );
}

fn primary(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-{key}")
    }
}

#[gpui_kit::test]
fn mark_shortcuts_wrap_and_unwrap_the_selection_keeping_chips(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let chip = super::ChipData {
        range: 4..13,
        id: "attachment:3".into(),
        text: "[image:3]".into(),
        label: "Image".into(),
    };
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![super::BlockSnapshot {
                kind: BlockKind::Paragraph,
                text: "fix [image:3] now".into(),
                chips: vec![chip.clone()],
            }],
            window,
            cx,
        );
        editor.focus(window, cx);
    });
    h.cx.simulate_keystrokes(&primary("a"));
    h.cx.simulate_keystrokes(&primary("b"));
    h.cx.run_until_parked();
    let wrapped = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(wrapped[0].text, "**fix [image:3] now**");
    assert_eq!(wrapped[0].chips[0].range, 6..15);

    h.cx.simulate_keystrokes(&primary("b"));
    h.cx.run_until_parked();
    let back = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(back[0].text, "fix [image:3] now");
    assert_eq!(back[0].chips, vec![chip]);

    h.cx.simulate_keystrokes("end space");
    h.cx.simulate_keystrokes(&primary("i"));
    h.cx.simulate_input("soon");
    h.cx.simulate_keystrokes(&primary("shift-s"));
    h.cx.simulate_input("x");
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "fix [image:3] now *soon~~x~~*");
}

#[gpui_kit::test]
fn code_blocks_are_code_editors_that_keep_their_text_across_kinds(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("```rust");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("fn main() {}");
    h.cx.run_until_parked();
    let language = |h: &mut Harness| {
        h.editor
            .read_with(&h.cx, |editor, cx| match &editor.blocks[0].input {
                super::BlockInput::Code(state) => Some(state.read(cx).language_name().to_string()),
                super::BlockInput::Text(_) => None,
            })
    };
    assert_eq!(language(&mut h), Some("rust".into()));
    let rows = |h: &mut Harness| {
        h.editor
            .read_with(&h.cx, |editor, cx| editor.blocks[0].input.rows(cx))
    };
    assert_eq!(rows(&mut h), 1);
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("// done");
    h.cx.run_until_parked();
    assert_eq!(rows(&mut h), 2);
    h.cx.simulate_keystrokes(
        "backspace backspace backspace backspace backspace backspace backspace backspace",
    );
    h.cx.run_until_parked();
    assert_eq!(rows(&mut h), 1);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.active_input().is_none())
    );

    h.cx.simulate_keystrokes(&primary("b"));
    h.cx.run_until_parked();
    assert_eq!(markdown(&mut h), "```rust\nfn main() {}\n```");

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        let id = editor.blocks[0].id;
        editor.set_language(id, "ts".into(), window, cx);
    });
    h.cx.run_until_parked();
    assert_eq!(language(&mut h), Some("ts".into()));
    assert_eq!(markdown(&mut h), "```ts\nfn main() {}\n```");

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.clear_all(window, cx);
    });
    h.cx.run_until_parked();
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.active_input().is_some())
    );
    h.cx.simulate_input("again");
    assert_eq!(markdown(&mut h), "again");
}

#[gpui_kit::test]
fn a_one_line_code_block_is_one_line_tall(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("```rust\nlet a = 1;\n```\n\nafter", window, cx);
        editor.focus_block(0, super::Caret::End, window, cx);
    });
    h.cx.run_until_parked();
    let code_top = h.editor.read_with(&h.cx, |editor, cx| {
        editor.blocks[0]
            .input
            .caret_geometry(cx)
            .map(|(_, _, bounds)| bounds.top())
    });
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.focus_block(1, super::Caret::End, window, cx);
    });
    h.cx.run_until_parked();
    let (after_top, line_height) = h
        .editor
        .read_with(&h.cx, |editor, cx| {
            editor.blocks[1]
                .input
                .caret_geometry(cx)
                .map(|(_, line_height, bounds)| (bounds.top(), line_height))
        })
        .unwrap();
    let gap = after_top - code_top.unwrap();
    assert!(gap > line_height, "{gap:?}");
    assert!(gap < line_height * 2., "{gap:?} against {line_height:?}");
}

#[gpui_kit::test]
fn a_mark_shows_its_markers_only_while_the_caret_is_near(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let draw = |h: &mut Harness| {
        h.cx.update(|window, cx| window.draw(cx).clear(cx));
        h.cx.run_until_parked();
    };
    let state = |h: &mut Harness| {
        h.editor.read_with(&h.cx, |editor, cx| {
            let input = editor.active_input().unwrap().read(cx);
            let folded: Vec<String> = input
                .tokens()
                .iter()
                .map(|span| span.token().label().to_string())
                .collect();
            (input.decorations().len(), folded)
        })
    };
    h.cx.simulate_input("make it **bold**");
    draw(&mut h);
    assert_eq!(state(&mut h), (3, Vec::new()), "the caret touches the mark");

    h.cx.simulate_input(" now");
    draw(&mut h);
    assert_eq!(
        state(&mut h),
        (0, vec!["bold".to_owned()]),
        "the caret left it"
    );
    assert_eq!(markdown(&mut h), "make it **bold** now");
    let chips = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.tokens(cx).len());
    assert_eq!(chips, 0, "a folded mark is not a chip");

    h.cx.simulate_keystrokes("left left left left");
    draw(&mut h);
    assert_eq!(state(&mut h), (3, Vec::new()), "back next to it");
}

#[gpui_kit::test]
fn undoing_a_change_inside_a_folded_mark_brings_back_the_text(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let draw = |h: &mut Harness| {
        h.cx.update(|window, cx| window.draw(cx).clear(cx));
        h.cx.run_until_parked();
    };
    let folded = |h: &mut Harness| {
        h.editor.read_with(&h.cx, |editor, cx| {
            let input = editor.active_input().unwrap().read(cx);
            input
                .tokens()
                .iter()
                .map(|span| span.token().label().to_string())
                .collect::<Vec<_>>()
        })
    };
    h.cx.simulate_input("x **a** y");
    draw(&mut h);
    assert_eq!(folded(&mut h), ["a"]);

    h.cx.simulate_keystrokes("left left");
    draw(&mut h);
    h.cx.simulate_keystrokes("left left");
    h.cx.simulate_input("b");
    h.cx.simulate_keystrokes("end");
    draw(&mut h);
    assert_eq!(
        folded(&mut h),
        ["ab"],
        "the caret left the mark it typed in"
    );

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "x **a** y");
    assert!(
        folded(&mut h).is_empty(),
        "the caret is back inside the mark"
    );
}

#[gpui_kit::test]
fn a_long_folded_mark_folds_word_by_word_so_it_can_wrap(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("start ~~one two  three~~ end", window, cx);
        editor.focus_block(0, super::Caret::End, window, cx);
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();
    let (pieces, gaps) = h.editor.read_with(&h.cx, |editor, cx| {
        let input = editor.active_input().unwrap().read(cx);
        let pieces: Vec<(String, String)> = input
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.token().text().to_string(),
                    span.token().label().to_string(),
                )
            })
            .collect();
        let gaps: Vec<_> = input
            .decorations()
            .iter()
            .map(|decoration| decoration.range.clone())
            .collect();
        (pieces, gaps)
    });
    let piece = |text: &str, label: &str| (text.to_owned(), label.to_owned());
    assert_eq!(
        pieces,
        [
            piece("~~one", "one"),
            piece("two", "two"),
            piece("three~~", "three")
        ]
    );
    assert_eq!(
        gaps,
        [11..12, 15..17],
        "the spaces between keep the mark's style"
    );
    assert_eq!(markdown(&mut h), "start ~~one two  three~~ end");
}

/// Soft wrap measures a bold mark the caret is in, whose text is drawn bold, with bold glyphs,
/// also beside a folded mark.
#[cfg(target_os = "windows")]
#[test]
fn a_bold_mark_under_the_caret_wraps_as_drawn() {
    let platform = gpui_kit::platform::current_platform(false);
    let mut cx = TestAppContext::build_with_text_system(
        gpui_kit::TestDispatcher::new(0),
        None,
        platform.text_system(),
    );
    let mut h = harness(&mut cx);
    h.cx.update(|_, cx| {
        let fonts = crate::theme::Fonts {
            composer: Some(("Arial".into(), px(14.))),
            ..Default::default()
        };
        crate::theme::set_fonts(fonts, cx);
    });
    for (prefix, words) in ["", "*x* "]
        .into_iter()
        .flat_map(|prefix| (1..60).map(move |words| (prefix, words)))
    {
        let text = vec!["wide"; words].join(" ");
        h.editor.update_in(&mut h.cx, |editor, window, cx| {
            editor.set_markdown(&format!("{prefix}**{text}**"), window, cx);
            editor.focus_block(0, super::Caret::End, window, cx);
        });
        h.cx.update(|window, cx| window.draw(cx).clear(cx));
        h.cx.run_until_parked();
        let (caret, bounds, decorations) = h.editor.read_with(&h.cx, |editor, cx| {
            let input = editor.active_input().unwrap().read(cx);
            let (caret, _, bounds) = editor.blocks[0].input.caret_geometry(cx).unwrap();
            (caret, bounds, input.decorations().len())
        });
        assert_eq!(decorations, 3, "the caret keeps the mark open");
        assert!(
            caret.left() <= bounds.right(),
            "{prefix:?} and {words} words: the caret at {caret:?} is past {bounds:?}"
        );
    }
}

#[gpui_kit::test]
fn relabel_tokens_updates_across_blocks_and_clears_pending_on_reset(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;

    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: super::BlockKind::Paragraph,
                    text: "**bold** [image:1]".into(),
                    chips: vec![super::ChipData {
                        range: 9..18,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "image.bmp".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: super::BlockKind::Paragraph,
                    text: "second [image:1]".into(),
                    chips: vec![super::ChipData {
                        range: 7..16,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "image.bmp".into(),
                    }],
                },
            ],
            window,
            cx,
        );
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        let second = editor.blocks[1].input.as_text().unwrap().clone();
        second.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "sh", None, window, cx);
        });
        editor.relabel_tokens("attachment:1", "image.png", cx);
    });

    let labels = |h: &mut Harness| {
        h.editor.read_with(&h.cx, |editor, cx| {
            editor
                .tokens(cx)
                .into_iter()
                .filter(|span| span.token().id().as_ref() == "attachment:1")
                .map(|span| span.token().label().to_string())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(labels(&mut h), ["image.png", "image.bmp"]);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.clear_all(window, cx);
        assert!(editor.pending_relabels.is_empty());
    });
}

#[gpui_kit::test]
fn relabel_tokens_defers_before_validating_temporary_ime_boundaries(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;

    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![super::BlockSnapshot {
                kind: super::BlockKind::Paragraph,
                text: "[image:1]".into(),
                chips: vec![super::ChipData {
                    range: 0..9,
                    id: "attachment:1".into(),
                    text: "[image:1]".into(),
                    label: "image.bmp".into(),
                }],
            }],
            window,
            cx,
        );
        let input = editor.blocks[0].input.as_text().unwrap().clone();
        input.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "\u{0301}", None, window, cx);
        });
        editor.relabel_tokens("attachment:1", "image.png", cx);
        assert!(editor.pending_relabels.contains_key("attachment:1"));
    });

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        let input = editor.blocks[0].input.as_text().unwrap().clone();
        input.update(cx, |input, cx| {
            input.replace_text_in_range(None, "x", window, cx);
        });
    });
    h.cx.run_until_parked();

    let tokens = h.editor.read_with(&h.cx, |editor, cx| {
        editor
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
        [(0..9, "attachment:1".to_owned(), "image.png".to_owned())]
    );
}

fn code_editor_state(h: &Harness, index: usize) -> Entity<gpui_kit::component::input::EditorState> {
    h.editor
        .read_with(&h.cx, |editor, _| match &editor.blocks[index].input {
            super::BlockInput::Code(state) => state.clone(),
            super::BlockInput::Text(_) => panic!("expected code block at index {index}"),
        })
}

#[gpui_kit::test]
fn code_blocks_have_no_dead_scroll_space_below_their_last_line(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let lines = (0..10)
        .map(|i| format!("val item{i}: Int? = null,"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!("before\n\n```kotlin\n{lines}\n```\n\nafter");
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown(&text, window, cx);
        editor.focus_block(1, super::Caret::End, window, cx);
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();

    let code = code_editor_state(&h, 1);
    assert_eq!(
        code.read_with(&h.cx, |state, _| state.scroll_offset().y),
        px(0.)
    );

    code.update(&mut h.cx, |state, cx| {
        state.set_scroll_offset(gpui_kit::point(px(0.), px(-200.)), cx);
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();

    assert_eq!(
        code.read_with(&h.cx, |state, _| state.scroll_offset().y),
        px(0.),
        "code block should not scroll into empty space below its last line"
    );
}

#[gpui_kit::test]
fn wrapped_code_blocks_grow_to_fit_without_internal_scroll(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    let long_line = format!("let value = \"{}\";", "a".repeat(200));
    let text = format!("```rust\n{long_line}\n```");
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown(&text, window, cx);
        editor.focus_block(0, super::Caret::End, window, cx);
    });
    h.cx.run_until_parked();

    let code = code_editor_state(&h, 0);
    let rows = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.blocks[0].input.rows(cx));
    assert!(rows > 1, "expected long line to wrap, got {rows} row(s)");

    code.update(&mut h.cx, |state, cx| {
        state.set_scroll_offset(gpui_kit::point(px(0.), px(-200.)), cx);
    });
    h.cx.run_until_parked();

    let (offset_y, height, line_height) = code.read_with(&h.cx, |state, _| {
        (
            state.scroll_offset().y,
            state.input_bounds().size.height,
            state.line_height().unwrap(),
        )
    });
    assert!(
        height >= line_height * rows as f32,
        "code block height {height:?} should fit {rows} rows of {line_height:?}"
    );
    assert_eq!(offset_y, px(0.));
}

#[gpui_kit::test]
fn pasted_code_with_custom_composer_font_has_no_dead_scroll_space(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.update(|_, cx| {
        crate::theme::set_fonts(
            crate::theme::Fonts {
                composer: Some((crate::theme::SANS.into(), px(18.))),
                ..Default::default()
            },
            cx,
        );
    });
    h.cx.simulate_input("```kotlin");
    h.cx.simulate_keystrokes("enter");
    let pasted = (0..10)
        .map(|i| format!("val item{i}: Int? = null,"))
        .collect::<Vec<_>>()
        .join("\n");
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.insert_text(&pasted, window, cx);
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();

    let code = code_editor_state(&h, 0);
    code.update(&mut h.cx, |state, cx| {
        state.set_scroll_offset(gpui_kit::point(px(0.), px(-200.)), cx);
    });
    h.cx.update(|window, cx| window.draw(cx).clear(cx));
    h.cx.run_until_parked();

    let (offset_y, height, line_height) = code.read_with(&h.cx, |state, _| {
        (
            state.scroll_offset().y,
            state.input_bounds().size.height,
            state.line_height().unwrap(),
        )
    });
    assert!(
        line_height > px(20.),
        "line height should scale with custom composer font: {line_height:?}"
    );
    assert_eq!(height, line_height * 10.);
    assert_eq!(offset_y, px(0.));
}

#[gpui_kit::test]
fn wheel_scrolling_over_a_code_block_scrolls_the_outer_container(cx: &mut TestAppContext) {
    use gpui_kit::{
        Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollDelta,
        ScrollEvent, ScrollHandle, StatefulInteractiveElement as _, Styled as _, TouchPhase,
        Window, div, point,
    };

    struct ScrolledEditor {
        editor: Entity<RichEditor>,
        scroll: ScrollHandle,
    }

    impl Render for ScrolledEditor {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("outer-scroll")
                .w_full()
                .max_h(px(160.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(self.editor.clone())
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::apply(gpui_kit::component::theme::ThemeMode::Dark, cx);
    });
    let (window, wrapper) = cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(600.), px(400.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            let editor = cx.new(|cx| RichEditor::new(window, cx));
            cx.new(|_| ScrolledEditor {
                editor,
                scroll: ScrollHandle::new(),
            })
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window, cx);
    let lines = (0..12)
        .map(|i| format!("val item{i}: Int? = null,"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!("before\n\n```kotlin\n{lines}\n```\n\nafter");
    let editor = wrapper.read_with(&cx, |view, _| view.editor.clone());
    editor.update_in(&mut cx, |editor, window, cx| {
        editor.set_markdown(&text, window, cx);
        editor.focus_block(1, super::Caret::Start, window, cx);
    });
    cx.run_until_parked();

    let (code, center) = editor.read_with(&cx, |editor, cx| match &editor.blocks[1].input {
        super::BlockInput::Code(state) => (state.clone(), state.read(cx).input_bounds().center()),
        super::BlockInput::Text(_) => panic!("expected code block"),
    });
    let target = point(center.x, px(80.));
    cx.simulate_event(ScrollEvent {
        position: target,
        delta: ScrollDelta::Pixels(point(px(0.), px(-60.))),
        touch_phase: TouchPhase::Moved,
        ..Default::default()
    });
    cx.run_until_parked();

    assert_eq!(
        code.read_with(&cx, |state, _| state.scroll_offset().y),
        px(0.),
        "code block should not capture vertical wheel scroll"
    );
    let outer_y = wrapper.read_with(&cx, |view, _| view.scroll.offset().y);
    assert!(
        outer_y < px(0.),
        "outer scroll container should scroll instead of the code block, got {outer_y:?}"
    );
}

#[test]
fn code_block_height_rounds_up_to_physical_pixels_at_fractional_scales() {
    let round_half_toward_zero = |value: f32| {
        let floor = value.floor();
        if value - floor <= 0.5 {
            floor
        } else {
            value.ceil()
        }
    };
    for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0] {
        for line_height in 12..=32 {
            let line_height = px(line_height as f32);
            for rows in 1..=50 {
                let height = super::code_block_height(rows, line_height, scale);
                let snapped_physical = round_half_toward_zero(f32::from(height) * scale);
                let snapped_logical = px(snapped_physical / scale);
                let content = line_height * rows as f32;
                assert!(
                    snapped_logical >= content,
                    "scale={scale}, line_height={line_height:?}, rows={rows}: snapped {snapped_logical:?} < {content:?}"
                );
            }
        }
    }
    assert_eq!(super::code_block_height(3, px(26.), 1.25), px(78.4));
}

fn draw(h: &mut Harness) {
    h.cx.run_until_parked();
    for _ in 0..2 {
        h.cx.update(|window, cx| window.draw(cx).clear(cx));
        h.cx.run_until_parked();
    }
}

fn block_bounds(h: &mut Harness, index: usize) -> Bounds<gpui_kit::Pixels> {
    h.editor.read_with(&h.cx, |editor, cx| {
        editor.blocks[index].input.input_bounds(cx)
    })
}

fn drag(h: &mut Harness, from: Point<gpui_kit::Pixels>, to: Point<gpui_kit::Pixels>) {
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
    draw(h);
}

#[gpui_kit::test]
fn dragging_within_a_single_block_selects_text(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("hello world");
    draw(&mut h);

    let bounds = block_bounds(&mut h, 0);
    let y = bounds.center().y;
    drag(
        &mut h,
        gpui_kit::point(bounds.left() + px(2.), y),
        gpui_kit::point(bounds.right() - px(2.), y),
    );
    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("hello world"));

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "");
}

#[gpui_kit::test]
fn dragging_across_blocks_selects_copies_and_deletes_the_slice(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("alpha\n\n> quoted\n\ngamma", window, cx);
        editor.focus(window, cx);
    });
    draw(&mut h);

    let first = block_bounds(&mut h, 0);
    let last = block_bounds(&mut h, 2);
    drag(
        &mut h,
        gpui_kit::point(first.left() + px(1.), first.center().y),
        gpui_kit::point(last.right() - px(1.), last.center().y),
    );

    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("alpha\n\n> quoted\n\ngamma"));

    h.cx.simulate_keystrokes(&primary("c"));
    draw(&mut h);
    let copied = h.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("alpha\n\n> quoted\n\ngamma"));

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
}

#[gpui_kit::test]
fn dragging_upward_across_blocks_and_back_into_anchor_block(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("one");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("two");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("three");
    draw(&mut h);

    let first = block_bounds(&mut h, 0);
    let last = block_bounds(&mut h, 2);
    let start = gpui_kit::point(last.right() - px(1.), last.center().y);
    let up = gpui_kit::point(first.left() + px(1.), first.center().y);
    let back = gpui_kit::point(last.left() + px(1.), last.center().y);

    h.cx.simulate_mouse_down(
        start,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    h.cx.simulate_mouse_move(
        up,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::default(),
    );
    draw(&mut h);
    let across = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(across.as_deref(), Some("one\ntwo\nthree"));

    h.cx.simulate_mouse_move(
        back,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::default(),
    );
    h.cx.simulate_mouse_up(
        back,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    draw(&mut h);
    let single = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(single.as_deref(), Some("three"));
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none()),
        "returning to the starting block drops cross-block selection"
    );
}

#[gpui_kit::test]
fn dragging_from_below_the_last_block_selects_text(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor
        .update(&mut h.cx, |editor, _| editor.set_min_height(px(120.)));
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second");
    draw(&mut h);

    let first = block_bounds(&mut h, 0);
    let second = block_bounds(&mut h, 1);
    drag(
        &mut h,
        gpui_kit::point(second.right(), second.bottom() + px(30.)),
        gpui_kit::point(first.left() + px(1.), first.center().y),
    );
    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("first\nsecond"));
}

#[gpui_kit::test]
fn shift_click_extends_selection_across_blocks(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("third");
    draw(&mut h);

    let first = block_bounds(&mut h, 0);
    let third = block_bounds(&mut h, 2);
    h.cx.simulate_click(
        gpui_kit::point(first.left() + px(1.), first.center().y),
        gpui_kit::Modifiers::none(),
    );
    draw(&mut h);
    h.cx.simulate_click(
        gpui_kit::point(third.right() - px(1.), third.center().y),
        gpui_kit::Modifiers::shift(),
    );
    draw(&mut h);

    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("first\nsecond\nthird"));
}

#[gpui_kit::test]
fn shift_arrows_extend_selection_across_blocks_and_replace_on_type(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("ef");
    draw(&mut h);

    h.cx.simulate_keystrokes("shift-left shift-left shift-left shift-left");
    draw(&mut h);
    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("d\nef"));

    h.cx.simulate_input("Z");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncZ");

    h.cx.simulate_keystrokes("home shift-left shift-left");
    draw(&mut h);
    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("b\n"));

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "acZ");
}

#[gpui_kit::test]
fn cross_block_delete_keeps_chips_outside_the_selection(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1] keep".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "one.png".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "drop [image:2]".into(),
                    chips: vec![super::ChipData {
                        range: 5..14,
                        id: "attachment:2".into(),
                        text: "[image:2]".into(),
                        label: "two.png".into(),
                    }],
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 10,
            },
            super::DocPoint {
                block: 1,
                offset: 5,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);

    let snapshot = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].text, "[image:1] [image:2]");
    assert_eq!(snapshot[0].chips.len(), 2);
    assert_eq!(snapshot[0].chips[0].range, 0..9);
    assert_eq!(snapshot[0].chips[1].range, 10..19);
}

#[gpui_kit::test]
fn cross_block_drag_preserves_wrap_boundary_affinity(cx: &mut TestAppContext) {
    let mut h = harness_with_width(cx, px(220.));
    h.cx.simulate_input("top");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("wordone wordtwo wordthree wordfour wordfive wordsix wordseven wordeight");
    draw(&mut h);

    let rows = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.blocks[1].input.rows(cx));
    assert!(rows >= 2, "second block must wrap to test wrap affinity");

    let first = block_bounds(&mut h, 0);
    let second = block_bounds(&mut h, 1);
    let start = gpui_kit::point(first.left() + px(1.), first.center().y);
    let first_wrapped_row_end = gpui_kit::point(second.right() - px(1.), second.top() + px(4.));

    h.cx.simulate_mouse_down(
        start,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    h.cx.simulate_mouse_move(
        first_wrapped_row_end,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::none(),
    );
    h.cx.simulate_mouse_up(
        first_wrapped_row_end,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    draw(&mut h);

    let (expected_offset, expected_affinity) = h.editor.read_with(&h.cx, |editor, cx| {
        editor.blocks[1]
            .input
            .index_for_mouse_position(first_wrapped_row_end, cx)
    });
    assert!(
        expected_affinity,
        "pointer past the last glyph of a wrapped row must report line-end affinity"
    );
    let (actual_offset, actual_affinity) = h.editor.read_with(&h.cx, |editor, cx| {
        (
            editor.blocks[1].input.cursor(cx),
            editor.blocks[1].input.cursor_line_end_affinity(cx),
        )
    });
    assert_eq!(actual_offset, expected_offset);
    assert!(
        actual_affinity,
        "cross-block drag must preserve wrap-boundary affinity on the moving caret"
    );
}

#[gpui_kit::test]
fn committing_identical_text_over_cross_block_selection_still_replaces_it(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_input("c");
    draw(&mut h);

    assert_eq!(markdown(&mut h), "acd");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );

    // Also verify direct IME commit (`replace_text_in_range` without a keystroke) when the
    // committed text matches the focus block's selected slice.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let focus = editor.blocks[1].input.as_text().unwrap().clone();
        focus.update(cx, |state, cx| {
            state.replace_text_in_range(None, "c", window, cx);
        });
    });
    draw(&mut h);

    assert_eq!(markdown(&mut h), "acd");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );
}

#[gpui_kit::test]
fn removing_token_in_non_focused_block_clears_selection_without_panic(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[file:1] áéíóú".into(),
                    chips: vec![super::ChipData {
                        range: 0..8,
                        id: "attachment:1".into(),
                        text: "[file:1]".into(),
                        label: "notes.txt".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "tail".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 11,
            },
            super::DocPoint {
                block: 1,
                offset: 2,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.remove_tokens("attachment:1", window, cx);
    });
    draw(&mut h);

    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none()),
        "removing a token while a cross-block selection is active must clear stale selection"
    );
    h.cx.simulate_keystrokes(&primary("c"));
    draw(&mut h);

    // Also verify direct edits to a non-focused block invalidate cross-block selections and
    // never panic on multi-byte UTF-8 offsets.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 5,
            },
            super::DocPoint {
                block: 1,
                offset: 2,
            },
            window,
            cx,
        );
        let first = editor.blocks[0].input.clone();
        first.set_text("áé", Vec::new(), 0, window, cx);
    });
    draw(&mut h);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );
    let _ = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
}

#[gpui_kit::test]
fn whole_document_copy_preserves_edge_whitespace(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "  first".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "second  ".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&primary("a"));
    draw(&mut h);
    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("  first\nsecond  "));

    h.cx.simulate_keystrokes(&primary("c"));
    draw(&mut h);
    let copied = h.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("  first\nsecond  "));
    assert_eq!(markdown(&mut h), "first\nsecond");
}

#[gpui_kit::test]
fn selected_markdown_includes_trailing_rule(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "abc".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.focus_block(0, super::Caret::At(1), window, cx);
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&format!(
        "{}-shift-end",
        if cfg!(target_os = "macos") {
            "cmd"
        } else {
            "ctrl"
        }
    ));
    draw(&mut h);

    let selected = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(selected.as_deref(), Some("bc\n\n---"));

    h.cx.simulate_keystrokes(&primary("x"));
    draw(&mut h);
    let cut = h.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(cut.as_deref(), Some("bc\n\n---"));
    assert_eq!(markdown(&mut h), "a");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
}

#[gpui_kit::test]
fn cross_block_delete_from_code_block_preserves_trailing_prose_chips(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Code("rust".into()),
                    text: "let x = 1;".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "drop [image:1]".into(),
                    chips: vec![super::ChipData {
                        range: 5..14,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "shot.png".into(),
                    }],
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 4,
            },
            super::DocPoint {
                block: 1,
                offset: 5,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);

    let snapshot = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot[0].kind, BlockKind::Code("rust".into()));
    assert_eq!(snapshot[0].text, "let ");
    assert_eq!(snapshot[1].kind, BlockKind::Paragraph);
    assert_eq!(snapshot[1].text, "[image:1]");
    assert_eq!(snapshot[1].chips.len(), 1);
    assert_eq!(snapshot[1].chips[0].id, "attachment:1");
    assert_eq!(snapshot[1].chips[0].range, 0..9);
}

#[gpui_kit::test]
fn paste_over_cross_block_selection_preserves_draft_when_clipboard_empty(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("first");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("second");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 2,
            },
            super::DocPoint {
                block: 1,
                offset: 3,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "first\nsecond");
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_some()),
        "empty clipboard paste must leave selection and draft intact"
    );

    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("XYZ".into()));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "fiXYZond");
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );
}

#[gpui_kit::test]
fn copy_and_paste_rich_document_round_trips_blocks_and_allows_adding_more(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "first".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "second".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "third".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Code("tsx".into()),
                    text: "const a = 1;\n\nconst b = 2;".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "end".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&primary("a"));
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("x"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);

    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);

    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Code("tsx".into()),
            BlockKind::Paragraph,
            BlockKind::Paragraph,
        ]
    );
    assert_eq!(
        markdown(&mut h),
        "first\nsecond\nthird\n\n\n```tsx\nconst a = 1;\n\nconst b = 2;\n```\n\n\nend"
    );

    // Adding a new code block after the pasted document must keep working.
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("```rust");
    h.cx.simulate_keystrokes("enter");
    h.cx.simulate_input("fn main() {}");
    draw(&mut h);

    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Code("tsx".into()),
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Code("rust".into()),
            BlockKind::Paragraph,
        ]
    );
    assert_eq!(
        markdown(&mut h),
        "first\nsecond\nthird\n\n\n```tsx\nconst a = 1;\n\nconst b = 2;\n```\n\n\nend\n\n```rust\nfn main() {}\n```"
    );
}

#[gpui_kit::test]
fn pasting_multiline_markdown_into_prose_creates_blocks_while_code_keeps_raw_lines(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
        "# Title\r\n\r\n> quote\r\n\r\n```ts\r\nconst x = 1;\r\n```\r\n\r\n- item\r\n\r\n---\r\n\r\ntail"
            .into(),
    ));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);

    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Heading(1),
            BlockKind::Quote,
            BlockKind::Code("ts".into()),
            BlockKind::Bullet,
            BlockKind::Rule,
            BlockKind::Paragraph,
        ]
    );
    assert_eq!(
        markdown(&mut h),
        "# Title\n\n> quote\n\n```ts\nconst x = 1;\n```\n\n- item\n\n---\n\ntail"
    );

    // Pasting multi-line text inside a code block keeps it as raw code lines.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.focus_block(2, super::Caret::End, window, cx);
    });
    draw(&mut h);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
        "\nconst y = 2;\nconst z = 3;".into(),
    ));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);

    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Heading(1),
            BlockKind::Quote,
            BlockKind::Code("ts".into()),
            BlockKind::Bullet,
            BlockKind::Rule,
            BlockKind::Paragraph,
        ]
    );
    let code_text = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.blocks[2].input.value(cx));
    assert_eq!(code_text, "const x = 1;\nconst y = 2;\nconst z = 3;");
}

#[gpui_kit::test]
fn word_navigation_collapses_cross_block_selection_instead_of_extending_it(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd ef");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    let word_right = if cfg!(target_os = "macos") {
        "alt-right"
    } else {
        "ctrl-right"
    };
    h.cx.simulate_keystrokes(word_right);
    draw(&mut h);

    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none()),
        "non-extending word navigation must collapse cross-block selection"
    );
    h.cx.simulate_keystrokes(&primary("x"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd ef");

    // Also verify the observer clears document selection if the focused input collapses natively.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.editor.update_in(&mut h.cx, |editor, _, cx| {
        editor.blocks[1].input.set_selected_range(2..2, cx);
    });
    draw(&mut h);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );
}

#[gpui_kit::test]
fn inserting_chip_at_cursor_over_cross_block_selection_keeps_other_block_intact(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        let input = editor.blocks[1].input.as_text().unwrap().clone();
        input.update(cx, |state, cx| {
            let cursor = state.cursor();
            let chip = gpui_kit::component::input::InlineToken::new("attachment:1", "[file:1]")
                .with_label("doc.txt");
            state
                .replace_range_with_token(cursor..cursor, chip, window, cx)
                .unwrap();
        });
    });
    draw(&mut h);

    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Paragraph]);
    assert_eq!(markdown(&mut h), "ab\nc[file:1]d");
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.selection.is_none())
    );
}

#[gpui_kit::test]
fn typing_over_rule_only_selection_replaces_rules_without_editing_neighbor(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "a".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "z".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            super::DocPoint {
                block: 2,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    // Empty paste keeps both rules intact.
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);
    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Paragraph,
            BlockKind::Rule,
            BlockKind::Rule,
            BlockKind::Paragraph,
        ]
    );

    // Typing replaces the selected rules without mutating the neighboring paragraph.
    h.cx.simulate_input("X");
    draw(&mut h);
    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Paragraph,
            BlockKind::Paragraph,
            BlockKind::Paragraph,
        ]
    );
    assert_eq!(markdown(&mut h), "a\nX\nz");
}

#[gpui_kit::test]
fn undo_and_redo_restore_cross_block_delete_and_typed_replacement(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1] ab".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "one.png".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "cd [image:2]".into(),
                    chips: vec![super::ChipData {
                        range: 3..12,
                        id: "attachment:2".into(),
                        text: "[image:2]".into(),
                        label: "two.png".into(),
                    }],
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 11,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ad [image:2]");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let restored = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0].text, "[image:1] ab");
    assert_eq!(restored[0].chips.len(), 1);
    assert_eq!(restored[1].text, "cd [image:2]");
    assert_eq!(restored[1].chips.len(), 1);
    assert_eq!(
        h.editor
            .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx))
            .as_deref(),
        Some("b\nc")
    );

    let redo = if cfg!(target_os = "macos") {
        "cmd-shift-z"
    } else {
        "ctrl-shift-z"
    };
    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ad [image:2]");

    // Undo back to selection, then type a replacement and undo that too.
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] aQd [image:2]");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ab\ncd [image:2]");
    assert_eq!(
        h.editor
            .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx))
            .as_deref(),
        Some("b\nc")
    );

    // Whole-document typed replacement also undoes and redoes as one document transaction.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
    });
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("a"));
    draw(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "Q");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Paragraph]);
    assert_eq!(
        h.editor
            .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx))
            .as_deref(),
        Some("ab\ncd")
    );

    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "Q");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);
}

#[gpui_kit::test]
fn pasting_whitespace_only_multiline_text_preserves_spaces_and_newlines(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(" \n ".into()));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);

    let texts: Vec<String> = h.editor.read_with(&h.cx, |editor, cx| {
        editor
            .blocks(cx)
            .into_iter()
            .map(|block| block.text)
            .collect()
    });
    assert_eq!(texts, ["a ", " d"]);
}

#[gpui_kit::test]
fn copy_and_paste_code_block_with_literal_backticks_preserves_body(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "intro".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Code("md".into()),
                    text: "```ts\nconst x = 1;\n```".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "outro".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&primary("a"));
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("x"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph]);

    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);

    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Paragraph,
            BlockKind::Code("md".into()),
            BlockKind::Paragraph,
        ]
    );
    let code_body = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.blocks[1].input.value(cx));
    assert_eq!(code_body, "```ts\nconst x = 1;\n```");
}

#[gpui_kit::test]
fn ime_composition_and_multiline_paste_over_rule_only_selection_replace_rules_cleanly(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "a".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "z".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            super::DocPoint {
                block: 2,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    // IME mark + commit must extract only "X", never duplicating neighbor "a".
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let neighbor = editor.blocks[0].input.as_text().unwrap().clone();
        neighbor.update(cx, |state, cx| {
            state.replace_and_mark_text_in_range(None, "x", None, window, cx);
            state.replace_text_in_range(None, "X", window, cx);
        });
    });
    draw(&mut h);
    assert_eq!(markdown(&mut h), "a\nX\nz");

    // Multi-line paste over trailing rules splices at the rule range, not at fallback caret.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "abc".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            super::DocPoint {
                block: 2,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("X\nY".into()));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "abc\nX\nY");

    // An earlier `unmark_text` must not poison the span of a subsequent edit over rules.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "ab".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Rule,
                    text: String::new(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.focus_block(0, super::Caret::Start, window, cx);
    });
    draw(&mut h);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let first = editor.blocks[0].input.as_text().unwrap().clone();
        first.update(cx, |state, cx| {
            state.replace_and_mark_text_in_range(None, "X", None, window, cx);
            state.unmark_text(window, cx);
        });
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            super::DocPoint {
                block: 2,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_input("Y");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "Xab\nY");
}

#[gpui_kit::test]
fn insert_text_over_cross_block_selection_undoes_in_one_step(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
        editor.insert_text("Q", window, cx);
    });
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aQd");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Paragraph]);

    // Pasting a block shortcut like `> Q` over a cross-block selection must also undo in one step.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 0,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
        editor.insert_text("> Q", window, cx);
    });
    draw(&mut h);
    assert_eq!(kinds(&mut h), [BlockKind::Quote]);
    assert_eq!(markdown(&mut h), "> Qd");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Paragraph]);
}

#[gpui_kit::test]
fn chip_relabel_and_local_redo_survive_structural_undo_redo(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1] ab".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "shot.bmp".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "cd".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 11,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ad");

    // Rename chip after structural deletion, then type "Q" locally.
    h.editor.update_in(&mut h.cx, |editor, _, cx| {
        editor.relabel_tokens("attachment:1", "shot.png", cx);
    });
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] aQd");

    // First undo removes local "Q"; second undo restores both blocks keeping "shot.png".
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ad");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let snap = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].chips[0].label, "shot.png");

    // First redo reapplies deletion; second redo restores local "Q"!
    let redo = if cfg!(target_os = "macos") {
        "cmd-shift-z"
    } else {
        "ctrl-y"
    };
    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] ad");
    let snap = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snap[0].chips[0].label, "shot.png");

    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "[image:1] aQd");

    // Relabeling a chip that was deleted by a structural edit updates the undo history too.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1] first".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "draft.bmp".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "second".into(),
                    chips: Vec::new(),
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 0,
            },
            super::DocPoint {
                block: 1,
                offset: 3,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    h.editor.update_in(&mut h.cx, |editor, _, cx| {
        editor.relabel_tokens("attachment:1", "draft.png", cx);
    });
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let snap = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snap[0].chips[0].label, "draft.png");

    // Local redo recorded in a different block must replay into that block, not `after_caret`.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd\nxy", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad\nxy");

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.focus_block(1, super::Caret::At(1), window, cx);
    });
    draw(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad\nxQy");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad\nxy");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd\nxy");

    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad\nxy");

    h.cx.simulate_keystrokes(redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad\nxQy");
}

#[gpui_kit::test]
fn noop_and_pending_ime_transactions_report_accurate_undo_redo_availability(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad");

    // A no-op IME composition marking the same selected text must not report can_undo == true.
    let can_undo = h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let input = editor.blocks[0].input.as_text().unwrap().clone();
        input.update(cx, |state, cx| {
            state.set_selected_range(0..1, cx);
            state.replace_and_mark_text_in_range(None, "a", None, window, cx);
            state.can_undo()
        })
    });
    assert!(!can_undo);

    // Undo a real edit, then verify pending edit hides can_redo while empty composition does not.
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("hello", window, cx);
    });
    draw(&mut h);
    h.cx.simulate_input("!");
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let (redo_before, redo_after_real_mark) =
        h.editor.update_in(&mut h.cx, |editor, window, cx| {
            use gpui_kit::EntityInputHandler as _;
            let input = editor.blocks[0].input.as_text().unwrap().clone();
            input.update(cx, |state, cx| {
                let before = state.can_redo();
                state.replace_and_mark_text_in_range(None, "x", None, window, cx);
                let after = state.can_redo();
                (before, after)
            })
        });
    assert!(redo_before);
    assert!(!redo_after_real_mark);
}

#[gpui_kit::test]
fn local_undo_with_cross_block_selection_does_not_delete_or_merge(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.cx.simulate_input("ab");
    h.cx.simulate_keystrokes("shift-enter");
    h.cx.simulate_input("cd");
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 2,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let blocks = h.editor.read_with(&h.cx, |editor, cx| editor.blocks(cx));
    assert_eq!(
        blocks,
        vec![
            super::BlockData::paragraph("ab"),
            super::BlockData::paragraph(""),
        ]
    );
}

#[gpui_kit::test]
fn canceled_ime_and_unmark_text_preserve_cross_block_editing(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\n\n---\n\n---", window, cx);
        editor.focus_block(0, super::Caret::Start, window, cx);
    });
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let input = editor.blocks[0].input.as_text().unwrap().clone();
        input.update(cx, |state, cx| {
            state.replace_and_mark_text_in_range(None, "x", None, window, cx);
            state.replace_and_mark_text_in_range(None, "", None, window, cx);
        });
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            super::DocPoint {
                block: 2,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_input("Y");
    draw(&mut h);
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Paragraph]);
    assert_eq!(markdown(&mut h), "ab\nY");

    // Confirming an IME preedit directly via `unmark_text` over a cross-block selection must commit.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        let input = editor.blocks[1].input.as_text().unwrap().clone();
        input.update(cx, |state, cx| {
            state.replace_and_mark_text_in_range(None, "X", None, window, cx);
            state.unmark_text(window, cx);
        });
    });
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aXd");
}

#[gpui_kit::test]
fn insert_text_rule_over_cross_block_selection_focuses_following_paragraph(
    cx: &mut TestAppContext,
) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\nc", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 0,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
        editor.insert_text("---", window, cx);
    });
    draw(&mut h);
    assert_eq!(kinds(&mut h), [BlockKind::Rule, BlockKind::Paragraph]);
    let active = h.editor.read_with(&h.cx, |editor, _| editor.active);
    assert_eq!(active, 1);
}

#[gpui_kit::test]
fn shift_enter_over_cross_block_selection_undoes_in_one_step(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);

    h.cx.simulate_keystrokes("shift-enter");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "a\nd");

    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");
}

#[gpui_kit::test]
fn ctrl_shift_z_mark_shortcuts_and_identical_replacement_redo(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    // Mark shortcut over cross-block selection with empty projected_range must not corrupt text.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("first\nsecond", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 2,
            },
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("b"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "first\nsecond");
    assert!(h.editor.read_with(&h.cx, |e, _| e.selection.is_some()));

    // Replacing a cross-block selection with identical text clears stale local redo.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
        editor.focus_block(0, super::Caret::End, window, cx);
    });
    draw(&mut h);
    h.cx.simulate_input("x");
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");

    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: 1,
                offset: 2,
            },
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_input("b");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab");
    let can_redo = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.blocks[0].input.can_redo(cx));
    assert!(!can_redo);

    // Primary+Shift+Z replays both structural redo and local redo across platforms.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 1,
            },
            super::DocPoint {
                block: 1,
                offset: 1,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aQd");

    h.cx.simulate_keystrokes(&primary("z"));
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");

    let shift_redo = if cfg!(target_os = "macos") {
        "cmd-shift-z"
    } else {
        "ctrl-shift-z"
    };
    h.cx.simulate_keystrokes(shift_redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ad");
    h.cx.simulate_keystrokes(shift_redo);
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aQd");
}

#[gpui_kit::test]
fn selection_edge_cases_word_drag_rules_and_code_paste(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    // Double-click word in block 1, drag to block 0, drag back inside anchor word keeps full word.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("first line\nalpha bravo charlie", window, cx);
    });
    draw(&mut h);
    draw(&mut h);

    let (b0, b1) = h.editor.read_with(&h.cx, |editor, cx| {
        (
            editor.blocks[0].input.input_bounds(cx),
            editor.blocks[1].input.input_bounds(cx),
        )
    });
    let on_bravo = gpui_kit::point(b1.left() + px(58.), b1.center().y);
    let up = gpui_kit::point(b0.left() + px(12.), b0.center().y);
    h.cx.simulate_event(gpui_kit::MouseDownEvent {
        position: on_bravo,
        button: gpui_kit::MouseButton::Left,
        click_count: 2,
        ..Default::default()
    });
    draw(&mut h);
    let word_range = h.editor.read_with(&h.cx, |editor, cx| {
        editor.blocks[1].input.selected_range(cx)
    });
    assert!(!word_range.is_empty());

    h.cx.simulate_mouse_move(
        up,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::none(),
    );
    draw(&mut h);
    h.cx.simulate_mouse_move(
        on_bravo,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::none(),
    );
    draw(&mut h);
    let after_return = h.editor.read_with(&h.cx, |editor, cx| {
        editor.blocks[1].input.selected_range(cx)
    });
    assert_eq!(after_return, word_range);
    h.cx.simulate_mouse_up(
        on_bravo,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );

    // Shift+Home/End/Up/Down when focus.block is a Rule keeps or extends selection cleanly.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("top\n\n---\n\nbottom", window, cx);
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 0,
            },
            super::DocPoint {
                block: 1,
                offset: 0,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.simulate_keystrokes("shift-home");
    draw(&mut h);
    assert!(h.editor.read_with(&h.cx, |e, _| e.selection.is_some()));
    h.cx.simulate_keystrokes("shift-down");
    draw(&mut h);
    let focus_block = h
        .editor
        .read_with(&h.cx, |e, _| e.selection.as_ref().map(|s| s.focus.block));
    assert_eq!(focus_block, Some(2));

    // Multi-line paste over Code -> Paragraph (with surviving chip) puts newlines inside Code.
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Code("rust".into()),
                    text: "let a = 1;".into(),
                    chips: Vec::new(),
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "tail [image:1]".into(),
                    chips: vec![super::ChipData {
                        range: 5..14,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "pic.png".into(),
                    }],
                },
            ],
            window,
            cx,
        );
        editor.apply_doc_selection(
            super::DocPoint {
                block: 0,
                offset: 4,
            },
            super::DocPoint {
                block: 1,
                offset: 5,
            },
            window,
            cx,
        );
    });
    draw(&mut h);
    h.cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("x = 2;\ny = 3;".into()));
    h.cx.simulate_keystrokes(&primary("v"));
    draw(&mut h);
    assert_eq!(
        kinds(&mut h),
        [BlockKind::Code("rust".into()), BlockKind::Paragraph]
    );
    let snap = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(snap[0].text, "let x = 2;\ny = 3;");
    assert_eq!(snap[1].text, "[image:1]");
    assert_eq!(snap[1].chips.len(), 1);

    // Whitespace-only leading and trailing lines survive parse_pasted_markdown.
    let parsed = super::parse_pasted_markdown("  \nhello\n  ");
    assert_eq!(
        parsed,
        vec![
            super::BlockData::paragraph("  "),
            super::BlockData::paragraph("hello"),
            super::BlockData::paragraph("  "),
        ]
    );
}

#[test]
fn clipboard_keeps_code_newlines_and_only_restores_unparsed_blank_lines() {
    use super::{BlockData, parse_pasted_markdown};
    let code = |text: &str| BlockData::new(BlockKind::Code("txt".into()), text);
    for body in ["x\r", "x\r\n", "x\n"] {
        let copied = super::document::to_markdown_raw(&[code(body)]);
        let normalized = copied.replace("\r\n", "\n").replace('\r', "\n");
        assert_eq!(parse_pasted_markdown(&normalized), [code("x\n")]);
    }
    for body in ["", "x\n\n  ", "x\n\n", "x\n"] {
        assert_eq!(
            parse_pasted_markdown(&format!("```txt\n{body}")),
            [code(body)]
        );
    }
    assert_eq!(
        parse_pasted_markdown(" \n\t\n\n```txt\nx\n```\n\n  "),
        [
            BlockData::paragraph(" "),
            BlockData::paragraph("\t"),
            code("x"),
            BlockData::paragraph("  ")
        ]
    );
}

fn select_blocks(h: &mut Harness, start: (usize, usize), end: (usize, usize)) {
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.apply_doc_selection(
            super::DocPoint {
                block: start.0,
                offset: start.1,
            },
            super::DocPoint {
                block: end.0,
                offset: end.1,
            },
            window,
            cx,
        );
    });
    draw(h);
}

fn delete_across_first_two_blocks(h: &mut Harness) {
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd\nxy", window, cx);
    });
    select_blocks(h, (0, 1), (1, 1));
    h.cx.simulate_keystrokes("backspace");
    draw(h);
    assert_eq!(markdown(h), "ad\nxy");
}

#[gpui_kit::test]
fn structural_undo_restores_local_edits_between_deletions(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    delete_across_first_two_blocks(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    select_blocks(&mut h, (0, 1), (1, 1));
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ay");
    for expected in ["aQd\nxy", "ad\nxy", "ab\ncd\nxy"] {
        h.cx.simulate_keystrokes(&primary("z"));
        draw(&mut h);
        assert_eq!(markdown(&mut h), expected);
    }
    for expected in ["ad\nxy", "aQd\nxy", "ay"] {
        h.cx.simulate_keystrokes(&primary("shift-z"));
        draw(&mut h);
        assert_eq!(markdown(&mut h), expected);
    }
}

#[gpui_kit::test]
fn typed_replacement_excludes_only_the_projected_edit_from_local_history(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    delete_across_first_two_blocks(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    select_blocks(&mut h, (1, 1), (0, 1));
    h.cx.simulate_input("Z");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aZy");
    for expected in ["aQd\nxy", "ad\nxy", "ab\ncd\nxy"] {
        h.cx.simulate_keystrokes(&primary("z"));
        draw(&mut h);
        assert_eq!(markdown(&mut h), expected);
    }
}

#[gpui_kit::test]
fn structural_redo_restores_pending_redo_in_each_block(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    delete_across_first_two_blocks(&mut h);
    for (index, text) in [(0, "Q"), (1, "R")] {
        h.editor.update_in(&mut h.cx, |editor, window, cx| {
            editor.focus_block(index, super::Caret::At(1), window, cx);
        });
        draw(&mut h);
        h.cx.simulate_input(text);
        draw(&mut h);
        h.cx.simulate_keystrokes(&primary("z"));
        draw(&mut h);
    }
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd\nxy");
    for expected in ["ad\nxy", "ad\nxRy"] {
        h.cx.simulate_keystrokes(&primary("shift-z"));
        draw(&mut h);
        assert_eq!(markdown(&mut h), expected);
    }
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.focus_block(0, super::Caret::End, window, cx);
    });
    draw(&mut h);
    h.cx.simulate_keystrokes(&primary("shift-z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aQd\nxRy");
}

#[gpui_kit::test]
fn unmarking_identical_preedit_commits_the_whole_selection(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("ab\ncd", window, cx);
    });
    select_blocks(&mut h, (0, 1), (1, 1));
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.active_input().unwrap().update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "c", None, window, cx);
            input.unmark_text(window, cx);
        });
    });
    draw(&mut h);
    assert_eq!(markdown(&mut h), "acd");
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(markdown(&mut h), "ab\ncd");
}

#[gpui_kit::test]
fn combining_mark_after_chip_survives_rebuild_and_relabel(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1]b".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "one.png".into(),
                    }],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "cd".into(),
                    chips: vec![],
                },
            ],
            window,
            cx,
        );
    });
    select_blocks(&mut h, (0, 9), (1, 1));
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.insert_text("\u{0301}", window, cx);
    });
    draw(&mut h);
    h.editor.update_in(&mut h.cx, |editor, _, cx| {
        editor.relabel_tokens("attachment:1", "photo.png", cx)
    });
    draw(&mut h);
    let blocks = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(blocks[0].text, "[image:1]\u{0301}d");
    assert_eq!(blocks[0].chips.len(), 1);
    assert_eq!(blocks[0].chips[0].range, 0..9);
    assert_eq!(blocks[0].chips[0].label, "photo.png");
}

#[gpui_kit::test]
fn shift_enter_replaces_trailing_rules_outside_code(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("```txt\nabc\n```\n\n---\n\n---", window, cx);
    });
    select_blocks(&mut h, (1, 0), (2, 0));
    h.cx.simulate_keystrokes("shift-enter");
    draw(&mut h);
    assert_eq!(
        kinds(&mut h),
        [BlockKind::Code("txt".into()), BlockKind::Paragraph]
    );
    assert_eq!(markdown(&mut h), "```txt\nabc\n```");
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    assert_eq!(
        kinds(&mut h),
        [
            BlockKind::Code("txt".into()),
            BlockKind::Rule,
            BlockKind::Rule
        ]
    );
}

#[gpui_kit::test]
fn backspace_ends_a_drag_only_when_its_anchor_block_disappears_or_moves(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    for target in [1, 0] {
        h.editor.update_in(&mut h.cx, |editor, window, cx| {
            editor.set_markdown("first\nsecond\nthird", window, cx);
        });
        draw(&mut h);
        let origin = block_bounds(&mut h, 1);
        let dest = block_bounds(&mut h, target);
        let from = gpui_kit::point(origin.left() + px(36.), origin.center().y);
        let to = gpui_kit::point(dest.left() + px(8.), dest.center().y);
        h.cx.simulate_mouse_down(
            from,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::none(),
        );
        h.cx.simulate_mouse_move(
            to,
            Some(gpui_kit::MouseButton::Left),
            gpui_kit::Modifiers::none(),
        );
        draw(&mut h);
        assert!(h.editor.read_with(&h.cx, |editor, cx| editor.is_dragging()
            && editor.selected_markdown(cx).is_some()));
        h.cx.simulate_keystrokes("backspace");
        draw(&mut h);
        assert_eq!(
            h.editor.read_with(&h.cx, |editor, _| editor.is_dragging()),
            target == 1
        );
        assert_eq!(kinds(&mut h).len(), if target == 1 { 3 } else { 2 });
        h.cx.simulate_mouse_up(to, gpui_kit::MouseButton::Left, gpui_kit::Modifiers::none());
        draw(&mut h);
    }
}

#[test]
fn clipboard_whitespace_is_content_but_empty_fence_separators_are_not() {
    use super::{BlockData, parse_pasted_markdown};
    let paragraph = |line: &str| BlockData::paragraph(line);
    let code = BlockData::new(BlockKind::Code("txt".into()), "x");
    assert_eq!(
        parse_pasted_markdown("a\n \n\t\nb"),
        [
            paragraph("a"),
            paragraph(" "),
            paragraph("\t"),
            paragraph("b")
        ]
    );
    for separator in ["\n", "\n\n"] {
        let text = format!(" {separator}```txt\nx\n```{separator}\t");
        assert_eq!(
            parse_pasted_markdown(&text),
            [paragraph(" "), code.clone(), paragraph("\t")]
        );
    }
    assert_eq!(parse_pasted_markdown("\n```txt\nx\n```\n"), [code]);
}

#[gpui_kit::test]
fn switching_blocks_by_keyboard_emits_one_change(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("```txt\ncode\n```\n\nprose", window, cx);
        editor.focus_block(1, super::Caret::Start, window, cx);
    });
    draw(&mut h);
    let changes = Rc::new(RefCell::new(0));
    let counter = changes.clone();
    h.cx.update(|_, cx| {
        cx.subscribe(&h.editor, move |_, event: &RichEditorEvent, _| {
            if *event == RichEditorEvent::Change {
                *counter.borrow_mut() += 1;
            }
        })
        .detach();
    });
    h.cx.simulate_keystrokes("left");
    draw(&mut h);
    assert!(
        h.editor
            .read_with(&h.cx, |editor, _| editor.in_code_block())
    );
    assert_eq!(*changes.borrow(), 1);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.navigate_to(0, super::Caret::End, window, cx);
    });
    draw(&mut h);
    assert_eq!(*changes.borrow(), 1);
    h.cx.simulate_keystrokes("right");
    draw(&mut h);
    assert_eq!(*changes.borrow(), 2);
}

#[gpui_kit::test]
fn copying_a_partial_code_block_keeps_literal_markdown_fenced(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("```txt\nhead\n---\n```\n\ntail", window, cx);
    });
    select_blocks(&mut h, (0, 5), (1, 4));
    h.cx.simulate_keystrokes(&primary("x"));
    draw(&mut h);
    let copied = h.cx.read_from_clipboard().unwrap().text().unwrap();
    assert_eq!(
        super::parse_pasted_markdown(&copied),
        [
            super::BlockData::new(BlockKind::Code("txt".into()), "---"),
            super::BlockData::paragraph("tail"),
        ]
    );
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    select_blocks(&mut h, (0, 8), (1, 4));
    let empty_start = h
        .editor
        .read_with(&h.cx, |editor, cx| editor.selected_markdown(cx));
    assert_eq!(empty_start.as_deref(), Some("\ntail"));
}

#[gpui_kit::test]
fn deleting_the_last_editable_block_leaves_a_caret_at_the_cut(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.set_markdown("---\n\nab\n\n---\n\n---", window, cx);
        editor.focus_block(1, super::Caret::End, window, cx);
    });
    select_blocks(&mut h, (0, 0), (2, 0));
    h.cx.simulate_keystrokes("backspace");
    draw(&mut h);
    assert_eq!(kinds(&mut h), [BlockKind::Paragraph, BlockKind::Rule]);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "Q\n\n---");
    for _ in 0..2 {
        h.cx.simulate_keystrokes(&primary("z"));
        draw(&mut h);
    }
    assert_eq!(markdown(&mut h), "---\n\nab\n\n---\n\n---");
}

#[gpui_kit::test]
fn undo_keeps_a_chip_renamed_after_selection_before_typing(cx: &mut TestAppContext) {
    let mut h = harness(cx);
    h.editor.update_in(&mut h.cx, |editor, window, cx| {
        editor.restore(
            vec![
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "ab".into(),
                    chips: vec![],
                },
                super::BlockSnapshot {
                    kind: BlockKind::Paragraph,
                    text: "[image:1]cd".into(),
                    chips: vec![super::ChipData {
                        range: 0..9,
                        id: "attachment:1".into(),
                        text: "[image:1]".into(),
                        label: "draft.bmp".into(),
                    }],
                },
            ],
            window,
            cx,
        );
    });
    select_blocks(&mut h, (0, 1), (1, 9));
    h.editor.update_in(&mut h.cx, |editor, _, cx| {
        editor.relabel_tokens("attachment:1", "photo.png", cx)
    });
    draw(&mut h);
    h.cx.simulate_input("Q");
    draw(&mut h);
    assert_eq!(markdown(&mut h), "aQcd");
    h.cx.simulate_keystrokes(&primary("z"));
    draw(&mut h);
    let restored = h.editor.read_with(&h.cx, |editor, cx| editor.snapshot(cx));
    assert_eq!(restored[1].chips[0].label, "photo.png");
}
