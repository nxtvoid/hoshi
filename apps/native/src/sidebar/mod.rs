pub(crate) mod cards;
mod prefs;
mod project_settings;
mod snooze;
#[cfg(test)]
mod ui_tests;
mod worktree_setup;

mod actions;
mod heading;
mod menus;
pub(crate) use menus::thread_menu;
mod rail_view;
mod thread_list;
mod thread_row;

use crate::drafts;
use crate::m;
use crate::palette;
use crate::sections::{
    self, Filter, Query, Section, SectionId, Seen, Signal, Sort, View, inbox_sections,
    relative_time, sidebar_sections, signals_by_project,
};
use crate::state::Workspace;
use crate::updates::UpdatesButton;
use cards::{CardTarget, Cards, anchor};
use chrono::{DateTime, Utc};
use gpui_kit::component::Selectable as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hoshi_core::{
    ChecksState, Command, CommandError, Project, PullRequest, PullRequestState, Thread,
    ThreadStatus, is_snoozed, shows_woke, snooze_left,
};
use hoshi_ui::assets::brand;
use hoshi_ui::prelude::*;
use hoshi_ui::theme::Colors;
use prefs::Prefs;
use snooze::{CustomSnoozeForm, snooze_menu};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use worktree_setup::{WorktreeSetupEvent, WorktreeSetupForm};

const SAVE_DELAY: Duration = Duration::from_millis(300);

actions!(
    sidebar,
    [NextThread, PreviousThread, NextAttention, PreviousAttention]
);

/// Alt+↑/↓ moves through the threads the sidebar shows; with Shift it jumps between the threads
/// that need the user, in every project.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("alt-down", NextThread, None),
        KeyBinding::new("alt-up", PreviousThread, None),
        KeyBinding::new("alt-shift-down", NextAttention, None),
        KeyBinding::new("alt-shift-up", PreviousAttention, None),
    ]);
}

/// Handles the sidebar's shortcuts on `element`, the window's root.
#[cfg(test)]
pub fn shortcuts(element: Div, sidebar: &Entity<Sidebar>) -> Div {
    let step = |sidebar: &Entity<Sidebar>, step: isize, attention: bool| {
        let sidebar = sidebar.clone();
        move |cx: &mut App| sidebar.update(cx, |this, cx| this.step(step, attention, cx))
    };
    let (next, previous) = (step(sidebar, 1, false), step(sidebar, -1, false));
    let (next_attention, previous_attention) = (step(sidebar, 1, true), step(sidebar, -1, true));
    element
        .on_action(move |_: &NextThread, _, cx| next(cx))
        .on_action(move |_: &PreviousThread, _, cx| previous(cx))
        .on_action(move |_: &NextAttention, _, cx| next_attention(cx))
        .on_action(move |_: &PreviousAttention, _, cx| previous_attention(cx))
}

pub enum SidebarEvent {
    Toggle,
    OpenSettings,
    OpenUsage,
    OpenPalette(palette::Mode),
    /// Open the thread's pull request in the right panel.
    OpenPullRequest(String),
}

#[derive(Clone, PartialEq)]
enum MenuTarget {
    Thread(String),
    Project(String),
    /// A new thread's draft, by its key.
    Draft(String),
    /// The snooze choices of a thread, from its row's clock.
    Snooze(String),
}

/// A context menu, open at `position` in the window.
struct OpenMenu {
    /// Tells this opening apart from the next one, whose close it must not take.
    serial: usize,
    target: MenuTarget,
    position: Point<Pixels>,
}

#[derive(Clone, Copy)]
enum ThreadAction {
    Pin(bool),
    Wake,
    Archive(bool),
    RegenerateTitle,
    Fork,
    CleanUp,
    Release,
    DiscardDraft,
    Delete,
}

