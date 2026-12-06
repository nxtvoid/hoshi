//! A model an agent names in inline code, `claudeCode/claude-opus-5-5` or
//! `model:codex/gpt-6.1`, drawn as the chip the composer draws for it when a catalog lists it.

use super::mentions::model_chip;
use gpui_kit::component::text::{InlineElement, InlineRenderContext, MarkdownNode};
use gpui_kit::component::text::{MarkdownParseContext, MarkdownPlugin, markdown_ast};
use gpui_kit::*;
use hoshi_core::ProviderModels;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const TAG: &str = "hoshi-model-code";

/// The slugs the catalogs list by provider, and a revision that changes with them.
#[derive(Default)]
pub struct Listed {
    revision: u64,
    slugs: HashMap<String, HashSet<String>>,
}

thread_local! {
    /// Kept on the thread that renders, where catalogs change and views are built.
    static LISTED: RefCell<Arc<Listed>> = RefCell::default();
}

impl Listed {
    fn holds(&self, provider: &str, slug: &str) -> bool {
        self.slugs
            .get(provider)
            .is_some_and(|slugs| slugs.contains(slug))
    }

    /// Whether `catalogs` list these slugs and no others, in any order.
    fn lists(&self, catalogs: &[ProviderModels]) -> bool {
        let offered = |provider: &str, slug: &str| {
            catalogs.iter().any(|catalog| {
                catalog.provider == provider
                    && catalog.models.iter().any(|model| model.slug == slug)
            })
        };
        catalogs.iter().all(|catalog| {
            catalog
                .models
                .iter()
                .all(|model| self.holds(&catalog.provider, &model.slug))
        }) && self
            .slugs
            .iter()
            .all(|(provider, slugs)| slugs.iter().all(|slug| offered(provider, slug)))
    }
}

/// Lists the models inline code may name; `true` when that changed what it may.
pub fn list(catalogs: &[ProviderModels]) -> bool {
    LISTED.with(|listed| {
        let current = listed.borrow().clone();
        if current.lists(catalogs) {
            return false;
        }
        let mut slugs: HashMap<String, HashSet<String>> = HashMap::new();
        for catalog in catalogs.iter().filter(|catalog| !catalog.models.is_empty()) {
            slugs
                .entry(catalog.provider.clone())
                .or_default()
                .extend(catalog.models.iter().map(|model| model.slug.clone()));
        }
        if slugs == current.slugs {
            return false;
        }
        *listed.borrow_mut() = Arc::new(Listed {
            revision: current.revision + 1,
            slugs,
        });
        true
    })
}

/// The plugin for a view built now, and the parser revision of the models it names.
pub fn plugin() -> (ModelCode, u64) {
    let listed = LISTED.with(|listed| listed.borrow().clone());
    let revision = listed.revision;
    (ModelCode(listed), revision)
}

/// The provider and slug `code` is whole, when `listed` holds them.
fn named_model<'a>(code: &'a str, listed: &Listed) -> Option<(&'a str, &'a str)> {
    let code = code.trim();
    let (provider, slug) = code
        .strip_prefix("model:")
        .unwrap_or(code)
        .split_once('/')?;
    listed.holds(provider, slug).then_some((provider, slug))
}

struct NamedModel {
    provider: SharedString,
    slug: SharedString,
}

/// Draws inline code that names a listed model as its chip.
pub struct ModelCode(Arc<Listed>);

