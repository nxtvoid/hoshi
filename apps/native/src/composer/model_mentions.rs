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
/// short name or provider, and one of them a word of its name or short name. None for a bare
/// `@`.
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
                let own_name =
                    |token: &&str| fields[..2].iter().any(|field| starts_a_word(field, token));
                if !tokens.iter().all(|token| starts_a_word(&haystack, token))
                    || !tokens.iter().any(own_name)
                {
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

/// The short name a catalog gives a model, or its slug when none lists it.
pub fn model_label(catalogs: &[ProviderModels], provider: &str, slug: &str) -> String {
    catalogs
        .iter()
        .filter(|catalog| catalog.provider == provider)
        .flat_map(|catalog| &catalog.models)
        .find(|model| model.slug == slug)
        .map_or_else(|| slug.to_owned(), |model| model.short_name.clone())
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

/// The model `text` names at `at`, where `model:` starts a word and a provider hoshi runs
/// follows it.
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
    crate::providers::known(provider)?;
    let slug = rest[provider_length..].strip_prefix('/')?;
    let slug_length = slug
        .find(|char: char| !(char.is_ascii_alphanumeric() || "._:/()[]-".contains(char)))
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

/// Where `text` writes inline code as Markdown reads it, its backticks included: a run of
/// backticks closes at the next run as long, and a backslash before one keeps it from opening.
fn inline_code(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (at, _) in text.match_indices('`') {
        match runs.last_mut() {
            Some(run) if run.end == at => run.end += 1,
            _ => runs.push(at..at + 1),
        }
    }
    let mut code = Vec::new();
    let mut next = 0;
    while let Some(run) = runs.get(next) {
        let backslashes = bytes[..run.start]
            .iter()
            .rev()
            .take_while(|byte| **byte == b'\\')
            .count();
        let open = run.start + backslashes % 2..run.end;
        let close = runs[next + 1..]
            .iter()
            .position(|close| !open.is_empty() && close.len() == open.len());
        next += 1;
        if let Some(offset) = close {
            code.push(open.start..runs[next + offset].end);
            next += offset + 1;
        }
    }
    code
}

/// Every model `text` names outside inline code, in order and never overlapping.
pub fn written_models(text: &str) -> Vec<WrittenModel> {
    if !text.contains(PREFIX) {
        return Vec::new();
    }
    let code = inline_code(text);
    let mut found: Vec<WrittenModel> = Vec::new();
    for (at, _) in text.match_indices(PREFIX) {
        if found.last().is_some_and(|last| at < last.range.end)
            || code.iter().any(|code| code.contains(&at))
        {
            continue;
        }
        found.extend(written_model_at(text, at));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{model_mention_source, rank_model_mentions, written_model_at, written_models};
    use hoshi_core::{FavoriteModel, ModelInfo, ProviderModels};

    fn model(slug: &str, name: &str, short_name: &str, legacy: bool) -> ModelInfo {
        ModelInfo {
            slug: slug.into(),
            name: name.into(),
            short_name: short_name.into(),
            legacy,
            secondary: false,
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
        assert_eq!(rank("gpt:codex", &[]), ["model:codex/gpt-6.1"]);
    }

    #[test]
    fn a_provider_alone_lists_none_of_its_models() {
        for query in ["co", "cod", "codex", "copilot", "code"] {
            assert!(rank(query, &[]).is_empty(), "{query}");
        }
    }

    #[test]
    fn an_empty_catalog_offers_nothing() {
        assert!(rank_model_mentions(&[], &[], "opus", label).is_empty());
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
    fn an_exact_name_beats_a_favorite() {
        let catalogs = [ProviderModels {
            provider: "claudeCode".into(),
            default_model: None,
            models: vec![
                model("claude-opus-5-5", "Claude Opus 5.5", "Opus 5.5", false),
                model(
                    "claude-opus-5-5-fast",
                    "Claude Opus 5.5 Fast",
                    "Opus 5.5 Fast",
                    false,
                ),
            ],
            compacts_idle_threads: false,
        }];
        let starred = [FavoriteModel {
            provider: "claudeCode".into(),
            model: "claude-opus-5-5-fast".into(),
        }];
        let first = |query: &str| {
            rank_model_mentions(&catalogs, &starred, query, label)[0]
                .model
                .slug
                .clone()
        };
        assert_eq!(first("opus 5.5"), "claude-opus-5-5");
        assert_eq!(first("opus"), "claude-opus-5-5-fast");
    }

    #[test]
    fn written_models_never_overlap_nor_come_from_inline_code() {
        let found = |text: &str| -> Vec<String> {
            written_models(text)
                .into_iter()
                .map(|found| text[found.range].to_owned())
                .collect()
        };
        assert_eq!(
            found("ñ model:codex/a(model:codex/b) model:codex/c"),
            ["model:codex/a(model:codex/b)", "model:codex/c"]
        );
        assert_eq!(
            found("run `use model:codex/a now` with model:codex/b"),
            ["model:codex/b"]
        );
        for code in [
            "``use model:codex/a``",
            "` model:codex/a `",
            "`` a ` model:codex/a ``",
            r"\\`use model:codex/a`",
            r"`a\` ` model:codex/a `",
        ] {
            assert!(found(code).is_empty(), "{code}");
        }
        for outside in [
            "`a ` model:codex/a `c`",
            r"\`use model:codex/a \`",
            "`use model:codex/a ``",
            "it's a lone ` model:codex/a",
        ] {
            assert_eq!(found(outside), ["model:codex/a"], "{outside}");
        }
    }

    #[test]
    fn written_models_are_read_back_without_the_sentence_around_them() {
        let text = "use model:claudeCode/claude-opus-5-5, then (model:codex/gpt-6.1). Or model:copilot/b(c)";
        let found: Vec<(String, String, &str)> = text
            .match_indices("model:")
            .filter_map(|(at, _)| written_model_at(text, at))
            .map(|found| (found.provider, found.model, &text[found.range]))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "claudeCode".into(),
                    "claude-opus-5-5".into(),
                    "model:claudeCode/claude-opus-5-5"
                ),
                ("codex".into(), "gpt-6.1".into(), "model:codex/gpt-6.1"),
                ("copilot".into(), "b(c)".into(), "model:copilot/b(c)"),
            ]
        );
        assert_eq!(written_model_at("supermodel:codex/b", 5), None);
        assert_eq!(written_model_at("model:/b", 0), None);
        assert_eq!(written_model_at("model:codex/.", 0), None);
    }

    #[test]
    fn every_provider_hoshi_runs_makes_a_written_model() {
        for provider in ["claudeCode", "codex", "copilot", "antigravity"] {
            let text = format!("model:{provider}/some-model");
            assert!(written_model_at(&text, 0).is_some(), "{text}");
        }
    }

    #[test]
    fn a_picked_model_is_read_back_from_its_mention() {
        for slug in ["flash", "pro", "gemini-4-neon"] {
            let text = format!("ask {} now", model_mention_source("antigravity", slug));
            let found = written_model_at(&text, 4).unwrap();
            assert_eq!(
                (found.provider.as_str(), found.model.as_str()),
                ("antigravity", slug)
            );
            assert_eq!(
                &text[found.range],
                model_mention_source("antigravity", slug)
            );
        }
    }

    #[test]
    fn only_a_provider_hoshi_runs_makes_a_written_model() {
        for text in [
            "model:meta-llama/Llama-3.1-8B",
            "model:claude/claude-opus-5-5",
            "model:Codex/gpt-6.1",
            "model:a/b",
        ] {
            assert_eq!(written_model_at(text, 0), None, "{text}");
        }
    }

    #[test]
    fn a_slug_ends_at_the_first_character_no_slug_has() {
        for text in [
            "model:codex/gpt-6.1…",
            "model:codex/gpt-6.1*",
            "model:codex/gpt-6.1**,",
            "model:codex/gpt-6.1;then",
            "model:codex/gpt-6.1!",
            "model:codex/gpt-6.1`",
        ] {
            let found = written_model_at(text, 0).unwrap();
            assert_eq!(found.model, "gpt-6.1", "{text}");
            assert_eq!(&text[found.range], "model:codex/gpt-6.1", "{text}");
        }
        let found = written_model_at("model:copilot/gpt-6.1[1m].", 0).unwrap();
        assert_eq!(found.model, "gpt-6.1[1m]");
    }
}
