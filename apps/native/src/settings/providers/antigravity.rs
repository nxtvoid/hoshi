//! Antigravity's sign-in: the method `agy` reaches Gemini with and the key or Google Cloud
//! project it needs, signing in with Google, where the page shows a code to paste back, and
//! signing out.

use super::{status_detail, status_text, tagged};
use crate::m;
use crate::providers::ANTIGRAVITY;
use crate::settings::SettingsView;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hoshi_core::{
    AntigravitySettings, AntigravitySignInMethod, ProviderAccountStatus, ProviderSignIn,
    ProviderSignInFailure,
};
use hoshi_ui::prelude::*;

const METHODS: [AntigravitySignInMethod; 4] = [
    AntigravitySignInMethod::GoogleAccount,
    AntigravitySignInMethod::GeminiEnterprise,
    AntigravitySignInMethod::GeminiApiKey,
    AntigravitySignInMethod::AgentPlatform,
];

/// Antigravity's own fields on the providers page, and how its sign-in and sign-out go.
pub(in crate::settings) struct AntigravityFields {
    pub code: Entity<InputState>,
    pub api_key: Entity<InputState>,
    pub gcp_project: Entity<InputState>,
    pub gcp_location: Entity<InputState>,
    /// Whether an API key is saved; `None` until read.
    pub key_saved: Option<bool>,
    pub saving_key: bool,
    /// What the credential store failed to do with the key.
    pub key_error: Option<KeyError>,
    /// Counts key writes, so a read that started before one doesn't overwrite its result.
    pub key_op: u64,
    /// The sign-in was asked for and hasn't started yet.
    pub starting_sign_in: bool,
    /// Counts sign-ins asked for and cancelled, so a cancelled one opens no page and a code's
    /// answer only touches the sign-in it went to.
    pub sign_in_attempt: u64,
    /// The engine's sign-in attempt a code went to, which `agy` is checking.
    pub submitting: Option<u64>,
    /// The engine's sign-in attempt that refused the last code pasted.
    pub code_rejected: Option<u64>,
    pub signing_out: bool,
    pub sign_out_failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::settings) enum KeyError {
    Save,
    Remove,
}

pub fn sign_in_failure(reason: &ProviderSignInFailure) -> String {
    match reason {
        ProviderSignInFailure::NotInstalled => m::antigravity_sign_in_not_installed(),
        ProviderSignInFailure::SpawnFailed => m::antigravity_sign_in_spawn_failed(),
        ProviderSignInFailure::Ended => m::antigravity_sign_in_ended(),
        other => crate::providers::sign_in_failure(other),
    }
}

fn method_label(method: AntigravitySignInMethod) -> String {
    match method {
        AntigravitySignInMethod::GoogleAccount => m::antigravity_method_google_account(),
        AntigravitySignInMethod::GeminiEnterprise => m::antigravity_method_gemini_enterprise(),
        AntigravitySignInMethod::GeminiApiKey => m::antigravity_method_gemini_api_key(),
        AntigravitySignInMethod::AgentPlatform => m::antigravity_method_agent_platform(),
    }
}

fn method_description(method: AntigravitySignInMethod) -> String {
    match method {
        AntigravitySignInMethod::GoogleAccount => {
            m::antigravity_method_google_account_description()
        }
        AntigravitySignInMethod::GeminiEnterprise => {
            m::antigravity_method_gemini_enterprise_description()
        }
        AntigravitySignInMethod::GeminiApiKey => m::antigravity_method_gemini_api_key_description(),
        AntigravitySignInMethod::AgentPlatform => {
            m::antigravity_method_agent_platform_description()
        }
    }
}

/// Whether the settings name both a Google Cloud project and its region.
fn gcp_given(settings: &AntigravitySettings) -> bool {
    let given = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    given(&settings.gcp_project) && given(&settings.gcp_location)
}