impl MarkdownPlugin for ModelCode {
    fn name(&self) -> &str {
        TAG
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        _: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let markdown_ast::Node::InlineCode(code) = node else {
            return None;
        };
        let (provider, slug) = named_model(&code.value, &self.0)?;
        let named = NamedModel {
            provider: SharedString::from(provider.to_owned()),
            slug: SharedString::from(slug.to_owned()),
        };
        Some(MarkdownNode::new(TAG, named).text(code.value.clone()))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let named = node.data::<NamedModel>()?;
        let line_height = context.line_height();
        let font_size = context.font_size();
        let at = node.source_range().map_or(0, |range| range.start);
        let chip = model_chip(&named.provider, &named.slug, at, font_size, cx);
        Some(
            InlineElement::new(chip.h(line_height))
                .with_baseline(line_height / 2. + font_size * 0.35),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Listed, list, named_model};
    use gpui_kit::component::theme::ThemeMode;
    use gpui_kit::{
        AppContext as _, Bounds, Context, IntoElement, Modifiers, MouseButton, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, VisualTestContext, Window, WindowBounds,
        WindowOptions, div, point, px, size,
    };
    use hoshi_core::{ModelInfo, ProviderModels};
    use hoshi_ui::prelude::ActiveTheme as _;

    fn catalog(provider: &str, slugs: &[&str]) -> ProviderModels {
        ProviderModels {
            provider: provider.into(),
            default_model: None,
            models: slugs
                .iter()
                .map(|slug| ModelInfo {
                    slug: (*slug).into(),
                    name: (*slug).into(),
                    short_name: (*slug).into(),
                    legacy: false,
                    secondary: false,
                    is_new: false,
                    update_required: false,
                    efforts: Vec::new(),
                    default_effort: None,
                    fast_mode: false,
                    ultracode: false,
                })
                .collect(),
            compacts_idle_threads: false,
        }
    }

    fn catalogs() -> Vec<ProviderModels> {
        vec![
            catalog("claudeCode", &["claude-opus-5-5"]),
            catalog("codex", &["gpt-6.1"]),
        ]
    }

    #[test]
    fn inline_code_that_is_a_listed_model_names_it() {
        let mut listed = Listed::default();
        for catalog in catalogs() {
            listed.slugs.insert(
                catalog.provider.clone(),
                catalog.models.into_iter().map(|model| model.slug).collect(),
            );
        }
        assert_eq!(
            named_model("claudeCode/claude-opus-5-5", &listed),
            Some(("claudeCode", "claude-opus-5-5"))
        );
        assert_eq!(
            named_model("model:codex/gpt-6.1", &listed),
            Some(("codex", "gpt-6.1"))
        );
        for code in [
            "codex/mod.rs",
            "codex/gpt-6.1 --fast",
            "src/codex/gpt-6.1",
            "claude/claude-opus-5-5",
            "claude-opus-5-5",
        ] {
            assert_eq!(named_model(code, &listed), None, "{code}");
        }
    }

    #[test]
    fn the_listed_models_change_only_with_what_the_catalogs_hold() {
        assert!(list(&catalogs()));
        assert!(!list(&catalogs()));
        let mut reordered = catalogs();
        reordered.reverse();
        assert!(!list(&reordered));
        assert!(list(&[catalog("codex", &["gpt-6.1"])]));
        assert!(list(&[]));
        assert!(!list(&[catalog("codex", &[])]));

        assert!(list(&[catalog("codex", &["gpt-6.1", "gpt-6.2"])]));
        assert!(list(&[catalog("codex", &["gpt-6.1", "gpt-6.1"])]));
        assert!(!list(&[catalog("codex", &["gpt-6.1"])]));
    }

    struct Shown(fn(&gpui_kit::App) -> gpui_kit::AnyElement);

    impl Render for Shown {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child((self.0)(cx))
        }
    }

    /// Caches [`Shown`] as the transcript caches its rows: only a refresh redraws it.
    struct Cached(gpui_kit::Entity<Shown>);

