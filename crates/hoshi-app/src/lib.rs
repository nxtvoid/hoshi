pub mod app_release;
pub mod app_update;
pub mod fonts;
pub mod home;
pub mod settings;
pub mod theme_import;

use hoshi_core::{AppSettings, DEFAULT_PROVIDER, ProviderSettings};
use hoshi_engine::{Engine, Notify};
use hoshi_providers::{
    AntigravityAdapter, AntigravityInstall, ClaudeCodeAdapter, CodexAdapter, CodexInstall,
    CodexSetup, CopilotAdapter, ManagedCodex, ProviderAdapter,
};
use hoshi_store::StoreError;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const COPILOT: &str = "copilot";
const CODEX: &str = "codex";
const ANTIGRAVITY: &str = "antigravity";

/// Gives the adapter a provider runs on now, to keep instead of making another.
type Kept<'a> = &'a dyn Fn(&str) -> Option<Arc<dyn ProviderAdapter>>;

/// Opens the engine on `home` and configures it from the saved settings.
pub fn open_engine(home: &Path, notify: Notify) -> Result<Engine, StoreError> {
    hoshi_providers::warm_search_path();
    let engine = Engine::open(home, notify)?;
    home::forget_prompt_history(home);
    let settings = settings::load(&home::settings_path(home));
    engine.set_adapters(adapters_with(&settings, home, &|_| None));
    configure(&engine, &settings, home);
    engine.set_forges(hoshi_engine::default_forges());
    engine.set_issue_tracker(hoshi_engine::default_issue_tracker());
    engine.continue_cut_threads();
    Ok(engine)
}

/// Saves `next` to `path`, the settings file in hoshi's home, and hands the engine what changed
/// from what the file held, or from `previous` when that isn't known. A snapshot older than one
/// already saved changes nothing. Whether it saved.
pub fn apply_settings(
    engine: &Engine,
    path: &Path,
    previous: &AppSettings,
    next: &settings::Snapshot,
) -> std::io::Result<bool> {
    let home = path.parent().unwrap_or(Path::new(""));
    settings::save_applied(path, next, |written, settings| {
        let (before, after) = (&written.unwrap_or(previous).providers, &settings.providers);
        if !unchanged(before, after, DEFAULT_PROVIDER)
            || before.copilot != after.copilot
            || before.codex != after.codex
            || before.antigravity != after.antigravity
        {
            let kept = |provider: &str| {
                unchanged(before, after, provider)
                    .then(|| engine.adapter_of(provider))
                    .flatten()
            };
            engine.set_adapters(adapters_with(settings, home, &kept));
            if before.codex.home != after.codex.home {
                engine.forget_models(CODEX);
            }
            let account = |settings: &ProviderSettings| {
                let agy = &settings.antigravity;
                (
                    agy.sign_in,
                    agy.gcp_project.clone(),
                    agy.gcp_location.clone(),
                )
            };
            if account(before) != account(after) {
                engine.forget_models(ANTIGRAVITY);
            }
        }
        if before.claude_code.custom_models != after.claude_code.custom_models
            && let Some(adapter) = engine.adapter_of(DEFAULT_PROVIDER)
        {
            adapter.sync_custom_models(
                &before.claude_code.custom_models,
                &after.claude_code.custom_models,
            );
        }
        configure(engine, settings, home);
        if before.antigravity != after.antigravity {
            engine.check_provider_account(ANTIGRAVITY);
        }
    })
}

fn configure(engine: &Engine, settings: &AppSettings, home: &Path) {
    engine.set_thread_titles(settings.thread_titles.clone());
    engine.set_browser(settings.browser.clone());
    engine.set_subagent_effort(settings.providers.claude_code.subagent_effort);
    engine.set_idle_compaction(settings.providers.idle_compaction);
    engine.set_continue_after_restart(settings.general.continue_after_restart);
    engine.set_resume_after_usage_limit(settings.general.resume_after_usage_limit);
    engine.set_snooze_until_limit_resets(settings.general.snooze_until_limit_resets);
    engine.set_delete_merged_worktrees(settings.general.delete_merged_worktrees);
    engine.set_suggest_next_prompt(settings.general.suggest_next_prompt);
    engine.set_keep_awake(settings.general.keep_awake_while_agents_work);
    engine.set_codex(codex_setup(settings, home));
}

