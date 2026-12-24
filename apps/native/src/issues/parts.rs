use super::Issues;
use crate::m;
use gpui_kit::component::Icon;
use gpui_kit::*;
use hoshi_core::{CommandError, IssueAction, IssueDetail, IssueStage, IssueStatus};
use hoshi_ui::prelude::*;

pub fn error_message(error: &CommandError) -> String {
    match error {
        CommandError::ForgeUnauthorized => m::jira_error_unauthorized(),
        CommandError::ForgeRateLimited => m::jira_error_rate_limited(),
        CommandError::ForgeRejected { detail } => detail.clone(),
        CommandError::ForgeUnreachable { .. } => m::jira_error_unreachable(),
        _ => m::jira_error_unavailable(),
    }
}

pub fn stage_color(stage: IssueStage, colors: &Colors) -> Hsla {
    match stage {
        IssueStage::ToDo => colors.muted_foreground,
        IssueStage::InProgress => colors.status_working,
        IssueStage::Done => colors.pr_open,
    }
}

pub fn status_mark(stage: IssueStage, colors: &Colors) -> Div {
    div()
        .size_2()
        .flex_none()
        .rounded_full()
        .bg(stage_color(stage, colors))
}

fn status_label(status: &IssueStatus, colors: &Colors) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .child(status_mark(status.stage, colors))
        .child(status.name.clone())
}

/// The issue's status, opening where its workflow lets it go.
pub fn moves_menu(
    id: &'static str,
    detail: &IssueDetail,
    changing: bool,
    issues: &Entity<Issues>,
    colors: &Colors,
) -> AnyElement {
    let status = detail.issue.status.clone();
    let boxed = |colors: &Colors| {
        div()
            .h_6()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .text_xs()
    };
    if detail.moves.is_empty() || changing {
        return boxed(colors)
            .when(changing, |this| this.opacity(0.6))
            .child(status_label(&status, colors))
            .into_any_element();
    }
    let trigger = {
        let (colors, accent) = (colors.clone(), colors.accent);
        move |open: bool| {
            boxed(&colors)
                .id(id)
                .debug_selector(move || id.into())
                .cursor_pointer()
                .when(open, |this| this.bg(accent))
                .hover(move |this| this.bg(accent))
                .child(status_label(&status, &colors))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size_3()
                        .text_color(colors.muted_foreground),
                )
        }
    };
    let (moves, key, issues) = (
        detail.moves.clone(),
        detail.issue.key.clone(),
        issues.clone(),
    );
    Popover::new(SharedString::from(format!("{id}-menu")))
        .align(Align::Start)
        .min_w(px(180.))
        .trigger(trigger)
        .menu(move |menu, _, cx| {
            let colors = cx.hoshi().clone();
            menu.items(moves.into_iter().enumerate().map(|(index, each)| {
                let (issues, key, id) = (issues.clone(), key.clone(), each.id);
                let option = MenuOption::new(("issue-move", index), each.to.name.clone())
                    .leading(status_mark(each.to.stage, &colors));
                // A move is worth naming only when it says more than where it goes.
                let option = if each.name.eq_ignore_ascii_case(&each.to.name) {
                    option
                } else {
                    option.description(each.name)
                };
                option.on_select(move |_, cx| {
                    issues.update(cx, |issues, cx| {
                        issues
                            .act(&key, IssueAction::Move { id: id.clone() }, cx)
                            .detach()
                    })
                })
            }))
        })
        .into_any_element()
}

pub fn external_button(id: &'static str, url: String, colors: &Colors) -> impl IntoElement {
    let (accent, foreground) = (colors.accent, colors.foreground);
    div()
        .id(id)
        .flex()
        .flex_none()
        .size_6()
        .items_center()
        .justify_center()
        .rounded_md()
        .cursor_pointer()
        .text_color(colors.muted_foreground)
        .hover(move |this| this.bg(accent).text_color(foreground))
        .child(Icon::new(IconName::ExternalLink).size_3p5())
        .on_click(move |_, _, cx| cx.open_url(&url))
        .with_tooltip(m::open_in_jira())
}