/// The web app's sidebar: search and actions on top, the project rail, the threads of what the
/// rail picked in sections, and the footer.
pub struct Sidebar {
    workspace: Entity<Workspace>,
    search: Entity<InputState>,
    prefs: Prefs,
    home: Option<PathBuf>,
    project_id: Option<String>,
    sort_open: bool,
    /// Found once per project; `None` when it has none.
    icons: HashMap<String, Option<PathBuf>>,
    shown_thread: Option<String>,
    menu: Option<OpenMenu>,
    menu_serial: usize,
    cards: Cards,
    setup: Option<(Entity<WorktreeSetupForm>, Subscription)>,
    custom_snooze: Option<(Entity<CustomSnoozeForm>, Subscription)>,
    /// The project whose settings dialog is open.
    project_settings: Option<String>,
    /// When the list sorts again for a snooze that ends.
    refresh: Option<(DateTime<Utc>, Task<()>)>,
    cleaning_merged: bool,
    saving: Option<Task<()>>,
    thread_list: ListState,
    list_view: Option<std::rc::Rc<thread_list::ListView>>,
    list_keys: Vec<thread_list::EntryKey>,
    rail_scroll: ScrollHandle,
    updates: Entity<UpdatesButton>,
    /// The rail and the sections of threads, views of their own so that frames for the rest of
    /// the window, or of the rail's signal borders, draw what didn't change from the cache.
    rail_part: Entity<Part>,
    list_part: Entity<Part>,
    /// The rail's signal borders, by element id.
    borders: HashMap<SharedString, Entity<SignalBorder>>,
    /// Redraws the rows' relative times.
    _clock: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

const CLOCK_EVERY: Duration = Duration::from_secs(30);

impl Sidebar {
    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| crate::locale::input(m::search_threads, window, cx));
        let subscriptions = vec![
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
            cx.observe(&workspace, |this, workspace, cx| {
                let open = workspace.read(cx).open_thread_id(cx);
                if open != this.shown_thread {
                    this.shown_thread.clone_from(&open);
                    let project = open
                        .and_then(|id| workspace.read(cx).model.thread(&id)?.project_id.clone());
                    if project.is_some() {
                        this.project_id = project;
                    }
                }
                let model = &workspace.read(cx).model;
                let gone = match &this.project_id {
                    Some(id) => model.project(id).is_none(),
                    None => model.projects().next().is_some(),
                };
                if gone {
                    this.project_id = latest_project(model.projects());
                }
                this.schedule_refresh(cx);
                cx.notify();
            }),
            cx.observe_self(|this, cx| {
                this.rail_part.update(cx, |_, cx| cx.notify());
                this.list_part.update(cx, |_, cx| cx.notify());
            }),
        ];
        let home = workspace
            .read(cx)
            .settings_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let prefs = home.as_deref().map(prefs::load).unwrap_or_default();
        let project_id = latest_project(workspace.read(cx).model.projects());
        let updates = cx.new(|cx| UpdatesButton::new(workspace.clone(), window, cx));
        let part = |draw: Draw, cx: &mut Context<Self>| {
            let sidebar = cx.weak_entity();
            cx.new(|_| Part { sidebar, draw })
        };
        let rail_part = part(Self::rail, cx);
        let list_part = part(Self::list, cx);
        let mut sidebar = Self {
            workspace,
            search,
            prefs,
            home,
            project_id,
            sort_open: false,
            icons: HashMap::new(),
            shown_thread: None,
            menu: None,
            menu_serial: 0,
            cards: Cards::default(),
            setup: None,
            custom_snooze: None,
            project_settings: None,
            refresh: None,
            cleaning_merged: false,
            saving: None,
            thread_list: ListState::new(0, ListAlignment::Top, px(200.)),
            list_view: None,
            list_keys: Vec::new(),
            rail_scroll: ScrollHandle::new(),
            updates,
            rail_part,
            list_part,
            borders: HashMap::new(),
            _clock: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(CLOCK_EVERY).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
            _subscriptions: subscriptions,
        };
        sidebar.follow_scope(cx);
        sidebar.schedule_refresh(cx);
        sidebar
    }
}

impl Sidebar {
    pub fn width(&self) -> f32 {
        self.prefs.width
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let weak = cx.weak_entity();
        div()
            .id("sidebar")
            .relative()
            .flex()
            .flex_col()
            .w(px(self.prefs.width))
            .h_full()
            .flex_none()
            .bg(colors.sidebar)
            .text_color(colors.sidebar_foreground)
            .border_r_1()
            .border_color(colors.sidebar_border)
            .child(self.header(&colors, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(self.shows_rail(cx), |this| {
                        this.child(
                            AnyView::from(self.rail_part.clone())
                                .cached(StyleRefinement::default().w_12().flex_none().h_full()),
                        )
                    })
                    .child(
                        AnyView::from(self.list_part.clone())
                            .cached(StyleRefinement::default().flex_1().min_w_0().h_full()),
                    ),
            )
            .child(self.footer(&colors, cx))
            .child(
                ResizeHandle::new("resize-sidebar", ResizeSide::Right, self.prefs.width)
                    .range(prefs::MIN_WIDTH, prefs::MAX_WIDTH)
                    .default_value(prefs::DEFAULT_WIDTH)
                    .on_change(move |width, _, cx| {
                        weak.update(cx, |this, cx| this.set_width(width, cx)).ok();
                    }),
            )
            .children(self.context_menu(cx))
            .children(self.card(cx))
            .children(self.setup_dialog(cx))
            .children(self.custom_snooze_dialog(cx))
            .children(self.project_settings_dialog(cx))
    }
}

/// A project being dragged along the rail; drawn under the pointer as its button.
#[derive(Clone)]
struct ProjectDrag {
    id: String,
    initials: String,
    icon: Option<PathBuf>,
}

impl Render for ProjectDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi();
        div()
            .size_8()
            .flex()
            .items_center()
            .justify_center()
            .rounded_lg()
            .border_1()
            .border_color(colors.sidebar_ring)
            .bg(colors.sidebar_accent)
            .text_color(colors.sidebar_accent_foreground)
            .text_size(rems(0.6875))
            .font_weight(FontWeight::SEMIBOLD)
            .shadow_md()
            .child(project_mark(
                self.icon.clone(),
                self.initials.clone(),
                px(20.),
                px(5.),
            ))
    }
}

