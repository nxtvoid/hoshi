//! The models a session of `agy` offers: families in its `model` option, and each family's
//! thinking levels in the ids of `models.availableModels`, as `gemini-4-neon-high`.

use super::PROVIDER;
use hoshi_core::{Effort, ModelInfo, ProviderModels, SlashCommand};
use serde_json::Value;

/// The catalog a new session's answer gives.
pub(super) fn catalog(session: &Value) -> ProviderModels {
    let Some(option) = config_option(session, "model") else {
        return ProviderModels {
            provider: PROVIDER.into(),
            ..ProviderModels::default()
        };
    };
    let variants: Vec<&str> = session["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["modelId"].as_str())
        .collect();
    let default_effort = config_option(session, "thought_level")
        .and_then(|option| option["currentValue"].as_str())
        .and_then(effort);
    let models = option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|choice| {
            let slug = choice["value"].as_str()?.to_owned();
            let name = choice["name"].as_str().unwrap_or(&slug).to_owned();
            let efforts = efforts_of(&slug, &variants);
            Some(ModelInfo {
                short_name: name.strip_prefix("Claude ").unwrap_or(&name).to_owned(),
                default_effort: default_effort.filter(|effort| efforts.contains(effort)),
                efforts,
                name,
                slug,
                legacy: false,
                is_new: false,
                update_required: false,
                fast_mode: false,
                ultracode: false,
            })
        })
        .collect();
    ProviderModels {
        provider: PROVIDER.into(),
        default_model: option["currentValue"].as_str().map(str::to_owned),
        models,
        compacts_idle_threads: false,
    }
}

/// The session's config option with `id`, or of that category.
pub(super) fn config_option<'a>(session: &'a Value, id: &str) -> Option<&'a Value> {
    let options = session["configOptions"].as_array()?;
    options
        .iter()
        .find(|option| option["id"] == id)
        .or_else(|| options.iter().find(|option| option["category"] == id))
}

/// Whether the session's option `id` offers `value`.
pub(super) fn offers(session: &Value, id: &str, value: &str) -> bool {
    config_option(session, id).is_some_and(|option| {
        option["options"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|choice| choice["value"] == value)
    })
}

/// The thinking levels `family` comes in, lowest first.
fn efforts_of(family: &str, variants: &[&str]) -> Vec<Effort> {
    let prefix = format!("{family}-");
    let mut efforts: Vec<Effort> = variants
        .iter()
        .filter_map(|variant| effort(variant.strip_prefix(&prefix)?))
        .collect();
    efforts.sort_by_key(|effort| *effort as u8);
    efforts.dedup();
    efforts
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
        let catalog = catalog(&session());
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
                    Some(Effort::High)
                ),
            ]
        );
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
