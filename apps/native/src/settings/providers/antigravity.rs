//! Antigravity's Status row: signing in with Google, where the page shows a code to paste
//! back, and signing out.

use super::{status_detail, status_text};
use crate::m;
use crate::providers::ANTIGRAVITY;
use crate::settings::SettingsView;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use hoshi_core::{ProviderAccountStatus, ProviderSignIn, ProviderSignInFailure};
use hoshi_ui::prelude::*;

/// Antigravity's own fields on the providers page, and how its sign-in and sign-out go.
pub(in crate::settings) struct AntigravityFields {
    pub code: Entity<InputState>,
    /// The code went to `agy`, which is checking it.
    pub submitting: bool,
    /// The last code pasted wasn't one.
    pub code_rejected: bool,
    pub signing_out: bool,
    pub sign_out_failed: bool,
}

pub fn sign_in_failure(reason: &ProviderSignInFailure) -> String {
    match reason {
        ProviderSignInFailure::NotInstalled => m::antigravity_sign_in_not_installed(),
        ProviderSignInFailure::SpawnFailed => m::antigravity_sign_in_spawn_failed(),
        ProviderSignInFailure::Ended => m::antigravity_sign_in_ended(),
        other => crate::providers::sign_in_failure(other),
    }
}

fn tagged(selector: &'static str, control: impl IntoElement) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .child(control)
        .into_any_element()
}

impl SettingsView {
    pub(super) fn antigravity_status_row(&self, cx: &mut Context<Self>) -> SettingsRow {
        let workspace = self.workspace.read(cx);
        let status = workspace.providers.accounts.get(ANTIGRAVITY).copied();
        let binary = self
            .settings(cx)
            .providers
            .antigravity
            .binary_path
            .clone()
            .unwrap_or_else(m::antigravity_binary_placeholder);
        let enabled = self.provider_enabled(ANTIGRAVITY, cx);
        let (text, dot) = status_detail(ANTIGRAVITY, enabled, status, None, None, &binary);
        let row = SettingsRow::new(m::provider_status()).description(status_text(text, dot));
        if !enabled {
            return row;
        }
        let (control, notes) = self.antigravity_account_controls(status, cx);
        match control {
            Some(control) => row.control(control),
            None => row,
        }
        .children(notes)
    }