/// The project's menu, from the rail or from the "…" by its name.
fn project_menu(menu: PopoverMenu, this: WeakEntity<Sidebar>, project_id: String) -> PopoverMenu {
    let (settings, editing, removing) = (this.clone(), this.clone(), this);
    let (settings_id, edit_id, remove_id) = (project_id.clone(), project_id.clone(), project_id);
    menu.item(
        MenuOption::new("project-settings", m::project_settings_menu()).on_select(move |_, cx| {
            settings
                .update(cx, |this, cx| {
                    this.open_project_settings(settings_id.clone(), cx)
                })
                .ok();
        }),
    )
    .item(
        MenuOption::new("project-setup", m::worktree_setup_menu()).on_select(move |window, cx| {
            editing
                .update(cx, |this, cx| this.edit_setup(&edit_id, window, cx))
                .ok();
        }),
    )
    .item(
        MenuOption::new("project-remove", m::remove_project())
            .destructive()
            .on_select(move |window, cx| {
                removing
                    .update(cx, |this, cx| {
                        this.remove_project(remove_id.clone(), window, cx)
                    })
                    .ok();
            }),
    )
}

/// What every row of the list needs to know besides its thread.
struct RowContext {
    open: Option<String>,
    show_project: bool,
    project_titles: HashMap<String, String>,
    linked_threads: HashSet<String>,
    pull_requests: HashMap<String, PullRequest>,
    unseen: std::rc::Rc<HashSet<String>>,
    /// Threads that only wait for their background commands or the tasks they delegated.
    waiting: HashSet<String>,
    /// The branch each project's root is on.
    root_branches: HashMap<String, Option<String>>,
    /// Keys of the drafts kept.
    drafts: HashSet<String>,
    /// When each snoozed thread wakes.
    snoozed: HashMap<String, String>,
    /// Threads that woke from a snooze since the user last saw them.
    woke: HashSet<String>,
}

fn latest_project<'a>(projects: impl Iterator<Item = &'a Project>) -> Option<String> {
    projects
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
        .map(|project| project.id.clone())
}

pub(crate) fn initials(title: &str) -> String {
    title.chars().take(2).collect::<String>().to_uppercase()
}

pub(crate) fn project_mark(
    icon: Option<PathBuf>,
    initials: String,
    size: Pixels,
    radius: Pixels,
) -> AnyElement {
    match icon {
        Some(path) => img(path)
            .size(size)
            .rounded(radius)
            .object_fit(ObjectFit::Contain)
            .with_fallback(move || {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(initials.clone())
                    .into_any_element()
            })
            .into_any_element(),
        None => div().child(initials).into_any_element(),
    }
}

/// What cleaning up a merged thread would do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergedCleanup {
    /// Remove its worktree.
    Worktree,
    /// Switch the project root back to the base branch.
    Root,
}

/// `None` when nothing: the pull request isn't merged, or the worktree isn't hoshi's.
fn merged_cleanup(thread: &Thread, pull_request: Option<&PullRequest>) -> Option<MergedCleanup> {
    let pull_request = pull_request?;
    if pull_request.state != PullRequestState::Merged || thread.worktree_adopted {
        return None;
    }
    if thread.worktree_path.is_some() {
        return thread
            .branch
            .as_ref()
            .is_some_and(|branch| branch == &pull_request.head_branch)
            .then_some(MergedCleanup::Worktree);
    }
    let on_head = thread.branch.as_deref() == Some(pull_request.head_branch.as_str())
        && pull_request.head_branch != pull_request.base_branch;
    on_head.then_some(MergedCleanup::Root)
}

