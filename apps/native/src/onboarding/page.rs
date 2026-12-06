//! The first-run page: the theme and language, the agents and the first projects, then one button to start.

use super::agent::{Setup, none_ready};
use crate::locale::{self, LANGUAGES, language_label};
use crate::look;
use crate::m;
use crate::providers::{ANTIGRAVITY, CODEX};
use crate::settings::appearance::{scheme_icon, scheme_label};
use crate::state::Workspace;
use crate::themes::appearance::ThemePreference;
use gpui_kit::component::Icon;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hoshi_core::{ProviderAccountStatus, ProviderSignIn};
use hoshi_engine::RecentFolder;
use hoshi_ui::assets::brand;
use hoshi_ui::prelude::*;
use std::collections::HashSet;

/// What the window does once the setup closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterExit {
    /// Opens the palette that clones or creates a folder.
    AddProject,
}

pub enum OnboardingEvent {
    Exit(Option<AfterExit>),
    ProjectAdded(String),
    /// Opens the settings of a provider over the page.
    OpenProviderSettings(&'static str),
}

pub struct Onboarding {
    pub(super) workspace: Entity<Workspace>,
    /// Whether the agents were checked since the setup opened.
    pub(super) checked: bool,
    pub(super) checking: bool,
    /// A check asked for while one ran, done once it ends.
    check_again: bool,
    /// The agents checked again on their own, as after turning one on.
    pub(super) rechecking: HashSet<&'static str>,
    /// The agent whose own setup shows under its row.
    pub(super) open: Option<&'static str>,
    /// Codex runs the user's own CLI rather than the one hoshi installs and signs in.
    pub(super) codex_cli: bool,
    pub(super) setup: Option<Setup>,
    /// The code Google's page shows, pasted to finish Antigravity's sign-in.
    pub(super) antigravity_code: Entity<InputState>,
    /// Counts the sign-ins asked for, cancelled or seen to change, so a code's answer only
    /// touches the sign-in it went to.
    pub(super) antigravity_attempt: u64,
    /// The page of the sign-in last seen waiting.
    antigravity_waiting: Option<String>,
    /// The attempt the pasted code went to, while it is handed over.
    pub(super) antigravity_submitted: Option<u64>,
    pub(super) antigravity_code_rejected: bool,
    /// The folders offered as projects; `None` while the agents' history is read.
    pub(super) folders: Option<Vec<RecentFolder>>,
    /// The offered folders to add, by path.
    pub(super) selected: HashSet<String>,
    /// Whether the user picked folders, which a later read then leaves alone.
    pub(super) picked: bool,
    pub(super) reviewing: bool,
    pub(super) adding: bool,
    pub(super) error: Option<String>,
    exited: bool,
    pub focus: FocusHandle,
    /// The page takes the focus back on its next frame, as after its terminal closes.
    pub(super) refocus: bool,
    /// The agents found installed, whose history a new one adds to.
    installed: HashSet<String>,
    pub(super) scan: Option<Task<()>>,
    _observe: Subscription,
    _code: Subscription,
}

impl EventEmitter<OnboardingEvent> for Onboarding {}

impl Onboarding {
    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&workspace, |this: &mut Self, workspace, cx| {
            let installed = installed_agents(workspace.read(cx));
            if this.checked && !installed.is_subset(&this.installed) {
                this.scan(cx);
            }
            this.installed = installed;
            this.see_antigravity_sign_in(cx);
            cx.notify();
        });
        let antigravity_code =
            cx.new(|cx| locale::input(m::antigravity_sign_in_code_placeholder, window, cx));
        let code = cx.subscribe(
            &antigravity_code,
            |this: &mut Self, _, event, cx| match event {
                InputEvent::PressEnter { .. } => this.submit_antigravity_code(cx),
                InputEvent::Change => {
                    this.antigravity_code_rejected = false;
                    cx.notify();
                }
                _ => {}
            },
        );
        let mut this = Self {
            workspace,
            checked: false,
            checking: false,
            check_again: false,
            rechecking: HashSet::new(),
            open: None,
            codex_cli: false,
            setup: None,
            antigravity_code,
            antigravity_attempt: 0,
            antigravity_waiting: None,
            antigravity_submitted: None,
            antigravity_code_rejected: false,
            folders: None,
            selected: HashSet::new(),
            picked: false,
            reviewing: false,
            adding: false,
            error: None,
            exited: false,
            focus: cx.focus_handle(),
            refocus: false,
            installed: HashSet::new(),
            scan: None,
            _observe: observe,
            _code: code,
        };
        crate::updates::provider::load_version(&this.workspace, cx);
        this.check(cx);
        this.scan(cx);
        this
    }

    pub fn exit(&mut self, then: Option<AfterExit>, cx: &mut Context<Self>) {
        if self.exited {
            return;
        }
        self.exited = true;
        self.close_setup(cx);
        cx.emit(OnboardingEvent::Exit(then));
    }

    /// Checks every agent, which runs each CLI and takes a few seconds.
    pub(super) fn check(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            self.check_again = true;
            return;
        }
        self.checking = true;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async move { engine.check_providers() })
                .await;
            this.update(cx, |this, cx| {
                this.workspace
                    .update(cx, |workspace, cx| receive_providers(workspace, status, cx));
                this.installed = installed_agents(this.workspace.read(cx));
                this.checking = false;
                this.checked = true;
                if std::mem::take(&mut this.check_again) {
                    this.check(cx);
                } else {
                    this.settle_setup(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Adds and enables the provider in the settings, then checks it again and reads the
    /// folders its history adds.
    pub(super) fn turn_on(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        let Some(known) = crate::providers::known(provider) else {
            return;
        };
        self.rechecking.insert(provider);
        let (engine, path, previous, next) = self.workspace.update(cx, |workspace, cx| {
            let previous = workspace.settings.clone();
            let (added, enabled) = (known.switches_mut)(&mut workspace.settings.providers);
            (*added, *enabled) = (true, true);
            cx.notify();
            (
                workspace.engine.clone(),
                workspace.settings_path.clone(),
                previous,
                hoshi_app::settings::Snapshot::of(&workspace.settings),
            )
        });
        cx.spawn(async move |this, cx| {
            let (status, models) = cx
                .background_spawn(async move {
                    if let Some(path) = path
                        && let Err(error) =
                            hoshi_app::apply_settings(&engine, &path, &previous, &next)
                    {
                        eprintln!("hoshi: could not save settings: {error}");
                    }
                    (engine.check_providers(), engine.provider_models())
                })
                .await;
            this.update(cx, |this, cx| {
                this.workspace.update(cx, |workspace, cx| {
                    workspace.models = models;
                    workspace.set_providers(status);
                    cx.notify();
                });
                this.rechecking.remove(provider);
                this.scan(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn sign_in_codex(&mut self, cx: &mut Context<Self>) {
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_spawn(async move { engine.sign_in(CODEX) })
                .await;
            if let Ok(url) = started
                && !url.is_empty()
            {
                this.update(cx, |_, cx| cx.open_url(&url)).ok();
            }
        })
        .detach();
    }

    pub(super) fn cancel_codex_sign_in(&mut self, cx: &mut Context<Self>) {
        let engine = self.workspace.read(cx).engine.clone();
        cx.background_spawn(async move { engine.cancel_sign_in(CODEX) })
            .detach();
    }

    pub(super) fn sign_in_antigravity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.antigravity_attempt += 1;
        self.antigravity_code_rejected = false;
        self.antigravity_submitted = None;
        self.antigravity_code
            .update(cx, |code, cx| code.set_value("", window, cx));
        let engine = self.workspace.read(cx).engine.clone();
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_spawn(async move { engine.sign_in(ANTIGRAVITY) })
                .await;
            if let Ok(url) = started
                && !url.is_empty()
            {
                this.update(cx, |_, cx| cx.open_url(&url)).ok();
            }
        })
        .detach();
    }

    fn antigravity_waiting_url(&self, cx: &App) -> Option<String> {
        match self.workspace.read(cx).providers.sign_ins.get(ANTIGRAVITY) {
            Some(ProviderSignIn::Waiting { url, .. }) => Some(url.clone()),
            _ => None,
        }
    }

    fn antigravity_waiting_attempt(&self, cx: &App) -> Option<u64> {
        match self.workspace.read(cx).providers.sign_ins.get(ANTIGRAVITY) {
            Some(ProviderSignIn::Waiting { attempt, .. }) => Some(*attempt),
            _ => None,
        }
    }

    /// Starts a new attempt once the sign-in stops waiting or another one waits.
    fn see_antigravity_sign_in(&mut self, cx: &App) {
        let waiting = self.antigravity_waiting_url(cx);
        if waiting.is_none() || waiting != self.antigravity_waiting {
            self.antigravity_attempt += 1;
            self.antigravity_waiting = waiting;
        }
    }

    /// Whether the pasted code is being handed to the sign-in that still waits for it.
    pub(super) fn antigravity_submitting(&self, cx: &App) -> bool {
        self.antigravity_submitted == Some(self.antigravity_attempt)
            && self.antigravity_waiting_url(cx).is_some()
    }

    /// Hands `agy` the code pasted in the field.
    pub(super) fn submit_antigravity_code(&mut self, cx: &mut Context<Self>) {
        let code = self.antigravity_code.read(cx).value().trim().to_owned();
        if code.is_empty() || self.antigravity_submitting(cx) {
            return;
        }
        self.see_antigravity_sign_in(cx);
        let Some(sign_in) = self.antigravity_waiting_attempt(cx) else {
            return;
        };
        let attempt = self.antigravity_attempt;
        self.antigravity_submitted = Some(attempt);
        self.antigravity_code_rejected = false;
        cx.notify();
        let engine = self.workspace.read(cx).engine.clone();
        let submitted =
            cx.background_spawn(
                async move { engine.submit_sign_in_code(ANTIGRAVITY, sign_in, &code) },
            );
        cx.spawn(async move |this, cx| {
            let submitted = submitted.await;
            this.update(cx, |this, cx| {
                if this.antigravity_attempt != attempt {
                    return;
                }
                if submitted.is_err() {
                    this.antigravity_submitted = None;
                    this.antigravity_code_rejected = true;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn cancel_antigravity_sign_in(&mut self, cx: &mut Context<Self>) {
        self.antigravity_attempt += 1;
        self.antigravity_submitted = None;
        self.antigravity_code_rejected = false;
        let engine = self.workspace.read(cx).engine.clone();
        cx.background_spawn(async move { engine.cancel_sign_in(ANTIGRAVITY) })
            .detach();
        cx.notify();
    }

    fn agent_ready(&self, cx: &App) -> bool {
        !none_ready(self.agents(cx).into_iter().map(|(_, state)| state))
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
        let in_code = self
            .antigravity_code
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        match event.keystroke.key.as_str() {
            "escape" if !self.adding => self.exit(None, cx),
            "enter" if !in_code && self.agent_ready(cx) => self.start(None, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn general_band(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.hoshi().clone();
        let rows = div()
            .flex()
            .flex_col()
            .child(self.theme_row(&colors, cx))
            .child(self.language_row(&colors, cx));
        band(m::onboarding_band_general(), rows, &colors)
    }

    fn theme_row(&self, colors: &Colors, cx: &mut Context<Self>) -> Div {
        let preference = look::appearance(cx).preference;
        let options = [
            ThemePreference::System,
            ThemePreference::Light,
            ThemePreference::Dark,
        ]
        .map(|option| {
            let selected = option == preference;
            let (hover_bg, hover_fg) = (colors.muted.opacity(0.5), colors.foreground);
            div()
                .id(SharedString::from(format!("onboarding-theme-{option:?}")))
                .debug_selector(move || format!("onboarding-theme-{option:?}"))
                .flex()
                .items_center()
                .gap_1p5()
                .px_2p5()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .map(|this| {
                    if selected {
                        this.bg(colors.muted)
                            .text_color(colors.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    } else {
                        this.text_color(colors.muted_foreground)
                            .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                    }
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    look::update(cx, |appearance| appearance.preference = option);
                    cx.notify();
                }))
                .child(Icon::new(scheme_icon(option)).size_3p5())
                .child(scheme_label(option))
        });
        let segments = div()
            .flex()
            .gap(px(2.))
            .p(px(2.))
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .children(options);
        setting_row(IconName::Palette, m::onboarding_theme(), segments, colors)
    }

    fn language_row(&self, colors: &Colors, cx: &mut Context<Self>) -> Div {
        let language = self.workspace.read(cx).settings.general.language;
        let select = Select::new("onboarding-language", language_label(language))
            .align(Align::End)
            .options(LANGUAGES.map(|option| {
                let workspace = self.workspace.clone();
                SelectOption::new(
                    SharedString::from(format!("onboarding-language-{option:?}")),
                    language_label(option),
                    option == language,
                )
                .on_select(move |_, cx| {
                    workspace.update(cx, |workspace, cx| workspace.set_language(option, cx));
                })
            }));
        setting_row(IconName::Languages, m::language(), select, colors)
    }

    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let colors = cx.hoshi().clone();
        let ready = self.agent_ready(cx);
        let count = self.to_add().len();
        let leading = if ready {
            Button::new("onboarding-skip")
                .label(m::onboarding_skip())
                .variant(ButtonVariant::Ghost)
                .disabled(self.adding)
                .suffix(Kbd::new("Esc"))
                .on_click(cx.listener(|this, _, _, cx| this.exit(None, cx)))
        } else {
            Button::new("onboarding-start-without-agent")
                .label(m::onboarding_start_without_agent())
                .variant(ButtonVariant::Ghost)
                .disabled(self.adding)
                .on_click(cx.listener(|this, _, _, cx| this.start(None, cx)))
        };
        let label = if self.adding {
            m::onboarding_starting()
        } else if count > 0 {
            m::onboarding_start_adding(count)
        } else {
            m::onboarding_start()
        };
        let start = Button::new("onboarding-start")
            .label(label)
            .disabled(!ready || self.adding)
            .loading(self.adding)
            .when(ready && !self.adding, |this| this.suffix(Kbd::new("↵")))
            .on_click(cx.listener(|this, _, _, cx| this.start(None, cx)));
        div()
            .mt_6()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(leading)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(!ready, |this| {
                        this.child(
                            div()
                                .debug_selector(|| "onboarding-needs-agent".into())
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(m::onboarding_needs_agent()),
                        )
                    })
                    .child(start),
            )
    }
}

impl Render for Onboarding {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.refocus) {
            window.focus(&self.focus, cx);
        }
        let colors = cx.hoshi().clone();
        let header = div()
            .child(
                svg()
                    .path(brand::MARK)
                    .size_6()
                    .text_color(colors.foreground),
            )
            .child(
                div()
                    .mt_5()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(m::onboarding_welcome_title()),
            )
            .child(
                div()
                    .mt_1p5()
                    .text_sm()
                    .text_color(colors.muted_foreground)
                    .child(m::onboarding_tagline()),
            );
        div()
            .id("onboarding")
            .track_focus(&self.focus)
            .key_context("Onboarding")
            .on_key_down(cx.listener(|this, event, window, cx| this.on_key(event, window, cx)))
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .mx_auto()
                    .w_full()
                    .max_w(px(640.))
                    .px_6()
                    .pt_12()
                    .pb_10()
                    .child(header)
                    .child(
                        div()
                            .mt_10()
                            .border_t_1()
                            .border_color(colors.border)
                            .child(self.general_band(cx))
                            .child(self.agents_band(cx))
                            .child(self.projects_band(cx)),
                    )
                    .child(self.footer(cx)),
            )
    }
}

/// One part of the page: its name on the left, its rows on the right.
pub(super) fn band(title: String, content: impl IntoElement, colors: &Colors) -> AnyElement {
    div()
        .flex()
        .gap(px(40.))
        .py_2p5()
        .border_b_1()
        .border_color(colors.border)
        .child(
            div()
                .flex_none()
                .w(px(96.))
                .h(px(40.))
                .flex()
                .items_center()
                .text_sm()
                .text_color(colors.muted_foreground)
                .child(title),
        )
        .child(div().flex_1().min_w_0().child(content))
        .into_any_element()
}

fn setting_row(icon: IconName, title: String, control: impl IntoElement, colors: &Colors) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .min_h(px(40.))
        .child(row_icon(
            Icon::new(icon).size_4().text_color(colors.muted_foreground),
        ))
        .child(
            div()
                .flex_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(title),
        )
        .child(control)
}

/// The column every row's icon, logo or checkbox sits in, so names line up down the page.
pub(super) fn row_icon(child: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size_5()
        .child(child)
}

/// The agents whose CLI is on this computer, signed in or not.
fn installed_agents(workspace: &Workspace) -> HashSet<String> {
    let providers = &workspace.providers;
    providers
        .accounts
        .iter()
        .filter(|(_, account)| {
            matches!(
                account,
                ProviderAccountStatus::Ready | ProviderAccountStatus::SignedOut
            )
        })
        .map(|(provider, _)| provider.clone())
        .chain(
            providers
                .versions
                .iter()
                .filter(|(_, version)| version.installed.is_some())
                .map(|(provider, _)| provider.clone()),
        )
        .collect()
}

/// Takes a fresh check of the providers, reading their models again when one was installed.
fn receive_providers(
    workspace: &mut Workspace,
    status: hoshi_engine::ProvidersStatus,
    cx: &mut Context<Workspace>,
) {
    let installed = status.accounts.iter().any(|(provider, account)| {
        *account != ProviderAccountStatus::NotInstalled
            && workspace.providers.accounts.get(provider)
                == Some(&ProviderAccountStatus::NotInstalled)
    });
    if workspace.set_providers(status) && installed {
        workspace.reload_models(cx);
    }
    cx.notify();
}