    /// Sign in with Google or sign out, and how a sign-in goes.
    fn antigravity_account_controls(
        &self,
        status: Option<ProviderAccountStatus>,
        cx: &mut Context<Self>,
    ) -> (Option<AnyElement>, Vec<AnyElement>) {
        let colors = cx.hoshi().clone();
        let sign_in = self
            .workspace
            .read(cx)
            .providers
            .sign_ins
            .get(ANTIGRAVITY)
            .cloned()
            .unwrap_or_default();
        let note = |text: String, tone: Hsla| {
            div()
                .mt_2()
                .text_xs()
                .text_color(tone)
                .child(text)
                .into_any_element()
        };
        let fields = &self.antigravity;
        match (&sign_in, status) {
            (ProviderSignIn::Starting, _) => (
                Some(
                    Button::new("antigravity-sign-in-starting")
                        .loading(true)
                        .label(m::antigravity_sign_in())
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .disabled(true)
                        .into_any_element(),
                ),
                vec![note(
                    m::antigravity_sign_in_starting(),
                    colors.muted_foreground,
                )],
            ),
            (ProviderSignIn::Waiting { url }, _) => {
                let url = url.clone();
                let waiting = div()
                    .mt_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(hoshi_ui::spinner(px(12.), colors.muted_foreground))
                    .child(m::antigravity_sign_in_waiting())
                    .child(
                        div()
                            .id("antigravity-sign-in-open")
                            .text_color(colors.link)
                            .cursor_pointer()
                            .hover(|style| style.underline())
                            .on_click(move |_, _, cx| cx.open_url(&url))
                            .child(m::codex_sign_in_open_again()),
                    )
                    .into_any_element();
                let code = div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().child(text_input(&fields.code)))
                    .child(tagged(
                        "antigravity-sign-in-confirm",
                        Button::new("antigravity-sign-in-confirm")
                            .label(m::antigravity_sign_in_confirm())
                            .size(ButtonSize::Sm)
                            .loading(fields.submitting)
                            .disabled(fields.submitting)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.submit_antigravity_code(cx)),
                            ),
                    ))
                    .into_any_element();
                let mut notes = vec![waiting, code];
                if fields.code_rejected {
                    notes.push(note(
                        m::antigravity_sign_in_code_rejected(),
                        colors.status_error,
                    ));
                }
                (
                    Some(tagged(
                        "antigravity-sign-in-cancel",
                        Button::new("antigravity-sign-in-cancel")
                            .label(m::codex_sign_in_cancel())
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.cancel_antigravity_sign_in(cx)),
                            ),
                    )),
                    notes,
                )
            }
            (_, Some(ProviderAccountStatus::Ready)) => (
                Some(tagged(
                    "antigravity-sign-out",
                    Button::new("antigravity-sign-out")
                        .label(m::codex_sign_out())
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .loading(fields.signing_out)
                        .disabled(fields.signing_out)
                        .on_click(cx.listener(|this, _, _, cx| this.sign_out_antigravity(cx))),
                )),
                fields
                    .sign_out_failed
                    .then(|| note(m::codex_sign_out_failed(), colors.status_error))
                    .into_iter()
                    .collect(),
            ),
            (_, Some(ProviderAccountStatus::SignedOut | ProviderAccountStatus::Unknown)) => {
                let failure = match &sign_in {
                    ProviderSignIn::Failed { reason } => {
                        Some(note(sign_in_failure(reason), colors.status_error))
                    }
                    _ => None,
                };
                (
                    Some(tagged(
                        "antigravity-sign-in",
                        Button::new("antigravity-sign-in")
                            .label(m::antigravity_sign_in())
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.sign_in_antigravity(window, cx)
                            })),
                    )),
                    failure.into_iter().collect(),
                )
            }
            _ => (None, Vec::new()),
        }
    }

    fn sign_in_antigravity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.antigravity.code_rejected = false;
        self.antigravity.submitting = false;
        self.antigravity
            .code
            .update(cx, |code, cx| code.set_value("", window, cx));
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_spawn(async move { engine.sign_in_antigravity() })
                .await;
            if let Ok(url) = started {
                this.update(cx, |_, cx| cx.open_url(&url)).ok();
            }
        })
        .detach();
    }

    /// Hands `agy` the code pasted in the field.
    pub(in crate::settings) fn submit_antigravity_code(&mut self, cx: &mut Context<Self>) {
        let code = self.antigravity.code.read(cx).value().trim().to_owned();
        if code.is_empty() || self.antigravity.submitting {
            return;
        }
        self.antigravity.submitting = true;
        self.antigravity.code_rejected = false;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let submitted = cx
                .background_spawn(async move { engine.submit_antigravity_code(&code) })
                .await;
            this.update(cx, |this, cx| {
                if submitted.is_err() {
                    this.antigravity.submitting = false;
                    this.antigravity.code_rejected = true;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_antigravity_sign_in(&mut self, cx: &mut Context<Self>) {
        self.antigravity.submitting = false;
        let engine = self.workspace.read(cx).engine.clone();
        cx.background_spawn(async move { engine.cancel_antigravity_sign_in() })
            .detach();
    }

    fn sign_out_antigravity(&mut self, cx: &mut Context<Self>) {
        if self.antigravity.signing_out {
            return;
        }
        self.antigravity.signing_out = true;
        self.antigravity.sign_out_failed = false;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let signed_out = cx
                .background_spawn(async move { engine.sign_out_antigravity() })
                .await;
            this.update(cx, |this, cx| {
                this.antigravity.signing_out = false;
                this.antigravity.sign_out_failed = signed_out.is_err();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