/// A thread in the project root that worked on another branch than the one the root is on now.
pub(crate) fn branch_mismatch(thread: &Thread, root_branch: Option<&str>) -> bool {
    if thread.worktree_path.is_some() || thread.project_id.is_none() {
        return false;
    }
    match (thread.branch.as_deref(), root_branch) {
        (Some(branch), Some(root)) => branch != root,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    Conflicts,
    ChecksFailing,
    ChangesRequested,
}

/// The icon of a pull request's state, in the color of its state or of what holds it back.
pub(crate) fn pull_request_mark(pull_request: &PullRequest, colors: &Colors) -> (IconName, Hsla) {
    let (icon, state_color) = match pull_request.state {
        PullRequestState::Open => (IconName::GitPullRequest, colors.pr_open),
        PullRequestState::Draft => (IconName::GitPullRequestDraft, colors.muted_foreground),
        PullRequestState::Merged => (IconName::GitMerge, colors.pr_merged),
        PullRequestState::Closed => (IconName::GitPullRequestClosed, colors.status_error),
    };
    let color = match pull_request_problem(pull_request) {
        Some(Problem::ChangesRequested) => colors.warning,
        Some(_) => colors.status_error,
        None => state_color,
    };
    (icon, color)
}

/// The color a pull request's checks show in.
pub(crate) fn checks_color(checks: ChecksState, colors: &Colors) -> Hsla {
    match checks {
        ChecksState::Passing => colors.pr_open,
        ChecksState::Failing => colors.status_error,
        ChecksState::Pending => colors.status_waiting,
    }
}

/// What holds an open pull request back, the worst first.
fn pull_request_problem(pull_request: &PullRequest) -> Option<Problem> {
    if pull_request.state != PullRequestState::Open {
        return None;
    }
    if pull_request.conflicts {
        Some(Problem::Conflicts)
    } else if pull_request.checks == Some(ChecksState::Failing) {
        Some(Problem::ChecksFailing)
    } else if pull_request.changes_requested {
        Some(Problem::ChangesRequested)
    } else {
        None
    }
}

/// The tasks a thread delegated, and theirs, which are deleted with it.
fn delegated_tasks(thread_id: &str, threads: &[Thread]) -> usize {
    threads
        .iter()
        .filter(|thread| thread.parent_thread_id.as_deref() == Some(thread_id))
        .map(|task| 1 + delegated_tasks(&task.id, threads))
        .sum()
}

fn cleanup_error_message(error: &CommandError) -> String {
    match error {
        CommandError::WorktreeDirty { .. } => m::cleanup_error_dirty(),
        CommandError::TerminalsOpen { .. } => m::cleanup_error_terminals(),
        CommandError::PullRequestNotMerged { .. } => m::cleanup_error_not_merged(),
        CommandError::UnpushedCommits { .. } => m::cleanup_error_unpushed(),
        CommandError::WorktreeLocked { reason, .. } if !reason.is_empty() => {
            m::cleanup_error_locked_reason(reason)
        }
        CommandError::WorktreeLocked { .. } => m::cleanup_error_locked(),
        CommandError::NothingToClean { .. } => m::cleanup_error_nothing(),
        CommandError::WorktreeAdopted { .. } => m::cleanup_error_adopted(),
        CommandError::ThreadBusy { .. } => m::error_thread_busy(),
        CommandError::GitFailed { detail } => detail.clone(),
        _ => m::error_generic(),
    }
}

fn palette_shortcut() -> String {
    if cfg!(target_os = "macos") {
        m::palette_shortcut_cmd()
    } else {
        m::palette_shortcut_ctrl()
    }
}

fn rail_button(id: impl Into<ElementId>, colors: &Colors) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .flex_none()
        .size_8()
        .flex()
        .items_center()
        .justify_center()
        .rounded_lg()
        .border_1()
        .border_color(colors.sidebar_border)
        .text_color(colors.sidebar_foreground.opacity(0.8))
        .cursor_pointer()
        .hover(|this| this.bg(colors.sidebar_accent))
}

fn rail_tooltip(tooltip: Tooltip) -> Tooltip {
    tooltip.side(Side::Right).side_offset(px(12.))
}

fn selected(button: Stateful<Div>, colors: &Colors) -> Stateful<Div> {
    button
        .border_color(colors.sidebar_ring)
        .bg(colors.sidebar_accent)
        .text_color(colors.sidebar_accent_foreground)
}

/// The header's backdrop: a few stars and a glow from the top right, as the web's
/// `bg-starfield`.
fn starfield(colors: &Colors) -> impl IntoElement {
    const STARS: [(f32, f32, f32); 6] = [
        (0.12, 0.30, 1.),
        (0.31, 0.74, 1.),
        (0.47, 0.22, 1.5),
        (0.64, 0.66, 1.),
        (0.22, 0.52, 1.),
        (0.79, 0.38, 1.5),
    ];
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(linear_gradient(
            225.,
            linear_color_stop(colors.header_glow, 0.),
            linear_color_stop(colors.header_glow.opacity(0.), 0.7),
        ))
        .children(STARS.map(|(x, y, size)| {
            div()
                .absolute()
                .left(relative(x))
                .top(relative(y))
                .size(px(size))
                .rounded_full()
                .bg(colors.header_star)
        }))
}

type Draw = fn(&mut Sidebar, &Colors, &mut Context<Sidebar>) -> AnyElement;

/// A part of the sidebar drawn as a view of its own.
struct Part {
    sidebar: WeakEntity<Sidebar>,
    draw: Draw,
}

impl Render for Part {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let draw = self.draw;
        let drawn = self
            .sidebar
            .update(cx, |sidebar, cx| draw(sidebar, &colors, cx))
            .ok();
        div().size_full().flex().children(drawn)
    }
}

const BORDER_WIDTH: f32 = 1.5;
const BORDER_GAP: f32 = 2.;
/// The shortest arc a state gets, so that one thread among many still shows.
const MIN_ARC: f32 = 4.;
const TOOLTIP_THREADS: usize = 6;

fn home_folder() -> Option<&'static str> {
    static HOME: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        std::env::home_dir().map(|home| home.to_string_lossy().into_owned())
    });
    HOME.as_deref()
}

