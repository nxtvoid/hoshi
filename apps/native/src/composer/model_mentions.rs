//! Models an `@` mention offers, such as `@opus` or `@opus:copilot`, and the
//! `model:<provider>/<model>` the prompt writes for the one picked, which names the model to
//! delegate to without changing the thread's.

use hoshi_core::{FavoriteModel, ModelInfo, ProviderModels};
use std::ops::Range;

const LIMIT: usize = 8;
const EXACT_NAME_SCORE: i32 = -1000;
const FAVORITE_BOOST: i32 = 24;

#[derive(Clone, Debug, PartialEq)]
pub struct ModelMention {
    pub provider: String,
    pub model: ModelInfo,
}

/// The searches a query stands for: `:` and `/` split words, since a mention has no spaces,
/// and `-` too when keeping it finds nothing. One letter finds no model, so files keep the
/// menu.
fn searches(query: &str) -> Vec<String> {
    let collapse = |text: String| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let spaced = collapse(query.replace([':', '/'], " "));
    let unhyphenated = collapse(spaced.replace('-', " "));
    if unhyphenated.chars().filter(|char| *char != ' ').count() < 2 {
        return Vec::new();
    }
    if unhyphenated == spaced {
        vec![spaced]
    } else {
        vec![spaced, unhyphenated]
    }
}

fn starts_a_word(haystack: &str, token: &str) -> bool {
    haystack.match_indices(token).any(|(at, _)| {
        haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric())
    })
}

/// Lower is better: an exact field, then its start, the start of one of its words, then
/// anywhere in it, each a step worse per field down the list.
fn token_score(fields: &[String], token: &str) -> Option<i32> {
    fields
        .iter()
        .enumerate()
        .filter_map(|(index, field)| {
            let base = index as i32 * 10;
            if field == token {
                Some(base)
            } else if field.starts_with(token) {
                Some(base + 2)
            } else if starts_a_word(field, token) {
                Some(base + 4)
            } else if field.contains(token) {
                Some(base + 6)
            } else {
                None
            }
        })
        .min()
}

/// The models `query` names, best first: every word of it starts a word of the model's name,
/// short name or provider. None for a bare `@`.
pub fn rank_model_mentions(
    catalogs: &[ProviderModels],
    favorites: &[FavoriteModel],
    query: &str,
    provider_label: impl Fn(&str) -> String,
) -> Vec<ModelMention> {
    let candidates: Vec<(ModelMention, Vec<String>, bool)> = catalogs
        .iter()
        .flat_map(|catalog| {
            let label = provider_label(&catalog.provider).to_lowercase();
            catalog
                .models
                .iter()
                .filter(|model| !model.legacy && !model.update_required)
                .map(move |model| {
                    let fields = vec![
                        model.name.to_lowercase(),
                        model.short_name.to_lowercase(),
                        catalog.provider.to_lowercase(),
                        label.clone(),
                        model.slug.to_lowercase(),
                    ];
                    let favorite = favorites.iter().any(|favorite| {
                        favorite.provider == catalog.provider && favorite.model == model.slug
                    });
                    let mention = ModelMention {
                        provider: catalog.provider.clone(),
                        model: model.clone(),
                    };
                    (mention, fields, favorite)
                })
        })
        .collect();
    for words in searches(&query.to_lowercase()) {
        let tokens: Vec<&str> = words.split(' ').collect();
        let mut ranked: Vec<(i32, bool, usize, &ModelMention)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(order, (mention, fields, favorite))| {
                let haystack = fields[..4].join(" ");
                if !tokens.iter().all(|token| starts_a_word(&haystack, token)) {
                    return None;
                }
                let score = if fields[0] == words || fields[1] == words {
                    EXACT_NAME_SCORE
                } else {
                    tokens
                        .iter()
                        .map(|token| token_score(fields, token))
                        .sum::<Option<i32>>()?
                };
                let score = if *favorite {
                    score - FAVORITE_BOOST
                } else {
                    score
                };
                Some((score, *favorite, order, mention))
            })
            .collect();
        if ranked.is_empty() {
            continue;
        }
        ranked.sort_by_key(|(score, favorite, order, _)| (*score, !*favorite, *order));
        return ranked
            .into_iter()
            .take(LIMIT)
            .map(|(_, _, _, mention)| mention.clone())
            .collect();
    }
    Vec::new()
}

/// How the prompt names a model. No `@`, which would read as a file.
pub fn model_mention_source(provider: &str, slug: &str) -> String {
    format!("model:{provider}/{slug}")
}

const PREFIX: &str = "model:";

/// A `model:<provider>/<model>` written in text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenModel {
    pub provider: String,
    pub model: String,
    pub range: Range<usize>,
}

/// Trailing punctuation the sentence adds, and closing brackets the slug does not open.
fn trim_slug(slug: &str) -> &str {
    let mut end = slug.len();
    while let Some(last) = slug[..end].chars().next_back() {
        let opening = match last {
            '.' | ';' | ':' | '!' | '?' => {
                end -= 1;
                continue;
            }
            ')' => '(',
            ']' => '[',
            _ => break,
        };
        let kept = &slug[..end];
        if kept.matches(last).count() <= kept.matches(opening).count() {
            break;
        }
        end -= 1;
    }
    &slug[..end]
}

