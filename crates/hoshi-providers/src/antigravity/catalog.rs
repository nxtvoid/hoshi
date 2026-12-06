//! The models a session of `agy` offers: its `model` option, else `models.availableModels`, and
//! each model's thinking levels, in the `thought_level` option it shows once selected or, from
//! older releases, in the ids of `models.availableModels`, as `gemini-4-neon-high`.

use super::PROVIDER;
use hoshi_core::{Effort, ModelInfo, ProviderModels, SlashCommand};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The `thought_level` option each model showed once selected; `Value::Null` for one that
/// showed none.
pub(super) type Levels = HashMap<String, Value>;

/// The catalog a new session's answer gives, with the levels its other models showed.
pub(super) fn catalog(session: &Value, levels: &Levels) -> ProviderModels {
    let current = current_model(session);
    let current_level = config_option(session, "thought_level").unwrap_or(&Value::Null);
    let variants: Vec<&str> = session["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["modelId"].as_str())
        .collect();
    let selected_variant = session["models"]["currentModelId"].as_str();
    let mut models: Vec<ModelInfo> = models_of(session)
        .into_iter()
        .map(|(slug, name)| {
            let level = if current == Some(slug.as_str()) {
                Some(current_level)
            } else {
                levels.get(&slug)
            };
            let (efforts, default_effort) = match level.filter(|level| level.is_object()) {
                Some(level) => {
                    let efforts = sorted(
                        choices(level)
                            .iter()
                            .filter_map(|choice| effort(choice["value"].as_str()?)),
                    );
                    let default = level["currentValue"]
                        .as_str()
                        .and_then(effort)
                        .filter(|effort| efforts.contains(effort));
                    (efforts, default)
                }
                None => {
                    let prefix = format!("{slug}-");
                    let suffix = |variant: &str| effort(variant.strip_prefix(&prefix)?);
                    let efforts = sorted(variants.iter().filter_map(|variant| suffix(variant)));
                    (efforts, selected_variant.and_then(suffix))
                }
            };
            ModelInfo {
                short_name: name.strip_prefix("Claude ").unwrap_or(&name).to_owned(),
                default_effort,
                efforts,
                name,
                slug,
                legacy: false,
                secondary: false,
                is_new: false,
                update_required: false,
                fast_mode: false,
                ultracode: false,
            }
        })
        .collect();
    if models.iter().any(is_gemini) {
        for model in &mut models {
            model.secondary = !is_gemini(model);
        }
    }
    ProviderModels {
        provider: PROVIDER.into(),
        default_model: current.map(str::to_owned),
        models,
        compacts_idle_threads: false,
    }
}

/// Google's own models, listed first; the rest wait behind the picker's "Show more".
fn is_gemini(model: &ModelInfo) -> bool {
    model.name.starts_with("Gemini ")
}

/// The slug of the model the session runs.
fn current_model(session: &Value) -> Option<&str> {
    match config_option(session, "model") {
        Some(option) => option["currentValue"].as_str(),
        None => session["models"]["currentModelId"].as_str(),
    }
    .map(str::trim)
}

/// The models the session offers by slug and name, each slug once and each name told apart
/// from an earlier one it repeats. A slug is its value trimmed, as a `model:` mention has no
/// spaces; [`offered`] gives the value back. Without a `model` option, only the one it runs, as
/// no other can be selected.
pub(super) fn models_of(session: &Value) -> Vec<(String, String)> {
    let listed: Vec<(&str, Option<&str>)> = match config_option(session, "model") {
        Some(option) => choices(option)
            .into_iter()
            .filter_map(|choice| Some((choice["value"].as_str()?, choice["name"].as_str())))
            .collect(),
        None => session["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["modelId"] == session["models"]["currentModelId"])
            .filter_map(|model| Some((model["modelId"].as_str()?, model["name"].as_str())))
            .collect(),
    };
    let (mut slugs, mut names) = (HashSet::new(), HashSet::new());
    listed
        .into_iter()
        .filter_map(|(slug, name)| {
            let trimmed = slug.trim();
            if trimmed.is_empty() || !slugs.insert(trimmed) {
                return None;
            }
            let name = name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(trimmed);
            let shown = if names.insert(name.to_owned()) {
                name.to_owned()
            } else {
                format!("{name} ({trimmed})")
            };
            Some((trimmed.to_owned(), shown))
        })
        .collect()
}

fn sorted(efforts: impl Iterator<Item = Effort>) -> Vec<Effort> {
    let mut efforts: Vec<Effort> = efforts.collect();
    efforts.sort_by_key(|effort| *effort as u8);
    efforts.dedup();
    efforts
}

/// The session's config option with `id`, or of that category.
pub(super) fn config_option<'a>(session: &'a Value, id: &str) -> Option<&'a Value> {
    let options = session["configOptions"].as_array()?;
    options
        .iter()
        .find(|option| option["id"] == id)
        .or_else(|| options.iter().find(|option| option["category"] == id))
}