/// The folder that holds `path`, written with `separator`, and with the user's `home` as `~`
/// whatever its case. `\` parts folders only where it is the `separator`; a root is its own
/// folder.
fn parent_folder(path: &str, home: Option<&str>, separator: char) -> String {
    let parts_folders = |char: char| char == '/' || (separator == '\\' && char == '\\');
    let folders = |text: &'_ str| -> Vec<String> {
        text.trim_end_matches(parts_folders)
            .split(parts_folders)
            .map(str::to_owned)
            .collect()
    };
    let joined = |folders: &[String]| match folders {
        [root] if root.is_empty() || root.ends_with(':') => format!("{root}{separator}"),
        _ => folders.join(&separator.to_string()),
    };
    let mut parent = folders(path);
    if parent.len() > 1 {
        parent.pop();
    }
    let home = home
        .map(folders)
        .filter(|home| home.iter().any(|folder| !folder.is_empty()));
    match home {
        Some(home)
            if home.len() <= parent.len()
                && home
                    .iter()
                    .zip(&parent)
                    .all(|(home, folder)| home.to_lowercase() == folder.to_lowercase()) =>
        {
            std::iter::once("~")
                .chain(parent[home.len()..].iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(&separator.to_string())
        }
        _ => joined(&parent),
    }
}

/// What a project's rail button says on hover: its mark, name and folder, and the threads behind
/// its border.
fn project_tooltip(
    mark: AnyElement,
    title: String,
    folder: String,
    threads: ListedThreads,
    mono: SharedString,
    colors: &Colors,
) -> Div {
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .size(rems(1.625))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(rems(0.375))
                        .bg(colors.background.opacity(0.14))
                        .text_size(rems(0.625))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(mark),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(title),
                        )
                        .child(
                            div()
                                .truncate()
                                .opacity(0.6)
                                .font_family(mono.clone())
                                .text_size(rems(0.6875))
                                .child(folder),
                        ),
                ),
        )
        .children(signal_list(threads, mono, colors))
}

/// The threads behind a rail button's border as its tooltip lists them: the first few, each with
/// its title and branch, and how many more there are.
#[derive(Clone, Default)]
struct ListedThreads {
    shown: Vec<(Signal, String, Option<String>)>,
    hidden: usize,
}

fn listed_threads(signals: Vec<(Signal, Thread)>) -> ListedThreads {
    let hidden = signals.len().saturating_sub(TOOLTIP_THREADS);
    let shown = signals
        .into_iter()
        .take(TOOLTIP_THREADS)
        .map(|(signal, thread)| {
            let title = if thread.title.is_empty() {
                m::untitled_thread()
            } else {
                thread.title
            };
            (signal, title, thread.branch)
        })
        .collect();
    ListedThreads { shown, hidden }
}

/// A rail button's border split into one arc per signal, each as long as its share of the
/// threads, clockwise from the top; the arc of the threads at work breathes. A view of its own
/// so that its animation redraws only itself and what holds it.
struct SignalBorder {
    /// Strongest first.
    signals: Vec<Signal>,
}

impl Render for SignalBorder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.hoshi().clone();
        let groups = signal_groups(&self.signals);
        let counts: Vec<usize> = groups.iter().map(|(_, count)| *count).collect();
        let working = groups.iter().any(|(signal, _)| *signal == Signal::Working);
        let still = groups.iter().any(|(signal, _)| *signal != Signal::Working);
        let painted = |at_work: bool| {
            let counts = counts.clone();
            let shown: Vec<Option<Hsla>> = groups
                .iter()
                .map(|(signal, _)| {
                    ((*signal == Signal::Working) == at_work)
                        .then(|| signal_color(*signal, &colors))
                })
                .collect();
            div().absolute().top_0().left_0().size_full().child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| paint_arcs(bounds, &counts, &shown, window),
                )
                .size_full(),
            )
        };
        div()
            .absolute()
            .top(px(-1.))
            .left(px(-1.))
            .right(px(-1.))
            .bottom(px(-1.))
            .when(still, |this| this.child(painted(false)))
            .when(working, |this| {
                this.child(painted(true).with_loop(
                    hoshi_ui::looping(Duration::from_millis(2600)),
                    |arc, delta| {
                        let wave = (1. + (delta * std::f32::consts::TAU).cos()) / 2.;
                        arc.opacity(0.45 + 0.55 * wave)
                    },
                ))
            })
    }
}

