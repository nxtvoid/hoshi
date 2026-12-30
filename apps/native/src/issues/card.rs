use super::parts::{
    external_button, key_and_kind, kind_icon, moves_menu, stage_color, watching_mark,
};
use super::{Issues, Shown, ThreadIssue};
use crate::m;
use gpui_kit::component::Icon;
use gpui_kit::*;
use hoshi_core::IssueDetail;
use hoshi_ui::prelude::*;
use std::rc::Rc;

const CARD_WIDTH: f32 = 340.;
const PREVIEW_CHARS: usize = 320;

/// An issue of the thread in the header: its key and how it goes, opening a card with the rest.
/// `open_panel` shows it whole.
pub fn chip<F: Fn(&mut Window, &mut App) + 'static>(
    issues: &Entity<Issues>,
    ThreadIssue { key, own, watched }: &ThreadIssue,
    open_panel: F,
    colors: &Colors,
    cx: &App,
) -> impl IntoElement + use<F> {
    let shown = issues.read(cx).shown(key);
    let color = shown
        .detail
        .as_ref()
        .map(|detail| stage_color(detail.issue.status.stage, colors));
    let selector = if *own {
        "header-issue"
    } else {
        "header-watched-issue"
    };
    let own = *own;
    let mark = watched.then(|| colors.clone());
    let trigger = {
        let (key, border, accent) = (key.to_owned(), colors.border, colors.accent);
        let muted = colors.muted_foreground;
        let issue = shown.detail.map(|detail| detail.issue);
        move |open: bool| {
            div()
                .id(selector)
                .debug_selector(move || selector.into())
                .h_6()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .px_2()
                .rounded_full()
                .border_1()
                .border_color(border)
                .text_xs()
                .cursor_pointer()
                .when(open, |this| this.bg(accent))
                .hover(move |this| this.bg(accent))
                .child(match issue.as_ref().and_then(kind_icon) {
                    Some(icon) => icon.into_any_element(),
                    None => Icon::new(IconName::Ticket)
                        .size_3p5()
                        .text_color(muted)
                        .into_any_element(),
                })
                .child(key)
                .when_some(color, |this, color| {
                    this.child(div().size_1p5().rounded_full().bg(color))
                })
                .children(mark.as_ref().map(|colors| watching_mark(px(14.), colors)))
        }
    };
    let (opened, opened_key) = (issues.clone(), key.to_owned());
    let (issues, key) = (issues.clone(), key.to_owned());
    let open_panel = Rc::new(open_panel);
    Popover::new(SharedString::from(format!("issue-card-{key}")))
        .align(Align::Start)
        .w(px(CARD_WIDTH))
        .p_0()
        .on_open_change(move |change, _, cx| {
            if change.open {
                opened.update(cx, |issues, cx| issues.read(&opened_key, false, cx));
            }
        })
        .trigger(trigger)
        .content(move |popover, _, cx| {
            let colors = cx.hoshi().clone();
            let shown = issues.read(cx).shown(&key);
            let popover = popover.clone();
            let whole = move |window: &mut Window, cx: &mut App| {
                popover.close(window, cx);
                open_panel(window, cx);
            };
            card(&key, &shown, &issues, own.then_some(whole), &colors)
        })
}

/// Who has it, how much it matters, its sprint and how much was said, in one line.
fn facts(detail: &IssueDetail) -> String {
    let mut facts = vec![
        detail
            .issue
            .assignee
            .clone()
            .unwrap_or_else(m::issue_unassigned),
    ];
    facts.extend(detail.issue.priority.clone());
    facts.extend(detail.sprint.clone());
    let comments = detail.comments.len() + detail.older_comments as usize;
    if comments > 0 {
        facts.push(m::issue_comment_count(comments));
    }
    facts.join(" · ")
}

/// `whole` shows it in the panel, for the issue the panel can show.
fn card(
    key: &str,
    shown: &Shown,
    issues: &Entity<Issues>,
    whole: Option<impl Fn(&mut Window, &mut App) + 'static>,
    colors: &Colors,
) -> AnyElement {
    let muted = colors.muted_foreground;
    let error = shown.error.clone().map(|error| {
        div()
            .debug_selector(|| "issue-card-error".into())
            .text_color(colors.destructive)
            .child(error)
    });
    let frame = div()
        .debug_selector(|| "issue-card".into())
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .text_xs();
    let Some(detail) = &shown.detail else {
        return frame
            .child(div().text_color(muted).child(key.to_owned()))
            .map(|this| match error {
                Some(error) => this.child(error),
                None => this.child(spinner(px(14.), muted)),
            })
            .into_any_element();
    };
    let preview: String = crate::markdown::plain_text(&detail.description)
        .chars()
        .take(PREVIEW_CHARS)
        .collect();
    frame
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(key_and_kind(&detail.issue).text_color(muted))
                .child(external_button(
                    "issue-card-external",
                    detail.issue.url.clone(),
                    colors,
                )),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(detail.issue.title.clone()),
        )
        .when(!preview.trim().is_empty(), |this| {
            this.child(div().text_color(muted).line_clamp(3).child(preview))
        })
        .child(div().text_color(muted).child(facts(detail)))
        .children(error)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pt_1()
                .child(moves_menu(
                    "issue-card-status",
                    Align::Start,
                    detail,
                    shown.changing,
                    issues,
                    colors,
                ))
                .children(whole.map(|whole| {
                    div().debug_selector(|| "issue-card-open".into()).child(
                        Button::new("issue-card-open")
                            .label(m::issue_see_all())
                            .size(ButtonSize::Xs)
                            .variant(ButtonVariant::Ghost)
                            .on_click(move |_, window, cx| whole(window, cx)),
                    )
                })),
        )
        .into_any_element()
}
