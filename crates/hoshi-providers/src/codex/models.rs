//! Codex's model manifest: which models are current or legacy, which one defaults,
//! and which Codex CLI release each current model needs.

use crate::days_since_epoch;
use crate::version::{Version, parse_version};
use hoshi_core::ModelInfo;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

const MANIFEST: &str = include_str!("codex-models.json");
const NEW_FOR_DAYS: i64 = 7;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    #[serde(default)]
    defaults: Defaults,
    models: Vec<ManifestModel>,
}

#[derive(Deserialize, Default)]
struct Defaults {
    chat: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestModel {
    pub(crate) slug: String,
    pub(crate) name: String,
    pub(crate) short_name: Option<String>,
    pub(crate) status: Status,
    pub(crate) released_at: Option<String>,
    #[serde(default)]
    adapter: ModelAdapter,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Status {
    Current,
    Legacy,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ModelAdapter {
    codex: Option<VersionRange>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionRange {
    min_version: Option<String>,
}

pub(crate) fn manifest() -> &'static Manifest {
    static PARSED: OnceLock<Manifest> = OnceLock::new();
    PARSED.get_or_init(|| Manifest::parse(MANIFEST).expect("the bundled manifest is valid"))
}

/// Strips the `openai.` prefix Codex gateways sometimes prepend to GPT slugs.
pub(crate) fn model_family(slug: &str) -> &str {
    slug.strip_prefix("openai.")
        .filter(|rest| rest.starts_with("gpt-"))
        .unwrap_or(slug)
}

impl ManifestModel {
    pub(crate) fn is_legacy(&self) -> bool {
        self.status == Status::Legacy
    }

    pub(crate) fn is_new(&self, today: i64) -> bool {
        !self.is_legacy()
            && self
                .released_at
                .as_deref()
                .and_then(days_since_epoch)
                .is_some_and(|released| (0..NEW_FOR_DAYS).contains(&(today - released)))
    }

    fn min_version(&self) -> Option<Version> {
        self.adapter
            .codex
            .as_ref()?
            .min_version
            .as_deref()
            .and_then(parse_version)
    }
}

impl Manifest {
    fn parse(text: &str) -> serde_json::Result<Self> {
        serde_json::from_str(text)
    }

    pub(crate) fn default_chat(&self) -> Option<&str> {
        self.defaults.chat.as_deref()
    }

    pub(crate) fn find(&self, slug: &str) -> Option<&ManifestModel> {
        self.models
            .iter()
            .find(|model| model.slug == slug)
            .or_else(|| {
                let family = model_family(slug);
                self.models
                    .iter()
                    .find(|model| model_family(&model.slug) == family)
            })
    }

    /// Current models omitted from `model/list` because the installed CLI predates them.
    pub(crate) fn update_required(
        &self,
        installed: Version,
        discovered_families: &HashSet<&str>,
        today: i64,
    ) -> Vec<ModelInfo> {
        self.models
            .iter()
            .filter(|entry| {
                entry.status == Status::Current
                    && !discovered_families.contains(model_family(&entry.slug))
                    && entry.min_version().is_some_and(|min| installed < min)
            })
            .map(|entry| ModelInfo {
                slug: entry.slug.clone(),
                short_name: entry
                    .short_name
                    .clone()
                    .unwrap_or_else(|| entry.name.clone()),
                name: entry.name.clone(),
                legacy: false,
                secondary: false,
                is_new: entry.is_new(today),
                update_required: true,
                efforts: Vec::new(),
                default_effort: None,
                fast_mode: false,
                ultracode: false,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_manifest_parses() {
        let parsed = Manifest::parse(MANIFEST).unwrap();
        assert_eq!(parsed.default_chat(), Some("gpt-6.3-astra"));
        let astra = parsed.find("gpt-6.3-astra").unwrap();
        assert!(!astra.is_legacy());
        assert_eq!(astra.min_version(), Some((0, 177, 3)));
        assert!(parsed.find("openai.gpt-6.3-astra").is_some());
        assert!(parsed.find("gpt-5.6-terra").unwrap().is_legacy());
    }

    #[test]
    fn astra_is_new_only_during_its_first_week() {
        let astra = manifest().find("gpt-6.3-astra").unwrap();
        let launch = days_since_epoch("2026-12-11").unwrap();
        assert!(!astra.is_new(launch - 1));
        assert!(astra.is_new(launch));
        assert!(astra.is_new(launch + 6));
        assert!(!astra.is_new(launch + 7));
    }

    #[test]
    fn model_family_strips_openai_gpt_prefix_only() {
        assert_eq!(model_family("openai.gpt-6.3-astra"), "gpt-6.3-astra");
        assert_eq!(model_family("gpt-6.3-astra"), "gpt-6.3-astra");
        assert_eq!(model_family("openai.o3"), "openai.o3");
    }

    #[test]
    fn update_required_names_missing_current_models_for_older_clis() {
        let manifest = manifest();
        let discovered = HashSet::from(["gpt-6-astra", "gpt-6.1-sol", "gpt-6-luna"]);
        let older = manifest.update_required((0, 177, 2), &discovered, 0);
        let slugs: Vec<&str> = older.iter().map(|model| model.slug.as_str()).collect();
        assert_eq!(slugs, ["gpt-6.3-astra"]);
        assert!(older[0].update_required);
        assert_eq!(older[0].name, "GPT-6.3 Astra");

        assert!(
            manifest
                .update_required((0, 177, 3), &discovered, 0)
                .is_empty()
        );
        let with_astra =
            HashSet::from(["gpt-6.3-astra", "gpt-6-astra", "gpt-6.1-sol", "gpt-6-luna"]);
        assert!(
            manifest
                .update_required((0, 177, 2), &with_astra, 0)
                .is_empty()
        );
    }
}