/// Paints the arcs of `counts` that have a color in `shown`.
fn paint_arcs(
    bounds: Bounds<Pixels>,
    counts: &[usize],
    shown: &[Option<Hsla>],
    window: &mut Window,
) {
    let inset = BORDER_WIDTH / 2.;
    let (width, height) = (
        f32::from(bounds.size.width) - BORDER_WIDTH,
        f32::from(bounds.size.height) - BORDER_WIDTH,
    );
    let corner = f32::from(window.rem_size()) * 0.5;
    let radius = (corner - inset).max(0.).min(width / 2.).min(height / 2.);
    let perimeter = outline_length(width, height, radius);
    let gapped = counts.len() > 1;
    for ((from, to), color) in arc_spans(counts, perimeter).into_iter().zip(shown) {
        let Some(color) = color else {
            continue;
        };
        if to <= from {
            continue;
        }
        let steps = (to - from).ceil().max(1.) as usize;
        let mut path = PathBuilder::stroke(px(BORDER_WIDTH));
        for step in 0..=steps {
            let distance = from + (to - from) * step as f32 / steps as f32;
            let (x, y) = outline_point(width, height, radius, distance);
            let at = point(
                bounds.origin.x + px(inset + x),
                bounds.origin.y + px(inset + y),
            );
            if step == 0 {
                path.move_to(at);
            } else {
                path.line_to(at);
            }
        }
        if !gapped {
            path.close();
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, *color);
        }
    }
}

/// How many threads stand at each signal, in the order given.
fn signal_groups(signals: &[Signal]) -> Vec<(Signal, usize)> {
    let mut groups: Vec<(Signal, usize)> = Vec::new();
    for signal in signals {
        match groups.last_mut() {
            Some(last) if last.0 == *signal => last.1 += 1,
            _ => groups.push((*signal, 1)),
        }
    }
    groups
}

/// Where each group's arc starts and ends along an outline of `perimeter`, as long as its share
/// of the threads and never shorter than [`MIN_ARC`], with a gap between arcs.
fn arc_spans(counts: &[usize], perimeter: f32) -> Vec<(f32, f32)> {
    if counts.len() <= 1 {
        return counts.iter().map(|_| (0., perimeter)).collect();
    }
    let total = counts.iter().sum::<usize>().max(1) as f32;
    let usable = perimeter - BORDER_GAP * counts.len() as f32;
    let mut lengths: Vec<f32> = counts
        .iter()
        .map(|count| usable * *count as f32 / total)
        .collect();
    let longest = (0..lengths.len())
        .max_by(|a, b| lengths[*a].total_cmp(&lengths[*b]))
        .unwrap_or(0);
    let lacking: f32 = lengths
        .iter()
        .map(|length| (MIN_ARC - length).max(0.))
        .sum();
    for length in &mut lengths {
        *length = length.max(MIN_ARC);
    }
    lengths[longest] -= lacking;
    let mut cursor = 0.;
    lengths
        .into_iter()
        .map(|length| {
            let from = cursor + BORDER_GAP / 2.;
            cursor += length + BORDER_GAP;
            (from, from + length)
        })
        .collect()
}

fn outline_length(width: f32, height: f32, radius: f32) -> f32 {
    2. * (width + height - 4. * radius) + 2. * std::f32::consts::PI * radius
}

/// The point `distance` along a rounded rectangle's outline, clockwise from its top middle.
fn outline_point(width: f32, height: f32, radius: f32, distance: f32) -> (f32, f32) {
    use std::f32::consts::{FRAC_PI_2, PI};
    let quarter = FRAC_PI_2 * radius;
    let (across, down) = (width - 2. * radius, height - 2. * radius);
    let corner = |x: f32, y: f32, from: f32, along: f32| {
        let angle = from + along / radius.max(f32::EPSILON);
        (x + radius * angle.cos(), y + radius * angle.sin())
    };
    let mut left = distance.max(0.);
    let half = across / 2.;
    if left <= half {
        return (width / 2. + left, 0.);
    }
    left -= half;
    if left <= quarter {
        return corner(width - radius, radius, -FRAC_PI_2, left);
    }
    left -= quarter;
    if left <= down {
        return (width, radius + left);
    }
    left -= down;
    if left <= quarter {
        return corner(width - radius, height - radius, 0., left);
    }
    left -= quarter;
    if left <= across {
        return (width - radius - left, height);
    }
    left -= across;
    if left <= quarter {
        return corner(radius, height - radius, FRAC_PI_2, left);
    }
    left -= quarter;
    if left <= down {
        return (0., height - radius - left);
    }
    left -= down;
    if left <= quarter {
        return corner(radius, radius, PI, left);
    }
    left -= quarter;
    (radius + left.min(half), 0.)
}

/// The threads behind a rail button's border, under a rule in its tooltip.
fn signal_list(threads: ListedThreads, mono: SharedString, colors: &Colors) -> Option<Div> {
    let ListedThreads { shown, hidden } = threads;
    if shown.is_empty() {
        return None;
    }
    Some(
        div()
            .mt_2()
            .pt_1p5()
            .border_t_1()
            .border_color(colors.background.opacity(0.18))
            .flex()
            .flex_col()
            .gap_0p5()
            .children(shown.into_iter().map(|(signal, title, branch)| {
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(signal_icon(signal, colors))
                    .child(div().min_w_0().truncate().child(title))
                    .children(branch.map(|branch| {
                        div()
                            .flex_none()
                            .max_w(rems(7.5))
                            .truncate()
                            .ml_auto()
                            .pl_2()
                            .opacity(0.6)
                            .font_family(mono.clone())
                            .text_size(rems(0.6875))
                            .child(branch)
                    }))
            }))
            .when(hidden > 0, |this| {
                this.child(div().opacity(0.7).child(m::threads_more(hidden)))
            }),
    )
}

