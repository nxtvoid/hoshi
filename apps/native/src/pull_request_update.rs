//! News on a pull request or an issue the thread watches, which woke its agent: one line that
//! opens to what the agent was told.

use crate::m;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hoshi_core::{IssueUpdate, PullRequestUpdate};
use hoshi_ui::assets::IconName;
use hoshi_ui::prelude::{Colors, PressSelectsNothing as _};

/// What changed, in a few words: "checks failed, 2 new comments".
pub fn update_summary(update: &PullRequestUpdate) -> String {
    let mut parts = Vec::new();
    if !update.failed_checks.is_empty() {
        parts.push(m::pr_update_checks_failed());
    }
    if update.checks_passed {
        parts.push(m::pr_update_checks_passed());
    }
    if update.checks_skipped {
        parts.push(m::pr_update_checks_skipped());
    }
    if update.comments > 0 {
        parts.push(m::pr_update_comments(update.comments as usize));
    }
    if update.conflicting {
        parts.push(m::pr_update_conflicting());
    }
    if update.closed {
        parts.push(m::pr_update_closed());
    }
    if update.stopped && !update.closed {
        parts.push(m::pr_update_stopped());
    }
    parts.join(", ")
}

pub fn pull_request_update_row(
    id: &str,
    update: &PullRequestUpdate,
    text: &str,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    colors: &Colors,
) -> AnyElement {
    let news = News {
        selector: format!("pr-update-{id}"),
        about: format!("#{}", update.number),
        summary: update_summary(update),
        alarming: !update.failed_checks.is_empty() || update.conflicting,
        text,
    };
    news_row(news, open, on_toggle, colors)
}

pub fn issue_update_row(
    id: &str,
    update: &IssueUpdate,
    text: &str,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    colors: &Colors,
) -> AnyElement {
    let news = News {
        selector: format!("issue-update-{id}"),
        about: update.key.clone(),
        summary: issue_update_summary(update),
        alarming: false,
        text,
    };
    news_row(news, open, on_toggle, colors)
}

fn issue_update_summary(update: &IssueUpdate) -> String {
    let mut parts = Vec::new();
    if update.comments > 0 {
        parts.push(m::pr_update_comments(update.comments as usize));
    }
    if update.gone {
        parts.push(m::issue_update_gone());
    } else if update.stopped {
        parts.push(m::pr_update_stopped());
    }
    parts.join(", ")
}

struct News<'a> {
    selector: String,
    about: String,
    summary: String,
    alarming: bool,
    /// What the agent was told.
    text: &'a str,
}

fn news_row(
    news: News,
    open: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    colors: &Colors,
) -> AnyElement {
    let News {
        selector,
        about,
        summary,
        alarming,
        text,
    } = news;
    let foreground = colors.foreground;
    let text_selector = format!("{selector}-text");
    let line = div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex()
        .min_h_6()
        .items_center()
        .gap_2()
        .rounded_md()
        .text_sm()
        .text_color(colors.muted_foreground)
        .cursor_pointer()
        .hover(move |line| line.text_color(foreground))
        .press_selects_nothing()
        .on_click(on_toggle)
        .child(
            Icon::new(if alarming {
                IconName::CircleAlert
            } else {
                IconName::Eye
            })
            .size_4()
            .flex_none()
            .when(alarming, |icon| icon.text_color(colors.status_error)),
        )
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.foreground)
                .child(about),
        )
        .child(div().min_w_0().truncate().child(summary))
        .child(
            Icon::new(IconName::ChevronRight)
                .size_3p5()
                .flex_none()
                .when(open, |icon| {
                    icon.transform(Transformation::rotate(percentage(0.25)))
                }),
        );
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(line)
        .when(open, |row| {
            row.child(
                div()
                    .debug_selector(move || text_selector)
                    .ml_2()
                    .pl_4()
                    .border_l_1()
                    .border_color(colors.border)
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(text.to_owned()),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{issue_update_summary, update_summary};
    use hoshi_core::{IssueUpdate, PullRequestUpdate};

    #[test]
    fn an_issue_summary_names_what_changed() {
        let mut update = IssueUpdate {
            key: "SHOP-142".into(),
            comments: 2,
            gone: false,
            stopped: true,
        };
        assert_eq!(
            issue_update_summary(&update),
            "2 new comments, stopped watching"
        );
        update.comments = 0;
        update.gone = true;
        assert_eq!(
            issue_update_summary(&update),
            "no longer visible, stopped watching"
        );
    }

    #[test]
    fn a_summary_names_what_changed() {
        let update = PullRequestUpdate {
            number: 7,
            failed_checks: vec!["build".into()],
            checks_passed: false,
            checks_skipped: false,
            comments: 2,
            conflicting: true,
            closed: false,
            stopped: true,
        };
        assert_eq!(
            update_summary(&update),
            "checks failed, 2 new comments, conflicts with its base, stopped watching"
        );
        let closed = PullRequestUpdate {
            comments: 1,
            closed: true,
            stopped: true,
            failed_checks: Vec::new(),
            conflicting: false,
            ..update
        };
        assert_eq!(
            update_summary(&closed),
            "1 new comment, closed, stopped watching"
        );
        let skipped = PullRequestUpdate {
            checks_skipped: true,
            ..PullRequestUpdate::default()
        };
        assert_eq!(update_summary(&skipped), "all checks skipped");
    }
}
