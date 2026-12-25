//! What the comments of a pull request and of an issue are drawn with: people's messages one
//! under the other, with a place to answer at the end.

use super::pull_request::card;
use crate::m;
use gpui_kit::component::Selectable as _;
use gpui_kit::*;
use hoshi_ui::prelude::*;
use std::rc::Rc;

pub struct Message {
    /// Its own among those shown.
    pub id: SharedString,
    pub author: String,
    /// The signed-in account wrote it.
    pub mine: bool,
    /// Empty when it isn't known.
    pub created_at: String,
    /// After its author, such as who can read it.
    pub mark: Option<AnyElement>,
    /// Shown while the pointer is over the message.
    pub menu: Option<AnyElement>,
    pub body: AnyElement,
}

/// A conversation in its card. `foot` goes under a line, below its messages and `after` them.
pub fn conversation(
    head: Option<AnyElement>,
    messages: Vec<Message>,
    after: Vec<AnyElement>,
    foot: Option<AnyElement>,
    colors: &Colors,
) -> AnyElement {
    let now = chrono::Utc::now();
    let last = messages.len().saturating_sub(1);
    let messages: Vec<AnyElement> = messages
        .into_iter()
        .enumerate()
        .map(|(index, each)| message(each, index == last, now, colors))
        .collect();
    card(colors)
        .children(head)
        .child(
            div()
                .flex()
                .flex_col()
                .px_2p5()
                .pt_2p5()
                .pb_2()
                .children(messages),
        )
        .children(after)
        .children(foot.map(|foot| {
            div()
                .px_2p5()
                .py_2()
                .border_t_1()
                .border_color(colors.border.opacity(0.6))
                .child(foot)
        }))
        .into_any_element()
}

fn message(
    message: Message,
    last: bool,
    now: chrono::DateTime<chrono::Utc>,
    colors: &Colors,
) -> AnyElement {
    let group = message.id;
    let menu = message.menu.map(|menu| {
        div()
            .opacity(0.)
            .group_hover(group.clone(), |menu| menu.opacity(1.))
            .child(menu)
    });
    div()
        .group(group)
        .relative()
        .flex()
        .gap_2p5()
        .when(!last, |row| {
            row.pb_3().child(
                div()
                    .absolute()
                    .left(px(10.5))
                    .top(px(26.))
                    .bottom(px(2.))
                    .w(px(1.))
                    .bg(colors.border),
            )
        })
        .child(avatar(&message.author, message.mine, colors))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .h_5()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(message.author),
                        )
                        .children(message.mark)
                        .when(!message.created_at.is_empty(), |header| {
                            header.child(
                                div().text_color(colors.muted_foreground).child(
                                    crate::sections::relative_time(&message.created_at, now),
                                ),
                            )
                        })
                        .child(div().flex_1())
                        .children(menu),
                )
                .child(message.body),
        )
        .into_any_element()
}

/// A person's initials in a circle; the signed-in account's in its own color.
fn avatar(name: &str, mine: bool, colors: &Colors) -> AnyElement {
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    let (background, foreground) = if mine {
        (colors.primary, colors.primary_foreground)
    } else {
        (colors.secondary, colors.secondary_foreground)
    };
    div()
        .flex_none()
        .size(px(22.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(background)
        .text_color(foreground)
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .child(initials)
        .into_any_element()
}

/// What looks like a box to answer in, and opens the real one.
pub fn reply_prompt(
    id: &str,
    colors: &Colors,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id = format!("reply-{id}");
    let ring = colors.ring;
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .flex_1()
        .px_2p5()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.background.opacity(0.6))
        .text_color(colors.muted_foreground)
        .cursor_text()
        .hover(move |input| input.border_color(ring.opacity(0.6)))
        .on_click(on_click)
        .child(m::reply_to_thread())
}

pub type Chosen = Rc<dyn Fn(&mut Window, &mut App)>;

/// The ⋯ on the signed-in account's own comment. `edit` comes with its label.
pub fn comment_menu(
    id: &str,
    disabled: bool,
    edit: Option<(String, Chosen)>,
    delete: Option<Chosen>,
) -> AnyElement {
    let trigger = format!("comment-actions-{id}");
    let selector = trigger.clone();
    let menu = Popover::new(SharedString::from(format!("comment-menu-{id}")))
        .align(Align::End)
        .w(px(144.))
        .trigger(move |open| {
            Button::new(SharedString::from(trigger.clone()))
                .icon(IconName::Ellipsis)
                .size(ButtonSize::IconXs)
                .variant(ButtonVariant::Ghost)
                .selected(open)
                .tooltip(Tooltip::new(m::comment_actions()))
        })
        .menu(move |menu, _, _| {
            let edit = edit.clone().map(|(label, edit)| {
                MenuOption::new("comment-edit", label)
                    .disabled(disabled)
                    .on_select(move |window, cx| edit(window, cx))
            });
            let delete = delete.clone().map(|delete| {
                MenuOption::new("comment-delete", m::delete())
                    .disabled(disabled)
                    .destructive()
                    .on_select(move |window, cx| delete(window, cx))
            });
            menu.items(edit.into_iter().chain(delete))
        });
    div()
        .debug_selector(move || selector)
        .child(menu)
        .into_any_element()
}

/// Asks before a comment is deleted.
pub fn confirm_delete() -> ConfirmRequest {
    ConfirmRequest::new(m::delete_comment(), m::delete())
        .description(m::delete_comment_confirm())
        .cancel_label(m::cancel())
        .destructive()
        .icon(IconName::Trash)
}