fn signal_icon(signal: Signal, colors: &Colors) -> AnyElement {
    let name = match signal {
        Signal::Error => IconName::TriangleAlert,
        Signal::Waiting => IconName::MessageCircleQuestionMark,
        Signal::Done => IconName::CircleCheck,
        Signal::Working => IconName::LoaderCircle,
        Signal::Resting => IconName::Clock,
    };
    let icon = Icon::new(name)
        .size_3()
        .flex_none()
        .text_color(signal_color(signal, colors));
    if signal == Signal::Working {
        return icon
            .with_loop(hoshi_ui::looping(Duration::from_secs(1)), |icon, delta| {
                icon.transform(Transformation::rotate(percentage(delta)))
            })
            .into_any_element();
    }
    icon.into_any_element()
}

fn count_badge(count: usize, colors: &Colors) -> impl IntoElement {
    div()
        .absolute()
        .top(px(-6.))
        .right(px(-6.))
        .h(px(14.))
        .min_w(px(14.))
        .px_1()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(colors.foreground)
        .text_color(colors.background)
        .text_size(rems(0.5625))
        .font_weight(FontWeight::SEMIBOLD)
        .child(if count > 9 {
            "9+".to_owned()
        } else {
            count.to_string()
        })
}

fn signal_color(signal: Signal, colors: &Colors) -> Hsla {
    match signal {
        Signal::Error => colors.status_error,
        Signal::Waiting => colors.status_waiting,
        Signal::Done => colors.status_done,
        Signal::Working => colors.status_working,
        Signal::Resting => colors.muted_foreground,
    }
}

fn section_label(id: SectionId) -> String {
    match id {
        SectionId::Pinned => m::section_pinned(),
        SectionId::Attention => m::section_attention(),
        SectionId::Active => m::section_active(),
        SectionId::Inactive => m::section_inactive(),
        SectionId::Snoozed => m::section_snoozed(),
        SectionId::Review => m::section_review(),
        SectionId::Reviewing => m::section_reviewing(),
        SectionId::Done => m::section_done(),
        SectionId::Completed => m::status_completed(),
    }
}