/// What the Status row says for a method that doesn't sign in with Google alone, when it
/// differs from any provider's.
pub(super) fn method_status(
    settings: &AntigravitySettings,
    status: Option<ProviderAccountStatus>,
    key_saved: Option<bool>,
) -> Option<(String, Option<Status>)> {
    let method = settings.sign_in;
    match status? {
        ProviderAccountStatus::Ready => match method {
            AntigravitySignInMethod::GeminiApiKey => Some((m::provider_status_api_key(), None)),
            AntigravitySignInMethod::AgentPlatform if key_saved == Some(true) => {
                Some((m::provider_status_api_key(), None))
            }
            AntigravitySignInMethod::AgentPlatform => {
                Some((m::antigravity_status_default_credentials(), None))
            }
            _ => None,
        },
        ProviderAccountStatus::SignedOut => {
            let text = match method {
                AntigravitySignInMethod::GoogleAccount => return None,
                AntigravitySignInMethod::GeminiEnterprise if gcp_given(settings) => return None,
                AntigravitySignInMethod::GeminiEnterprise => m::antigravity_status_needs_gcp(),
                AntigravitySignInMethod::GeminiApiKey => m::antigravity_status_needs_key(),
                AntigravitySignInMethod::AgentPlatform => m::antigravity_status_needs_key_or_gcp(),
            };
            Some((text, Some(Status::Waiting)))
        }
        _ => None,
    }
}

impl SettingsView {
    /// The rows above Status: how `agy` reaches Gemini, and the key or project that needs.
    pub(super) fn antigravity_sign_in_rows(&self, cx: &mut Context<Self>) -> Vec<SettingsRow> {
        if !self.provider_enabled(ANTIGRAVITY, cx) {
            return Vec::new();
        }
        let current = self.settings(cx).providers.antigravity.sign_in;
        let options = METHODS.map(|method| {
            let this = cx.weak_entity();
            SelectOption::new(
                SharedString::from(format!("antigravity-sign-in-{method:?}")),
                method_label(method),
                method == current,
            )
            .description(method_description(method))
            .on_select(move |_, cx| {
                this.update(cx, |this, cx| {
                    if method != current {
                        this.cancel_antigravity_sign_in(cx);
                    }
                    this.change(cx, |settings| {
                        settings.providers.antigravity.sign_in = method
                    });
                    this.load_antigravity_api_key(cx);
                })
                .ok();
            })
        });
        let mut rows = vec![
            SettingsRow::new(m::antigravity_sign_in_method())
                .description(m::antigravity_sign_in_method_description())
                .control(
                    Select::new("antigravity-sign-in-method", method_label(current))
                        .align(Align::End)
                        .menu_width(px(288.))
                        .options(options),
                ),
        ];
        if current.uses_api_key() {
            rows.push(self.antigravity_api_key_row(current, cx));
        }
        if current.uses_gcp_project() {
            let fields = &self.antigravity;
            rows.push(
                SettingsRow::new(m::antigravity_gcp_project())
                    .description(if current == AntigravitySignInMethod::GeminiEnterprise {
                        m::antigravity_gcp_enterprise_description()
                    } else {
                        m::antigravity_gcp_agent_platform_description()
                    })
                    .child(
                        div()
                            .mt_3()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(div().flex_1().child(text_input(&fields.gcp_project)))
                            .child(div().w(px(160.)).child(text_input(&fields.gcp_location))),
                    ),
            );
        }
        rows
    }