/// The model `text` names at `at`, where `model:` starts a word.
pub fn written_model_at(text: &str, at: usize) -> Option<WrittenModel> {
    let before = text[..at].chars().next_back();
    if before.is_some_and(|before| !(before.is_whitespace() || ",([\"'".contains(before))) {
        return None;
    }
    let rest = text[at..].strip_prefix(PREFIX)?;
    let provider_length = rest
        .find(|char: char| !(char.is_ascii_alphanumeric() || char == '_' || char == '-'))
        .unwrap_or(rest.len());
    let provider = &rest[..provider_length];
    if !provider
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
    {
        return None;
    }
    let slug = rest[provider_length..].strip_prefix('/')?;
    let slug_length = slug
        .find(|char: char| char.is_whitespace() || ",\"'".contains(char))
        .unwrap_or(slug.len());
    let model = trim_slug(&slug[..slug_length]);
    if model.is_empty() {
        return None;
    }
    let end = at + PREFIX.len() + provider.len() + 1 + model.len();
    Some(WrittenModel {
        provider: provider.to_owned(),
        model: model.to_owned(),
        range: at..end,
    })
}

#[cfg(test)]
mod tests {
    use super::{model_mention_source, rank_model_mentions, written_model_at};
    use hoshi_core::{FavoriteModel, ModelInfo, ProviderModels};

    fn model(slug: &str, name: &str, short_name: &str, legacy: bool) -> ModelInfo {
        ModelInfo {
            slug: slug.into(),
            name: name.into(),
            short_name: short_name.into(),
            legacy,
            is_new: false,
            update_required: false,
            efforts: Vec::new(),
            default_effort: None,
            fast_mode: false,
            ultracode: false,
        }
    }

    fn catalogs() -> Vec<ProviderModels> {
        let catalog = |provider: &str, models: Vec<ModelInfo>| ProviderModels {
            provider: provider.into(),
            default_model: None,
            models,
            compacts_idle_threads: false,
        };
        vec![
            catalog(
                "claudeCode",
                vec![
                    model(
                        "claude-sonnet-5-5",
                        "Claude Sonnet 5.5",
                        "Sonnet 5.5",
                        false,
                    ),
                    model("claude-opus-5-5", "Claude Opus 5.5", "Opus 5.5", false),
                    model("claude-opus-4-1", "Claude Opus 4.1", "Opus 4.1", true),
                ],
            ),
            catalog(
                "copilot",
                vec![model(
                    "claude-opus-5.5",
                    "Claude Opus 5.5",
                    "Opus 5.5",
                    false,
                )],
            ),
            catalog("codex", vec![model("gpt-6.1", "GPT-6.1", "6.1", false)]),
        ]
    }

    fn label(provider: &str) -> String {
        match provider {
            "claudeCode" => "Claude Code".into(),
            "copilot" => "Copilot".into(),
            _ => "Codex".into(),
        }
    }

    fn rank(query: &str, favorites: &[FavoriteModel]) -> Vec<String> {
        rank_model_mentions(&catalogs(), favorites, query, label)
            .into_iter()
            .map(|found| model_mention_source(&found.provider, &found.model.slug))
            .collect()
    }

    #[test]
    fn a_bare_or_one_letter_mention_offers_no_model() {
        for query in ["", "o", "-", ":/-/:", "o:"] {
            assert!(rank(query, &[]).is_empty(), "{query}");
        }
    }

    #[test]
    fn a_model_comes_from_every_provider_that_serves_it_but_not_legacy() {
        assert_eq!(
            rank("opus", &[]),
            [
                "model:claudeCode/claude-opus-5-5",
                "model:copilot/claude-opus-5.5"
            ]
        );
    }

    #[test]
    fn colons_slashes_and_hyphens_split_words() {
        assert_eq!(rank("opus:copilot", &[]), ["model:copilot/claude-opus-5.5"]);
        assert_eq!(rank("codex/gpt", &[]), ["model:codex/gpt-6.1"]);
        assert_eq!(rank("gpt-6.1", &[]), ["model:codex/gpt-6.1"]);
        assert_eq!(rank("code-opus", &[]), ["model:claudeCode/claude-opus-5-5"]);
    }

    #[test]
    fn words_that_only_sit_inside_a_name_find_nothing() {
        for query in ["pus", "src", "laude"] {
            assert!(rank(query, &[]).is_empty(), "{query}");
        }
    }

    #[test]
    fn an_exact_name_then_favorites_come_first() {
        assert_eq!(
            rank("sonnet 5.5", &[])[0],
            "model:claudeCode/claude-sonnet-5-5"
        );
        let starred = FavoriteModel {
            provider: "copilot".into(),
            model: "claude-opus-5.5".into(),
        };
        assert_eq!(rank("opus", &[starred])[0], "model:copilot/claude-opus-5.5");
    }

    #[test]
    fn written_models_are_read_back_without_the_sentence_around_them() {
        let text = "use model:claude/claude-opus-5-5, then (model:codex/gpt-6.1). Or model:a/b(c)";
        let found: Vec<(String, String, &str)> = text
            .match_indices("model:")
            .filter_map(|(at, _)| written_model_at(text, at))
            .map(|found| (found.provider, found.model, &text[found.range]))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "claude".into(),
                    "claude-opus-5-5".into(),
                    "model:claude/claude-opus-5-5"
                ),
                ("codex".into(), "gpt-6.1".into(), "model:codex/gpt-6.1"),
                ("a".into(), "b(c)".into(), "model:a/b(c)"),
            ]
        );
        assert_eq!(written_model_at("supermodel:a/b", 5), None);
        assert_eq!(written_model_at("model:/b", 0), None);
        assert_eq!(written_model_at("model:9a/b", 0), None);
        assert_eq!(written_model_at("model:a/.", 0), None);
    }
}