/// Whether `provider`'s settings are the same in `after` as in `before`, so its adapter can
/// stay: a sign-in may be running on it.
fn unchanged(before: &ProviderSettings, after: &ProviderSettings, provider: &str) -> bool {
    match provider {
        DEFAULT_PROVIDER => {
            let (a, b) = (&before.claude_code, &after.claude_code);
            a.added == b.added
                && a.enabled == b.enabled
                && a.binary_path == b.binary_path
                && a.subagent_effort == b.subagent_effort
        }
        COPILOT => before.copilot == after.copilot,
        CODEX => before.codex == after.codex,
        ANTIGRAVITY => before.antigravity == after.antigravity,
        _ => false,
    }
}

/// Antigravity on its own profile in `home`, while the settings add and enable it.
pub fn antigravity_adapter(settings: &AppSettings, home: &Path) -> Option<Arc<AntigravityAdapter>> {
    let antigravity = &settings.providers.antigravity;
    (antigravity.added && antigravity.enabled).then(|| {
        let adapter = AntigravityAdapter::new(
            antigravity.binary_path.clone(),
            home::antigravity_profile(home),
        )
        .with_install(AntigravityInstall::new(home))
        .with_sign_in(
            antigravity.sign_in,
            antigravity.gcp_project.clone(),
            antigravity.gcp_location.clone(),
        )
        .with_api_key(Arc::new(hoshi_engine::antigravity_api_key));
        Arc::new(match std::env::current_exe() {
            Ok(program) => adapter
                .with_mcp_bridge(program.clone())
                .with_browser(program),
            Err(_) => adapter,
        })
    })
}

/// Where Codex is found and keeps its sign-in, while the settings add and enable it. hoshi's
/// own installs of it live in `home`.
pub fn codex_setup(settings: &AppSettings, home: &Path) -> Option<CodexSetup> {
    let codex = &settings.providers.codex;
    (codex.added && codex.enabled).then(|| CodexSetup {
        binary_path: codex
            .binary_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned),
        home: codex.home.as_deref().and_then(expand_home),
        install: CodexInstall::new(home),
    })
}

/// Codex refuses a `CODEX_HOME` that starts with `~`, which no shell expanded.
fn expand_home(path: &str) -> Option<PathBuf> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let rest = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\"))
        .or_else(|| (path == "~").then_some(""));
    match (rest, std::env::home_dir()) {
        (Some(rest), Some(user_home)) => Some(user_home.join(rest)),
        _ => Some(PathBuf::from(path)),
    }
}

/// The adapters of the providers the settings add and enable; hoshi's home holds the Codex
/// it installs.
pub fn adapters_for(settings: &AppSettings, home: &Path) -> Vec<Arc<dyn ProviderAdapter>> {
    adapters_with(settings, home, &|_| None)
}