/// The id `session/set_config_option` takes for the session's option `id`, or of that
/// category.
pub(super) fn config_id(session: &Value, id: &str) -> String {
    config_option(session, id)
        .and_then(|option| option["id"].as_str())
        .unwrap_or(id)
        .to_owned()
}

/// The choices of a select option, those of its groups among them.
pub(super) fn choices(option: &Value) -> Vec<&Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(grouped) if entry.get("value").is_none() => grouped.iter().collect(),
            _ => vec![entry],
        })
        .collect()
}

/// Whether the session's option `id` offers `value`.
pub(super) fn offers(session: &Value, id: &str, value: &str) -> bool {
    offered(session, id, value).is_some()
}

/// The value the session's option `id` takes for `value`, which may be a slug: the choice
/// written so, else the first that trims to it.
pub(super) fn offered<'a>(session: &'a Value, id: &str, value: &str) -> Option<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let values: Vec<&str> = choices(config_option(session, id)?)
        .into_iter()
        .filter_map(|choice| choice["value"].as_str())
        .collect();
    values
        .iter()
        .find(|offered| **offered == value)
        .or_else(|| values.iter().find(|offered| offered.trim() == value))
        .copied()
}

pub(super) fn effort(value: &str) -> Option<Effort> {
    match value {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

/// The commands an `available_commands_update` lists, each name once.
pub(super) fn commands(update: &Value) -> Vec<SlashCommand> {
    let mut seen = std::collections::HashSet::new();
    update["availableCommands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|command| {
            let name = command["name"].as_str()?.trim();
            if name.is_empty() || !seen.insert(name.to_owned()) {
                return None;
            }
            Some(SlashCommand {
                name: name.to_owned(),
                description: command["description"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                argument_hint: command["input"]["hint"]
                    .as_str()
                    .map(str::trim)
                    .filter(|hint| !hint.is_empty())
                    .map(str::to_owned),
                aliases: Vec::new(),
                custom: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session() -> Value {
        json!({
            "sessionId": "s1",
            "models": {
                "availableModels": [
                    { "modelId": "gemini-4-neon-high" },
                    { "modelId": "gemini-4-neon-low" },
                    { "modelId": "gemini-4-neon-xhigh" },
                    { "modelId": "gemini-pro-orchestrator" },
                    { "modelId": "claude-sonnet-5-5-medium" },
                    { "modelId": "claude-sonnet-5-5-high" },
                ],
                "currentModelId": "gemini-4-neon-high",
            },
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gemini-4-neon",
                    "options": [
                        { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                        { "value": "gemini-pro-orchestrator", "name": "Orchestrator (Carbon)" },
                        { "value": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5" },
                    ],
                },
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{ "value": "low" }, { "value": "high" }, { "value": "xhigh" }],
                },
                {
                    "id": "mode",
                    "category": "mode",
                    "currentValue": "default",
                    "options": [{ "value": "default" }, { "value": "plan" }],
                },
            ],
        })
    }

    #[test]
    fn each_family_comes_in_the_thinking_levels_its_variants_name() {
        let catalog = catalog(&session(), &Levels::new());
        assert_eq!(catalog.default_model.as_deref(), Some("gemini-4-neon"));
        let models: Vec<_> = catalog
            .models
            .iter()
            .map(|model| {
                (
                    model.slug.as_str(),
                    model.short_name.as_str(),
                    model.efforts.clone(),
                    model.default_effort,
                )
            })
            .collect();
        assert_eq!(
            models,
            [
                (
                    "gemini-4-neon",
                    "Gemini 4 Neon",
                    vec![Effort::Low, Effort::High, Effort::Xhigh],
                    Some(Effort::High)
                ),
                (
                    "gemini-pro-orchestrator",
                    "Orchestrator (Carbon)",
                    vec![],
                    None
                ),
                (
                    "claude-sonnet-5-5",
                    "Sonnet 5.5",
                    vec![Effort::Medium, Effort::High],
                    None
                ),
            ]
        );
    }

    #[test]
    fn a_model_has_the_thinking_levels_it_showed_once_selected() {
        let levels = Levels::from([
            (
                "claude-sonnet-5-5".to_owned(),
                json!({
                    "id": "thought_level",
                    "currentValue": "medium",
                    "options": [{ "group": "Thinking", "options": [
                        { "value": "medium" }, { "value": "max" },
                    ] }],
                }),
            ),
            ("gemini-pro-orchestrator".to_owned(), Value::Null),
        ]);

        let catalog = catalog(&session(), &levels);

        let of = |slug: &str| {
            let model = catalog
                .models
                .iter()
                .find(|model| model.slug == slug)
                .unwrap();
            (model.efforts.clone(), model.default_effort)
        };
        assert_eq!(
            of("claude-sonnet-5-5"),
            (vec![Effort::Medium, Effort::Max], Some(Effort::Medium))
        );
        assert_eq!(
            of("gemini-4-neon"),
            (
                vec![Effort::Low, Effort::High, Effort::Xhigh],
                Some(Effort::High)
            )
        );
        assert_eq!(of("gemini-pro-orchestrator"), (vec![], None));
    }

    #[test]
    fn only_gemini_models_are_listed_before_show_more() {
        let listed = catalog(&session(), &Levels::new());
        let shown: Vec<(&str, bool)> = listed
            .models
            .iter()
            .map(|model| (model.slug.as_str(), model.listed_later()))
            .collect();
        assert_eq!(
            shown,
            [
                ("gemini-4-neon", false),
                ("gemini-pro-orchestrator", true),
                ("claude-sonnet-5-5", true),
            ]
        );
        assert!(listed.models.iter().all(|model| !model.legacy));

        let others = json!({
            "configOptions": [{
                "id": "model",
                "currentValue": "claude-sonnet-5-5",
                "options": [{ "value": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5" }],
            }],
        });
        assert!(!catalog(&others, &Levels::new()).models[0].listed_later());
    }

    #[test]
    fn grouped_choices_are_offered_and_each_model_is_listed_once() {
        let session = json!({
            "configOptions": [{
                "id": "model",
                "currentValue": "flash",
                "options": [
                    { "group": "Gemini", "options": [
                        { "value": "flash", "name": "Gemini Flash" },
                        { "value": " pro ", "name": "Gemini Pro" },
                    ] },
                    { "value": "flash", "name": "Again" },
                    { "value": "pro-preview", "name": "Gemini Pro" },
                    { "value": " ", "name": "Blank" },
                ],
            }],
        });

        assert!(offers(&session, "model", "pro-preview"));
        assert!(offers(&session, "model", "flash"));
        let listed = models_of(&session);
        assert!(
            listed
                .iter()
                .all(|(slug, _)| offers(&session, "model", slug))
        );
        assert_eq!(
            listed,
            [
                ("flash".to_owned(), "Gemini Flash".to_owned()),
                ("pro".to_owned(), "Gemini Pro".to_owned()),
                (
                    "pro-preview".to_owned(),
                    "Gemini Pro (pro-preview)".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn a_slug_is_its_value_trimmed_and_gives_the_value_back() {
        let session = json!({
            "configOptions": [{
                "id": "model",
                "currentValue": " pro ",
                "options": [
                    { "value": "flash", "name": "Gemini Flash" },
                    { "value": " pro ", "name": "Gemini Pro" },
                    { "value": " flash", "name": "Gemini Flash Again" },
                ],
            }],
        });

        let catalog = catalog(&session, &Levels::new());

        assert_eq!(catalog.default_model.as_deref(), Some("pro"));
        let slugs: Vec<&str> = catalog
            .models
            .iter()
            .map(|model| model.slug.as_str())
            .collect();
        assert_eq!(slugs, ["flash", "pro"]);
        assert_eq!(offered(&session, "model", "pro"), Some(" pro "));
        assert_eq!(offered(&session, "model", "flash"), Some("flash"));
        assert_eq!(offered(&session, "model", " "), None);
        assert_eq!(offered(&session, "model", "gone"), None);
    }

    #[test]
    fn without_a_model_option_only_the_model_the_session_runs_is_listed() {
        let session = json!({
            "models": {
                "availableModels": [
                    { "modelId": "gemini-flash", "name": "Gemini Flash" },
                    { "modelId": "gemini-pro" },
                ],
                "currentModelId": "gemini-pro",
            },
        });

        let catalog = catalog(&session, &Levels::new());

        assert_eq!(catalog.default_model.as_deref(), Some("gemini-pro"));
        let models: Vec<_> = catalog
            .models
            .iter()
            .map(|model| (model.slug.as_str(), model.name.as_str()))
            .collect();
        assert_eq!(models, [("gemini-pro", "gemini-pro")]);
    }

    #[test]
    fn a_session_offers_only_the_modes_it_lists() {
        assert!(offers(&session(), "mode", "plan"));
        assert!(!offers(&session(), "mode", "auto"));
    }

    #[test]
    fn commands_are_listed_once_each_with_their_hint() {
        let commands = commands(&json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "goal", "description": " Set a goal ", "input": { "hint": "what to reach" } },
                { "name": "compact", "description": "Compact the conversation", "input": { "hint": " " } },
                { "name": "goal", "description": "Again" },
                { "name": " ", "description": "Nameless" },
            ],
        }));
        assert_eq!(
            commands,
            [
                SlashCommand {
                    name: "goal".into(),
                    description: "Set a goal".into(),
                    argument_hint: Some("what to reach".into()),
                    aliases: Vec::new(),
                    custom: false,
                },
                SlashCommand {
                    name: "compact".into(),
                    description: "Compact the conversation".into(),
                    argument_hint: None,
                    aliases: Vec::new(),
                    custom: false,
                },
            ]
        );
    }
}