fn empty_message(text: String, colors: &Colors) -> AnyElement {
    div()
        .flex_1()
        .p_4()
        .text_center()
        .text_xs()
        .text_color(colors.muted_foreground)
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::prefs::sample_thread;
    use super::{
        BORDER_GAP, MIN_ARC, MergedCleanup, Problem, Signal, arc_spans, branch_mismatch,
        delegated_tasks, merged_cleanup, outline_length, outline_point, parent_folder,
        pull_request_problem, signal_groups,
    };
    use hoshi_core::{PullRequest, PullRequestState};

    fn pull_request(state: PullRequestState) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "forge": "github",
            "number": 7,
            "title": "Rail",
            "url": "https://example.com/7",
            "headBranch": "feature",
            "baseBranch": "main",
            "state": state,
            "unresolvedComments": 0,
            "openTasks": 0,
            "changesRequested": false,
            "conflicts": false,
            "additions": 0,
            "deletions": 0,
            "updatedAt": "2026-11-13T10:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn each_signal_takes_its_share_of_the_border() {
        let signals = [
            Signal::Error,
            Signal::Waiting,
            Signal::Working,
            Signal::Working,
        ];
        assert_eq!(
            signal_groups(&signals),
            vec![
                (Signal::Error, 1),
                (Signal::Waiting, 1),
                (Signal::Working, 2)
            ]
        );
        let spans = arc_spans(&[1, 1, 2], 106.);
        assert_eq!(spans, vec![(1., 26.), (28., 53.), (55., 105.)]);
        assert_eq!(arc_spans(&[3], 100.), vec![(0., 100.)]);
        assert!(arc_spans(&[], 100.).is_empty());
    }

    #[test]
    fn one_thread_among_many_keeps_a_visible_arc() {
        let perimeter = 110.;
        let spans = arc_spans(&[1, 60], perimeter);
        let (error, working) = (spans[0], spans[1]);
        assert!(error.1 - error.0 >= MIN_ARC - 0.001, "{spans:?}");
        assert!(
            (working.1 + BORDER_GAP / 2. - perimeter).abs() < 0.001,
            "{spans:?}"
        );
        assert!(error.1 < working.0, "{spans:?}");
    }

    #[test]
    fn a_project_shows_the_folder_that_holds_it_with_home_as_a_tilde() {
        let home = Some(r"C:\Users\dev");
        let windows = |path: &str| parent_folder(path, home, '\\');
        assert_eq!(
            windows(r"C:\Users\dev\Desktop\projects\acme-shop"),
            r"~\Desktop\projects"
        );
        assert_eq!(windows(r"C:\Users\dev\acme-shop\"), "~");
        assert_eq!(windows(r"c:\users\DEV\Desktop\acme-shop"), r"~\Desktop");
        assert_eq!(windows("C:/Users/dev/Desktop/acme-shop"), r"~\Desktop");
        assert_eq!(windows(r"C:\Users\devops\shop"), r"C:\Users\devops");
        assert_eq!(windows(r"D:\shop"), r"D:\");
        assert_eq!(parent_folder("/srv/shop", Some("/home/dev"), '/'), "/srv");
        assert_eq!(
            parent_folder("/home/dev/work/shop", Some("/home/dev/"), '/'),
            "~/work"
        );
        assert_eq!(parent_folder("/shop", None, '/'), "/");
        assert_eq!(windows(r"D:\"), r"D:\");
        assert_eq!(parent_folder("/", None, '/'), "/");
        assert_eq!(
            parent_folder(r"/srv/team\shop", Some("/home/dev"), '/'),
            "/srv"
        );
        assert_eq!(
            parent_folder(r"C:\Users\GROẞ\work\shop", Some(r"C:\Users\groß"), '\\'),
            r"~\work"
        );
    }

    #[test]
    fn the_border_goes_clockwise_from_the_top_middle() {
        let (width, height, radius) = (30., 30., 7.);
        let length = outline_length(width, height, radius);
        let near = |(x, y): (f32, f32), (ex, ey): (f32, f32)| {
            assert!(
                (x - ex).abs() < 0.01 && (y - ey).abs() < 0.01,
                "{x},{y} vs {ex},{ey}"
            );
        };
        near(outline_point(width, height, radius, 0.), (15., 0.));
        near(
            outline_point(width, height, radius, length / 4.),
            (30., 15.),
        );
        near(
            outline_point(width, height, radius, length / 2.),
            (15., 30.),
        );
        near(
            outline_point(width, height, radius, length * 3. / 4.),
            (0., 15.),
        );
        near(outline_point(width, height, radius, length), (15., 0.));
        let diagonal = radius * std::f32::consts::FRAC_1_SQRT_2;
        near(
            outline_point(
                width,
                height,
                radius,
                8. + radius * std::f32::consts::FRAC_PI_4,
            ),
            (23. + diagonal, 7. - diagonal),
        );
    }

    #[test]
    fn merged_threads_clean_up_their_worktree_or_their_root() {
        let merged = pull_request(PullRequestState::Merged);
        let mut thread = sample_thread("a");
        thread.worktree_path = Some("/tmp/a".into());
        thread.branch = None;
        assert_eq!(merged_cleanup(&thread, Some(&merged)), None);
        thread.branch = Some(merged.head_branch.clone());
        assert_eq!(
            merged_cleanup(&thread, Some(&merged)),
            Some(MergedCleanup::Worktree)
        );
        thread.branch = Some("another".into());
        assert_eq!(merged_cleanup(&thread, Some(&merged)), None);
        thread.branch = Some(merged.head_branch.clone());
        thread.worktree_adopted = true;
        assert_eq!(merged_cleanup(&thread, Some(&merged)), None);

        let mut root = sample_thread("b");
        root.branch = Some("feature".into());
        assert_eq!(
            merged_cleanup(&root, Some(&merged)),
            Some(MergedCleanup::Root)
        );
        root.branch = Some("main".into());
        assert_eq!(merged_cleanup(&root, Some(&merged)), None);
        let open = pull_request(PullRequestState::Open);
        assert_eq!(merged_cleanup(&thread, Some(&open)), None);
    }

    #[test]
    fn only_root_threads_on_another_branch_mismatch() {
        let mut thread = sample_thread("a");
        thread.branch = Some("feature".into());
        assert!(branch_mismatch(&thread, Some("main")));
        assert!(!branch_mismatch(&thread, Some("feature")));
        assert!(!branch_mismatch(&thread, None));
        thread.worktree_path = Some("/tmp/a".into());
        assert!(!branch_mismatch(&thread, Some("main")));
    }

    #[test]
    fn delegated_tasks_count_their_own_tasks() {
        let mut task = sample_thread("task");
        task.parent_thread_id = Some("root".into());
        let mut nested = sample_thread("nested");
        nested.parent_thread_id = Some("task".into());
        let threads = vec![sample_thread("root"), task, nested];
        assert_eq!(delegated_tasks("root", &threads), 2);
        assert_eq!(delegated_tasks("nested", &threads), 0);
    }

    #[test]
    fn a_problem_only_holds_back_an_open_pull_request() {
        let mut open = pull_request(PullRequestState::Open);
        open.changes_requested = true;
        assert_eq!(pull_request_problem(&open), Some(Problem::ChangesRequested));
        open.conflicts = true;
        assert_eq!(pull_request_problem(&open), Some(Problem::Conflicts));
        let mut merged = pull_request(PullRequestState::Merged);
        merged.conflicts = true;
        assert_eq!(pull_request_problem(&merged), None);
    }
}