    impl Render for Cached {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                gpui_kit::AnyView::from(self.0.clone())
                    .cached(gpui_kit::StyleRefinement::default().size_full()),
            )
        }
    }

    fn open(
        cx: &mut TestAppContext,
        shown: fn(&gpui_kit::App) -> gpui_kit::AnyElement,
    ) -> VisualTestContext {
        cx.update(|cx| {
            gpui_kit::init(cx);
            hoshi_ui::theme::apply(ThemeMode::Dark, cx);
        });
        let window = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(200.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_, cx| {
                let shown = cx.new(|_| Shown(shown));
                cx.new(|_| Cached(shown))
            })
            .unwrap()
            .0
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        redraw(&mut cx);
        cx
    }

    fn redraw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }
    }

    const CHIP: &str = "model-chip-claudeCode/claude-opus-5-5";

    fn answer(cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        super::super::answer_markdown("a", "Use `claudeCode/claude-opus-5-5` now.", cx.hoshi())
            .into_any_element()
    }

    #[gpui_kit::test]
    fn an_answer_shows_the_chip_once_the_catalog_lists_its_model(cx: &mut TestAppContext) {
        list(&[]);
        let mut cx = open(cx, answer);
        assert!(cx.debug_bounds(CHIP).is_none(), "no catalog lists it yet");

        cx.update(|_, cx| {
            list(&catalogs());
            cx.refresh_windows();
        });
        redraw(&mut cx);
        assert!(
            cx.debug_bounds(CHIP).is_some(),
            "parsed again with the catalog"
        );

        let row = point(px(17.), px(25.));
        cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::default());
        redraw(&mut cx);
        cx.simulate_mouse_move(
            point(px(700.), px(25.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        redraw(&mut cx);
        cx.simulate_mouse_up(
            point(px(700.), px(25.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        redraw(&mut cx);
        assert_eq!(
            cx.update(super::super::selected_text),
            "Use `claudeCode/claude-opus-5-5` now."
        );
    }

    #[gpui_kit::test]
    fn a_view_that_ignores_the_workspace_redraws_when_its_catalog_changes(cx: &mut TestAppContext) {
        use crate::panel::RightPanel;
        use crate::state::{self, Workspace};
        use std::sync::Arc;

        cx.executor().allow_parking();
        let home =
            std::env::temp_dir().join(format!("hoshi-native-models-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let (notify, notifications) = state::channel();
        let engine = Arc::new(hoshi_engine::Engine::open(&home, notify).unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            hoshi_ui::theme::apply(ThemeMode::Dark, cx);
            super::super::init(engine.clone(), home.clone(), cx);
        });
        let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(engine, notifications, cx)));
        let window = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(200.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let panel = cx.new(|cx| RightPanel::new(workspace.clone(), window, cx));
                super::super::attach(&workspace, &panel, cx);
                let shown = cx.new(|_| Shown(answer));
                cx.new(|_| Cached(shown))
            })
            .unwrap()
            .0
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        redraw(&mut cx);
        assert!(
            cx.debug_bounds(CHIP).is_none(),
            "no catalog lists the model yet"
        );

        workspace.update(&mut cx, |workspace, cx| {
            workspace.models = catalogs();
            cx.notify();
        });
        redraw(&mut cx);
        assert!(cx.debug_bounds(CHIP).is_some(), "the catalog arrived");

        workspace.update(&mut cx, |workspace, cx| {
            workspace.models = Vec::new();
            cx.notify();
        });
        redraw(&mut cx);
        assert!(
            cx.debug_bounds(CHIP).is_none(),
            "the catalog no longer lists it"
        );
    }

    #[gpui_kit::test]
    fn a_comment_shows_the_chip_whether_or_not_it_mentions_someone(cx: &mut TestAppContext) {
        fn comments(cx: &gpui_kit::App) -> gpui_kit::AnyElement {
            div()
                .flex()
                .flex_col()
                .child(super::super::comment_markdown(
                    "plain",
                    "Ran on `claudeCode/claude-opus-5-5`.",
                    Vec::new(),
                    cx.hoshi(),
                ))
                .child(super::super::comment_markdown(
                    "mention",
                    "@Test User ran `codex/gpt-6.1`.",
                    vec!["Test User".to_owned()],
                    cx.hoshi(),
                ))
                .into_any_element()
        }
        list(&catalogs());
        let mut cx = open(cx, comments);
        assert!(cx.debug_bounds(CHIP).is_some());
        assert!(cx.debug_bounds("model-chip-codex/gpt-6.1").is_some());
    }
}
