use super::Issues;
use crate::m;
use gpui_kit::component::Icon;
use gpui_kit::*;
use hoshi_core::{
    CommandError, Issue, IssueAction, IssueDetail, IssueMove, IssueStage, IssueStatus,
};
use hoshi_ui::prelude::*;
use std::path::PathBuf;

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

/// Says that the thread's agent waits for comments on the issue.
pub fn watching_mark(size: Pixels, colors: &Colors) -> impl IntoElement + use<> {
    div()
        .id("issue-watching")
        .debug_selector(|| "issue-watching".into())
        .flex_none()
        .child(
            Icon::new(IconName::Eye)
                .size(size)
                .text_color(colors.muted_foreground),
        )
        .with_tooltip(Tooltip::new(m::issue_watching_tooltip()))
}

const STATUS_NAME_WIDTH: f32 = 160.;

/// The status by name, on the color of where it stands.
pub fn status_tag(status: &IssueStatus, colors: &Colors) -> Div {
    let tint = stage_color(status.stage, colors);
    div()
        .h_5()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px_1p5()
        .rounded_sm()
        .bg(tint.opacity(0.15))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(tint)
        .child(
            div()
                .max_w(px(STATUS_NAME_WIDTH))
                .truncate()
                .child(status.name.clone()),
        )
}

/// The tracker's own picture of the issue's kind; `None` until it is here.
pub fn kind_icon(issue: &Issue) -> Option<Div> {
    let path = PathBuf::from(issue.kind_icon.as_ref()?);
    Some(
        div()
            .debug_selector(|| "issue-kind-icon".into())
            .flex_none()
            .child(img(path).size_4().object_fit(ObjectFit::Contain)),
    )
}

/// The issue's key and kind, above its title.
pub fn key_and_kind(issue: &Issue) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .children(kind_icon(issue))
        .child(match &issue.kind {
            Some(kind) => format!("{} · {kind}", issue.key),
            None => issue.key.clone(),
        })
}

/// The name of each move that goes where another one does too; where it goes says the rest.
fn move_names(moves: &[IssueMove]) -> Vec<Option<String>> {
    moves
        .iter()
        .map(|each| {
            let alike = moves.iter().filter(|other| other.to == each.to).count();
            (alike > 1).then(|| each.name.clone())
        })
        .collect()
}

/// The issue's status, opening where its workflow lets it go.
pub fn moves_menu(
    id: &'static str,
    align: Align,
    detail: &IssueDetail,
    changing: bool,
    issues: &Entity<Issues>,
    colors: &Colors,
) -> AnyElement {
    let status = detail.issue.status.clone();
    if detail.moves.is_empty() || changing {
        return status_tag(&status, colors)
            .h_6()
            .px_2()
            .rounded_md()
            .when(changing, |this| this.opacity(0.6))
            .into_any_element();
    }
    let trigger = {
        let colors = colors.clone();
        let pressed = stage_color(status.stage, &colors).opacity(0.25);
        move |open: bool| {
            status_tag(&status, &colors)
                .h_6()
                .px_2()
                .rounded_md()
                .id(id)
                .debug_selector(move || id.into())
                .cursor_pointer()
                .when(open, |this| this.bg(pressed))
                .hover(move |this| this.bg(pressed))
                .child(Icon::new(IconName::ChevronDown).size_3())
        }
    };
    let (moves, key, issues) = (
        detail.moves.clone(),
        detail.issue.key.clone(),
        issues.clone(),
    );
    Popover::new(SharedString::from(format!("{id}-menu")))
        .align(align)
        .min_w(px(180.))
        .trigger(trigger)
        .menu(move |menu, _, cx| {
            let colors = cx.hoshi().clone();
            let names = move_names(&moves);
            menu.items(
                moves
                    .into_iter()
                    .zip(names)
                    .enumerate()
                    .map(|(index, (each, name))| {
                        let (issues, key, id) = (issues.clone(), key.clone(), each.id);
                        let option = MenuOption::new(("issue-move", index), each.to.name.clone())
                            .draw_label(div().flex().child(status_tag(&each.to, &colors)));
                        let option = match name {
                            Some(name) => option.description(name),
                            None => option,
                        };
                        option.on_select(move |_, cx| {
                            issues.update(cx, |issues, cx| {
                                issues
                                    .act(&key, IssueAction::Move { id: id.clone() }, cx)
                                    .detach()
                            })
                        })
                    }),
            )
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

#[cfg(test)]
mod tests {
    use super::move_names;
    use hoshi_core::{IssueMove, IssueStage, IssueStatus};

    #[test]
    fn a_move_is_named_only_beside_another_that_goes_to_the_same_status() {
        let to = |name: &str, status: &str| IssueMove {
            id: name.into(),
            name: name.into(),
            to: IssueStatus {
                name: status.into(),
                stage: IssueStage::Done,
            },
        };
        let moves = [
            to("Start", "In Progress"),
            to("Fixed", "Done"),
            to("Won't fix", "Done"),
        ];
        let names = move_names(&moves);
        let names: Vec<_> = names.iter().map(Option::as_deref).collect();
        assert_eq!(names, [None, Some("Fixed"), Some("Won't fix")]);
    }
}