    fn antigravity_api_key_row(
        &self,
        method: AntigravitySignInMethod,
        cx: &mut Context<Self>,
    ) -> SettingsRow {
        let colors = cx.hoshi().clone();
        let fields = &self.antigravity;
        let saved = fields.key_saved == Some(true);
        let typed = !fields.api_key.read(cx).value().trim().is_empty();
        let note = |text: String, tone: Hsla| div().mt_2().text_xs().text_color(tone).child(text);
        SettingsRow::new(m::antigravity_api_key())
            .description(if method == AntigravitySignInMethod::AgentPlatform {
                m::antigravity_agent_platform_key_description()
            } else {
                m::antigravity_api_key_description()
            })
            .child(
                div()
                    .mt_3()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().flex_1().child(text_input(&fields.api_key)))
                    .child(tagged(
                        "antigravity-api-key-save",
                        Button::new("antigravity-api-key-save")
                            .label(m::save())
                            .size(ButtonSize::Sm)
                            .loading(fields.saving_key)
                            .disabled(!typed || fields.saving_key)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.save_antigravity_api_key(cx)),
                            ),
                    ))
                    .when(saved, |this| {
                        this.child(tagged(
                            "antigravity-api-key-remove",
                            Button::new("antigravity-api-key-remove")
                                .label(m::antigravity_api_key_remove())
                                .variant(ButtonVariant::Ghost)
                                .size(ButtonSize::Sm)
                                .disabled(fields.saving_key)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store_antigravity_api_key(None, cx)
                                })),
                        ))
                    }),
            )
            .when(saved, |row| {
                row.child(note(
                    m::antigravity_api_key_saved_placeholder(),
                    colors.muted_foreground,
                ))
            })
            .when_some(fields.key_error, |row, error| {
                row.child(note(
                    match error {
                        KeyError::Save => m::antigravity_api_key_save_failed(),
                        KeyError::Remove => m::antigravity_api_key_remove_failed(),
                    },
                    colors.status_error,
                ))
            })
    }

    pub(super) fn antigravity_status_row(&self, cx: &mut Context<Self>) -> SettingsRow {
        let workspace = self.workspace.read(cx);
        let status = workspace.providers.accounts.get(ANTIGRAVITY).copied();
        let settings = self.settings(cx).providers.antigravity.clone();
        let binary = settings
            .binary_path
            .clone()
            .unwrap_or_else(m::antigravity_binary_placeholder);
        let enabled = self.provider_enabled(ANTIGRAVITY, cx);
        let (text, dot) = enabled
            .then(|| method_status(&settings, status, self.antigravity.key_saved))
            .flatten()
            .unwrap_or_else(|| match status {
                Some(ProviderAccountStatus::NotInstalled)
                    if enabled && settings.binary_path.is_none() =>
                {
                    (m::provider_status_not_installed(), Some(Status::Waiting))
                }
                _ => status_detail(ANTIGRAVITY, enabled, status, None, None, &binary),
            });
        let row = SettingsRow::new(m::provider_status()).description(status_text(text, dot));
        let method = settings.sign_in;
        let signs_in = match method {
            AntigravitySignInMethod::GoogleAccount => true,
            AntigravitySignInMethod::GeminiEnterprise => gcp_given(&settings),
            _ => false,
        };
        if !enabled || !signs_in {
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
            (
                ProviderSignIn::Waiting {
                    url,
                    asks_for_code,
                    attempt,
                },
                _,
            ) => {
                let (url, asks_for_code) = (url.clone(), *asks_for_code);
                let submitting = fields.submitting == Some(*attempt);
                let waiting = div()
                    .mt_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(hoshi_ui::spinner(px(12.), colors.muted_foreground))
                    .child(if asks_for_code {
                        m::antigravity_sign_in_waiting()
                    } else {
                        m::antigravity_sign_in_waiting_browser()
                    })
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
                let mut notes = vec![waiting];
                if asks_for_code {
                    notes.push(
                        div()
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
                                    .loading(submitting)
                                    .disabled(
                                        submitting
                                            || fields.code.read(cx).value().trim().is_empty(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_antigravity_code(cx)
                                    })),
                            ))
                            .into_any_element(),
                    );
                }
                if asks_for_code && fields.code_rejected == Some(*attempt) {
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
                            .disabled(fields.starting_sign_in)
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

    pub(in crate::settings) fn sign_in_antigravity(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.antigravity.starting_sign_in {
            return;
        }
        self.antigravity.starting_sign_in = true;
        self.antigravity.sign_in_attempt += 1;
        let attempt = self.antigravity.sign_in_attempt;
        self.antigravity.code_rejected = None;
        self.antigravity.submitting = None;
        self.antigravity
            .code
            .update(cx, |code, cx| code.set_value("", window, cx));
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_spawn(async move { engine.sign_in(ANTIGRAVITY) })
                .await;
            this.update(cx, |this, cx| {
                this.antigravity.starting_sign_in = false;
                if let Ok(url) = started
                    && !url.is_empty()
                    && this.antigravity.sign_in_attempt == attempt
                {
                    cx.open_url(&url);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Hands `agy` the code pasted in the field.
    pub(in crate::settings) fn submit_antigravity_code(&mut self, cx: &mut Context<Self>) {
        let code = self.antigravity.code.read(cx).value().trim().to_owned();
        if code.is_empty() {
            return;
        }
        let Some(ProviderSignIn::Waiting {
            attempt: sign_in, ..
        }) = self.workspace.read(cx).providers.sign_ins.get(ANTIGRAVITY)
        else {
            return;
        };
        let sign_in = *sign_in;
        if self.antigravity.submitting == Some(sign_in) {
            return;
        }
        self.antigravity.submitting = Some(sign_in);
        self.antigravity.code_rejected = None;
        cx.notify();
        let attempt = self.antigravity.sign_in_attempt;
        let engine = self.workspace.read(cx).engine.clone();
        let submitted =
            cx.background_spawn(
                async move { engine.submit_sign_in_code(ANTIGRAVITY, sign_in, &code) },
            );
        cx.spawn(async move |this, cx| {
            let submitted = submitted.await;
            this.update(cx, |this, cx| {
                if this.antigravity.sign_in_attempt != attempt {
                    return;
                }
                if submitted.is_err() && this.antigravity.submitting == Some(sign_in) {
                    this.antigravity.submitting = None;
                    this.antigravity.code_rejected = Some(sign_in);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reads whether an API key is saved, once the method uses one.
    pub(in crate::settings) fn load_antigravity_api_key(&mut self, cx: &mut Context<Self>) {
        let uses_key = self
            .settings(cx)
            .providers
            .antigravity
            .sign_in
            .uses_api_key();
        if !uses_key || self.antigravity.key_saved.is_some() || self.antigravity.saving_key {
            return;
        }
        let engine = self.workspace.read(cx).engine.clone();
        let op = self.antigravity.key_op;
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move { engine.antigravity_api_key_saved() })
                .await;
            this.update(cx, |this, cx| {
                if this.antigravity.key_op == op {
                    this.antigravity.key_saved = Some(saved);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Keeps the key typed in the field.
    pub(in crate::settings) fn save_antigravity_api_key(&mut self, cx: &mut Context<Self>) {
        let key = self.antigravity.api_key.read(cx).value().trim().to_owned();
        if !key.is_empty() {
            self.store_antigravity_api_key(Some(key), cx);
        }
    }

    /// Keeps `key` in the system's credential store, or forgets the saved one for `None`.
    fn store_antigravity_api_key(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        if self.antigravity.saving_key {
            return;
        }
        self.antigravity.saving_key = true;
        self.antigravity.key_error = None;
        self.antigravity.key_op += 1;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        let workspace = self.workspace.downgrade();
        let saving = key.clone();
        cx.spawn(async move |this, cx| {
            let stored = cx
                .background_spawn(async move { engine.set_antigravity_api_key(key.as_deref()) })
                .await;
            if stored.is_ok() {
                workspace
                    .update(cx, |workspace, cx| workspace.reload_models(cx))
                    .ok();
            }
            this.update_in(cx, |this, window, cx| {
                this.antigravity.saving_key = false;
                match stored {
                    Ok(()) => {
                        this.antigravity.key_saved = Some(saving.is_some());
                        let field = &this.antigravity.api_key;
                        if let Some(saved) = saving
                            && field.read(cx).value().trim() == saved
                        {
                            field.update(cx, |field, cx| field.set_value("", window, cx));
                        }
                    }
                    Err(_) => {
                        this.antigravity.key_error = Some(if saving.is_some() {
                            KeyError::Save
                        } else {
                            KeyError::Remove
                        });
                        this.load_antigravity_api_key(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(in crate::settings) fn cancel_antigravity_sign_in(&mut self, cx: &mut Context<Self>) {
        self.antigravity.sign_in_attempt += 1;
        self.antigravity.submitting = None;
        self.antigravity.code_rejected = None;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        cx.background_spawn(async move { engine.cancel_sign_in(ANTIGRAVITY) })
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
                .background_spawn(async move { engine.sign_out(ANTIGRAVITY) })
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
