use super::SettingsView;
use super::forges::scope_chips;
use crate::m;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hoshi_core::CommandError;
use hoshi_ui::prelude::*;

const TOKENS_PAGE: &str = "https://id.atlassian.com/manage-profile/security/api-tokens";

pub(super) struct JiraForm {
    pub(super) open: bool,
    site: Entity<InputState>,
    email: Entity<InputState>,
    token: Entity<InputState>,
    pending: bool,
    error: Option<String>,
    _changes: Vec<Subscription>,
}

impl JiraForm {
    pub fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let site = cx.new(|cx| InputState::new(window, cx).placeholder("acme.atlassian.net"));
        let email = cx.new(|cx| InputState::new(window, cx).placeholder("you@example.com"));
        let token = cx.new(|cx| InputState::new(window, cx).masked(true));
        let changes = [&site, &email, &token]
            .map(|field| {
                cx.subscribe_in(
                    field,
                    window,
                    |this: &mut SettingsView, _, event, window, cx| match event {
                        InputEvent::Change => cx.notify(),
                        InputEvent::PressEnter { .. } => this.connect_jira(window, cx),
                        _ => {}
                    },
                )
            })
            .into();
        Self {
            open: false,
            site,
            email,
            token,
            pending: false,
            error: None,
            _changes: changes,
        }
    }

    fn values(&self, cx: &App) -> [String; 3] {
        [&self.site, &self.email, &self.token]
            .map(|field| field.read(cx).value().trim().to_string())
    }
}

fn connect_error_message(error: &CommandError) -> String {
    match error {
        CommandError::ForgeUnauthorized => m::jira_error_credentials(),
        CommandError::ForgeUnavailable => m::jira_error_site(),
        error => crate::issues::error_message(error),
    }
}

fn error_line(error: String, colors: &Colors) -> impl IntoElement + use<> {
    div()
        .flex()
        .items_start()
        .gap_1p5()
        .text_xs()
        .text_color(colors.destructive)
        .child(Icon::new(IconName::CircleAlert).size_3p5().flex_none())
        .child(error)
}

impl SettingsView {
    pub(super) fn jira(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.hoshi().clone();
        let account = self.workspace.read(cx).issues.read(cx).account().cloned();
        let form = &self.jira;
        let connected = account.is_some();
        let control = if let Some(account) = account {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(m::jira_signed_in(account.name, account.site)),
                )
                .child(
                    Button::new("jira-disconnect")
                        .label(m::forge_disconnect())
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .disabled(form.pending)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.disconnect_jira(window, cx)),
                        ),
                )
                .into_any_element()
        } else if form.open {
            div().into_any_element()
        } else {
            Button::new("jira-connect")
                .label(m::forge_connect())
                .variant(ButtonVariant::Outline)
                .size(ButtonSize::Sm)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.jira.open = true;
                    this.jira.site.update(cx, |site, cx| site.focus(window, cx));
                    cx.notify();
                }))
                .into_any_element()
        };
        SettingsGroup::new()
            .title(m::settings_issues())
            .child(
                SettingsRow::new(m::jira())
                    .description(m::jira_description())
                    .control(control)
                    .when(form.open && !connected, |row| {
                        row.child(self.jira_form(&colors, cx))
                    })
                    .when(connected, |row| {
                        row.children(
                            form.error
                                .clone()
                                .map(|error| div().mt_2().child(error_line(error, &colors))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn jira_form(&self, colors: &Colors, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let form = &self.jira;
        let ready = form.values(cx).iter().all(|value| !value.is_empty());
        let field = |label: String, input: &Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(label))
                .child(text_input(input))
        };
        div()
            .mt_3()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_1()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(
                        div()
                            .debug_selector(|| "jira-token-help".into())
                            .w_full()
                            .child(m::jira_token_help()),
                    )
                    .child(
                        div()
                            .id("jira-create-token")
                            .text_color(colors.foreground)
                            .underline()
                            .cursor_pointer()
                            .on_click(|_, _, cx| cx.open_url(TOKENS_PAGE))
                            .child(m::bitbucket_create_token()),
                    ),
            )
            .child(scope_chips(&hoshi_engine::JIRA_SCOPES, colors, cx))
            .child(
                div()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(m::jira_order_scopes()),
            )
            .child(scope_chips(&hoshi_engine::JIRA_ORDER_SCOPES, colors, cx))
            .child(field(m::jira_site(), &form.site))
            .child(field(m::bitbucket_email(), &form.email))
            .child(field(m::bitbucket_api_token(), &form.token))
            .children(form.error.clone().map(|error| error_line(error, colors)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("jira-cancel")
                            .label(m::cancel())
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .disabled(form.pending)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.jira.open = false;
                                this.jira.error = None;
                                this.forget_jira_token(window, cx);
                            })),
                    )
                    .child(
                        Button::new("jira-submit")
                            .label(if form.pending {
                                m::forge_checking()
                            } else {
                                m::forge_connect()
                            })
                            .size(ButtonSize::Sm)
                            .disabled(form.pending || !ready)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.connect_jira(window, cx)),
                            ),
                    ),
            )
    }

    fn forget_jira_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.jira
            .token
            .update(cx, |token, cx| token.set_value("", window, cx));
        cx.notify();
    }

    fn connect_jira(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let values = self.jira.values(cx);
        if self.jira.pending || values.iter().any(String::is_empty) {
            return;
        }
        let engine = self.workspace.read(cx).engine.clone();
        self.change_jira(window, cx, move || {
            let [site, email, token] = values;
            engine.connect_jira(&site, &email, &token).map(drop)
        });
    }

    fn disconnect_jira(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.workspace.read(cx).engine.clone();
        self.change_jira(window, cx, move || engine.disconnect_jira());
    }

    fn change_jira(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce() -> Result<(), CommandError> + Send + 'static,
    ) {
        self.jira.pending = true;
        self.jira.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let changed = cx.background_spawn(async move { change() }).await;
            this.update_in(cx, |this, window, cx| {
                this.jira.pending = false;
                match changed {
                    Ok(()) => {
                        this.jira.open = false;
                        this.forget_jira_token(window, cx);
                    }
                    Err(error) => this.jira.error = Some(connect_error_message(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