/// [`adapters_for`], keeping the adapters `kept` gives instead of making them again.
fn adapters_with(settings: &AppSettings, home: &Path, kept: Kept) -> Vec<Arc<dyn ProviderAdapter>> {
    let (claude, copilot) = (&settings.providers.claude_code, &settings.providers.copilot);
    let mut adapters: Vec<Arc<dyn ProviderAdapter>> = Vec::new();
    if claude.added && claude.enabled {
        adapters.push(kept(DEFAULT_PROVIDER).unwrap_or_else(|| {
            Arc::new(
                ClaudeCodeAdapter::new(claude.binary_path.clone(), None)
                    .with_catalog(home, &claude.custom_models),
            )
        }));
    }
    if copilot.added && copilot.enabled {
        adapters.push(
            kept(COPILOT)
                .unwrap_or_else(|| Arc::new(CopilotAdapter::new(copilot.binary_path.clone()))),
        );
    }
    if let Some(setup) = codex_setup(settings, home) {
        adapters.push(kept(CODEX).unwrap_or_else(|| {
            Arc::new(ManagedCodex::new(
                setup,
                Box::new(|binary, codex_home| Arc::new(CodexAdapter::new(binary, codex_home))),
            ))
        }));
    }
    if let Some(antigravity) = kept(ANTIGRAVITY).or_else(|| {
        antigravity_adapter(settings, home).map(|adapter| adapter as Arc<dyn ProviderAdapter>)
    }) {
        adapters.push(antigravity);
    }
    adapters
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoshi_providers::CodexInstall;
    use std::path::{Path, PathBuf};

    fn providers(settings: &AppSettings) -> Vec<&'static str> {
        adapters_for(settings, Path::new("/hoshi"))
            .iter()
            .map(|adapter| adapter.provider())
            .collect()
    }

    #[test]
    fn only_added_and_enabled_providers_get_an_adapter() {
        let mut settings = AppSettings::default();
        assert_eq!(providers(&settings), ["claudeCode", "codex"]);

        settings.providers.copilot.added = true;
        assert_eq!(providers(&settings), ["claudeCode", "codex"]);

        settings.providers.copilot.enabled = true;
        assert_eq!(providers(&settings), ["claudeCode", "copilot", "codex"]);

        settings.providers.copilot.added = false;
        settings.providers.antigravity.added = true;
        settings.providers.antigravity.enabled = true;
        assert_eq!(providers(&settings), ["claudeCode", "codex", "antigravity"]);

        settings.providers.antigravity.added = false;
        settings.providers.codex.enabled = false;
        assert_eq!(providers(&settings), ["claudeCode"]);

        settings.providers.claude_code.enabled = false;
        assert!(providers(&settings).is_empty());
    }

    #[test]
    fn a_provider_whose_settings_stay_keeps_its_adapter() {
        let dir = std::env::temp_dir().join(format!("hoshi-app-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = hoshi_engine::Engine::from_store(
            hoshi_store::Store::open_in_memory().unwrap(),
            &dir,
            std::sync::Arc::new(|_| {}),
        )
        .unwrap();
        let path = dir.join("settings.json");
        let settings = AppSettings::default();
        engine.set_adapters(adapters_for(&settings, &dir));
        let codex = engine.adapter_of(CODEX).unwrap();
        let claude = engine.adapter_of(DEFAULT_PROVIDER).unwrap();

        let mut next = settings.clone();
        next.providers.claude_code.binary_path = Some("/opt/claude".into());
        apply_settings(&engine, &path, &settings, &settings::Snapshot::of(&next)).unwrap();
        assert!(Arc::ptr_eq(&engine.adapter_of(CODEX).unwrap(), &codex));
        assert!(!Arc::ptr_eq(
            &engine.adapter_of(DEFAULT_PROVIDER).unwrap(),
            &claude
        ));

        let replaced = engine.adapter_of(DEFAULT_PROVIDER).unwrap();
        let mut custom = next.clone();
        custom.providers.claude_code.custom_models = vec!["example".into()];
        apply_settings(&engine, &path, &next, &settings::Snapshot::of(&custom)).unwrap();
        assert!(Arc::ptr_eq(
            &replaced,
            &engine.adapter_of(DEFAULT_PROVIDER).unwrap()
        ));
        assert!(
            replaced
                .offline_models()
                .unwrap()
                .models
                .iter()
                .any(|m| m.slug == "example")
        );
        let mut last = next.clone();
        last.providers.codex.home = Some("/work/.codex".into());
        apply_settings(&engine, &path, &next, &settings::Snapshot::of(&last)).unwrap();
        assert!(!Arc::ptr_eq(&engine.adapter_of(CODEX).unwrap(), &codex));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_runs_from_the_settings_with_hoshis_install_beside_them() {
        let mut settings = AppSettings::default();
        settings.providers.codex.binary_path = Some("  ".into());
        settings.providers.codex.home = Some("/work/.codex".into());

        let setup = codex_setup(&settings, Path::new("/hoshi")).unwrap();

        assert_eq!(setup.binary_path, None);
        assert_eq!(setup.home, Some(PathBuf::from("/work/.codex")));
        assert_eq!(setup.install, CodexInstall::new(Path::new("/hoshi")));
        settings.providers.codex.added = false;
        assert_eq!(codex_setup(&settings, Path::new("/hoshi")), None);
    }

    #[test]
    fn a_codex_home_under_the_user_folder_is_expanded() {
        let user_home = std::env::home_dir().unwrap();

        assert_eq!(
            expand_home("~/.codex-work"),
            Some(user_home.join(".codex-work"))
        );
        assert_eq!(expand_home("~"), Some(user_home));
        assert_eq!(expand_home(" "), None);
        assert_eq!(expand_home("/srv/codex"), Some(PathBuf::from("/srv/codex")));
    }
}
