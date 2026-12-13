//! What Codex's app-server says of its models, the account signed in and the plan's limits.

use super::PROVIDER;
use super::items::effort;
use super::models::{Manifest, manifest, model_family};
use crate::version::Version;
use hoshi_core::{
    BankedGrant, BankedResets, Effort, ExtraUsage, ModelInfo, ProviderAccount, ProviderModels,
    ProviderPlan, ResetKind, SpendUnit, UsageLimits, UsageWindow, UsageWindowKind,
};
use serde_json::Value;
use std::collections::HashSet;

const SESSION_MINUTES: u32 = 5 * 60;
const WEEK_MINUTES: u32 = 7 * 24 * 60;
const MONTH_MINUTES: u32 = 30 * 24 * 60;
/// The effort that also hands work to subagents on its own, as hoshi's ultracode does.
pub(crate) const ULTRA_EFFORT: &str = "ultra";
/// The service tiers that make a model faster.
const FAST_TIERS: [&str; 2] = ["fast", "priority"];
/// Current chat defaults tried before Codex's own `isDefault` when the manifest default is absent.
const PREFERRED_CURRENT_DEFAULTS: [&str; 1] = ["gpt-6-astra"];
/// Legacy chat defaults tried only when Codex names no `isDefault` of its own.
const PREFERRED_FALLBACK_DEFAULTS: [&str; 2] = ["gpt-5.6-sol", "gpt-5.6-terra"];

/// The models `model/list` offered, hidden ones left out, classified by the bundled manifest
/// and preceded by current models that need a newer Codex CLI.
pub(crate) fn catalog(models: &[Value], version: Option<Version>, today: i64) -> ProviderModels {
    catalog_with(models, manifest(), version, today)
}

fn catalog_with(
    models: &[Value],
    manifest: &Manifest,
    version: Option<Version>,
    today: i64,
) -> ProviderModels {
    let visible: Vec<&Value> = models
        .iter()
        .filter(|model| model["hidden"] != true)
        .collect();
    let discovered: Vec<ModelInfo> = visible
        .iter()
        .filter_map(|model| model_info(model, manifest, today))
        .collect();
    let default_model = pick_default(&visible, &discovered, manifest);
    let mut listed = match version {
        Some(installed) => {
            let families: HashSet<&str> = discovered
                .iter()
                .map(|model| model_family(&model.slug))
                .collect();
            manifest.update_required(installed, &families, today)
        }
        None => Vec::new(),
    };
    listed.extend(discovered);
    ProviderModels {
        provider: PROVIDER.into(),
        default_model,
        models: listed,
        ..ProviderModels::default()
    }
}

fn pick_default(
    visible: &[&Value],
    discovered: &[ModelInfo],
    manifest: &Manifest,
) -> Option<String> {
    let find = |wanted: &str| {
        discovered
            .iter()
            .find(|model| model.slug == wanted)
            .or_else(|| {
                let family = model_family(wanted);
                discovered
                    .iter()
                    .find(|model| model_family(&model.slug) == family)
            })
            .map(|model| model.slug.clone())
    };
    manifest
        .default_chat()
        .and_then(find)
        .or_else(|| PREFERRED_CURRENT_DEFAULTS.into_iter().find_map(find))
        .or_else(|| {
            visible
                .iter()
                .find(|model| model["isDefault"] == true)
                .and_then(|model| slug(model))
        })
        .or_else(|| PREFERRED_FALLBACK_DEFAULTS.into_iter().find_map(find))
        .or_else(|| discovered.first().map(|model| model.slug.clone()))
}

pub(crate) fn slug(model: &Value) -> Option<String> {
    model["model"]
        .as_str()
        .or_else(|| model["id"].as_str())
        .filter(|slug| !slug.is_empty())
        .map(str::to_owned)
}

fn model_info(model: &Value, manifest: &Manifest, today: i64) -> Option<ModelInfo> {
    let slug = slug(model)?;
    let entry = manifest.find(&slug);
    let name = model["displayName"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| entry.map(|entry| entry.name.as_str()))
        .unwrap_or(&slug)
        .to_owned();
    let short_name = entry
        .and_then(|entry| entry.short_name.clone())
        .unwrap_or_else(|| name.clone());
    let supported: Vec<&str> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| option["reasoningEffort"].as_str())
        .collect();
    let efforts: Vec<Effort> = supported.iter().filter_map(|value| effort(value)).collect();
    let default_effort =
        if model_family(&slug) == "gpt-6-astra" && efforts.contains(&Effort::Medium) {
            Some(Effort::Medium)
        } else {
            model["defaultReasoningEffort"].as_str().and_then(effort)
        };
    let legacy = entry.is_some_and(super::models::ManifestModel::is_legacy);
    Some(ModelInfo {
        short_name,
        name,
        slug,
        legacy,
        secondary: false,
        is_new: !legacy && entry.is_some_and(|entry| entry.is_new(today)),
        update_required: false,
        efforts,
        default_effort,
        fast_mode: fast_tier(model).is_some(),
        ultracode: supported.contains(&ULTRA_EFFORT),
    })
}

/// The service tier a fast run of `model` asks for, when it has one.
pub(crate) fn fast_tier(model: &Value) -> Option<String> {
    let tiers = model["serviceTiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tier| tier["id"].as_str())
        .chain(
            model["additionalSpeedTiers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
    tiers
        .into_iter()
        .find(|tier| FAST_TIERS.contains(tier))
        .map(str::to_owned)
}

/// The plan's limits from `account/rateLimits/read`.
pub(crate) fn usage_limits(response: &Value) -> UsageLimits {
    let snapshot = match &response["rateLimitsByLimitId"]["codex"] {
        Value::Null => &response["rateLimits"],
        codex => codex,
    };
    UsageLimits {
        windows: windows(snapshot),
        banked_resets: banked_resets(&response["rateLimitResetCredits"]),
        account: None,
        extra_usage: extra_usage(snapshot),
    }
}

/// The workspace's monthly credit limit for this member, and the credits bought ahead.
/// `None` when the plan has neither.
fn extra_usage(snapshot: &Value) -> Option<ExtraUsage> {
    let individual = &snapshot["individualLimit"];
    let used = credits(&individual["used"]);
    let limit = credits(&individual["limit"]).filter(|_| used.is_some());
    let bought = &snapshot["credits"];
    let balance = credits(&bought["balance"]).filter(|_| bought["hasCredits"] == true);
    let unlimited = bought["unlimited"] == true;
    if limit.is_none() && balance.is_none() && !unlimited {
        return None;
    }
    Some(ExtraUsage {
        unit: SpendUnit::Credits { exponent: 2 },
        used: used.filter(|_| limit.is_some()),
        limit,
        balance,
        unlimited,
        resets_at: individual["resetsAt"]
            .as_i64()
            .filter(|_| limit.is_some())
            .and_then(rfc3339),
    })
}

/// A credit amount written as a decimal, such as `"12.5"`, in hundredths.
fn credits(amount: &Value) -> Option<u64> {
    let text = amount.as_str()?.trim();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(fraction) {
        return None;
    }
    let cents: u64 = format!("{:0<2}", &fraction[..fraction.len().min(2)])
        .parse()
        .ok()?;
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)
}

/// The windows a mid-turn `account/rateLimits/updated` reports; `None` when it reports none
/// of the plan's own.
pub(crate) fn usage_update(params: &Value) -> Option<UsageLimits> {
    let windows = windows(&params["rateLimits"]);
    if windows.is_empty() {
        return None;
    }
    Some(UsageLimits {
        windows,
        banked_resets: None,
        account: None,
        extra_usage: extra_usage(&params["rateLimits"]),
    })
}

/// When a plan whose limit was reached can run again: once every window used up resets.
/// `None` when none is used up or one does not tell when it resets.
pub(crate) fn resets_at(limits: &UsageLimits) -> Option<String> {
    let mut used_up = limits
        .windows
        .iter()
        .filter(|window| window.used_percent >= 100)
        .peekable();
    used_up.peek()?;
    used_up
        .map(|window| {
            let at = window.resets_at.as_deref()?;
            chrono::DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|time| (time, at))
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max_by_key(|(time, _)| *time)
        .map(|(_, at)| at.to_owned())
}

/// The plan's rolling windows. A snapshot of another limit, such as one model's, has none.
/// A month-long window, as free plans have, counts as weekly: hoshi has no longer kind.
fn windows(snapshot: &Value) -> Vec<UsageWindow> {
    if snapshot["limitId"]
        .as_str()
        .is_some_and(|limit| limit != "codex")
    {
        return Vec::new();
    }
    let monthly = matches!(snapshot["planType"].as_str(), Some("free" | "go"));
    let positions = [
        (
            &snapshot["primary"],
            if monthly {
                MONTH_MINUTES
            } else {
                SESSION_MINUTES
            },
        ),
        (&snapshot["secondary"], WEEK_MINUTES),
    ];
    positions
        .into_iter()
        .filter_map(|(window, fallback)| {
            let used = window["usedPercent"].as_f64()?;
            let minutes = window["windowDurationMins"]
                .as_u64()
                .map_or(fallback, |minutes| minutes as u32);
            Some(UsageWindow {
                kind: if minutes >= WEEK_MINUTES {
                    UsageWindowKind::Weekly
                } else {
                    UsageWindowKind::Session
                },
                model: None,
                used_percent: used.clamp(0.0, 100.0).round() as u8,
                window_minutes: minutes,
                resets_at: window["resetsAt"].as_i64().and_then(rfc3339),
            })
        })
        .collect()
}

fn banked_resets(summary: &Value) -> Option<BankedResets> {
    let count = summary["availableCount"].as_u64()?;
    let available: Vec<&Value> = summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|credit| credit["status"] == "available")
        .collect();
    let mut expiries: Vec<i64> = available
        .iter()
        .filter_map(|credit| credit["expiresAt"].as_i64())
        .collect();
    expiries.sort_unstable();
    Some(BankedResets {
        count: count as u32,
        next_grant_id: available
            .iter()
            .find_map(|credit| credit["id"].as_str().map(str::to_owned)),
        expires_at: expiries.into_iter().filter_map(rfc3339).collect(),
        grants: by_kind(&available),
    })
}

/// One entry per kind of reset the available credits refill, spending the one that expires
/// first; none when a credit doesn't say what it refills.
fn by_kind(available: &[&Value]) -> Vec<BankedGrant> {
    let kinds: Option<Vec<(ResetKind, &str, Option<i64>)>> = available
        .iter()
        .map(|credit| {
            let kind = match credit["resetType"].as_str()? {
                "session" => ResetKind::Session,
                "weekly" => ResetKind::Weekly,
                "full" => ResetKind::Full,
                _ => return None,
            };
            Some((kind, credit["id"].as_str()?, credit["expiresAt"].as_i64()))
        })
        .collect();
    let Some(kinds) = kinds else {
        return Vec::new();
    };
    [ResetKind::Session, ResetKind::Weekly, ResetKind::Full]
        .into_iter()
        .filter_map(|kind| {
            let mut credits: Vec<_> = kinds.iter().filter(|credit| credit.0 == kind).collect();
            credits.sort_by_key(|(_, _, expires)| (expires.is_none(), *expires));
            let (_, id, expires) = credits.first()?;
            Some(BankedGrant {
                id: (*id).to_owned(),
                kind,
                resets: credits.len() as u32,
                expires_at: expires.and_then(rfc3339),
            })
        })
        .collect()
}

fn rfc3339(seconds: i64) -> Option<String> {
    (seconds > 0)
        .then(|| chrono::DateTime::from_timestamp(seconds, 0))
        .flatten()
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Who `account/read` says is signed in; `None` when no one is.
pub(crate) fn account(response: &Value) -> Option<ProviderAccount> {
    let account = &response["account"];
    if account.is_null() {
        return None;
    }
    Some(ProviderAccount {
        email: account["email"].as_str().map(str::to_owned),
        plan: match account["planType"].as_str() {
            Some("pro" | "prolite" | "promax") => Some(ProviderPlan::Pro),
            Some("team" | "business" | "self_serve_business_prolite") => Some(ProviderPlan::Team),
            Some(plan) if plan.starts_with("enterprise") || plan == "ent26" => {
                Some(ProviderPlan::Enterprise)
            }
            _ => None,
        },
    })
}

/// Whether `account/read` says the CLI needs a login before it can run.
pub(crate) fn signed_out(response: &Value) -> bool {
    response["account"].is_null() && response["requiresOpenaiAuth"] == true
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoshi_core::Effort;
    use serde_json::json;

    #[test]
    fn the_model_list_becomes_the_catalog() {
        let response: Value = serde_json::from_str(r#"{"data":[{"id":"gpt-6-luna","model":"gpt-6-luna","displayName":"GPT-6-Luna","description":"Fast and affordable model for easier tasks.","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low","description":"Fast"},{"reasoningEffort":"medium","description":"Balanced"},{"reasoningEffort":"xhigh","description":"Extra high"},{"reasoningEffort":"max","description":"Maximum"}],"defaultReasoningEffort":"medium","inputModalities":["text","image"],"additionalSpeedTiers":[],"serviceTiers":[],"defaultServiceTier":null,"isDefault":true},{"id":"gpt-5.6-terra","model":"gpt-5.6-terra","displayName":"GPT-5.6-Terra","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low","description":""},{"reasoningEffort":"ultra","description":"Maximum reasoning with automatic task delegation"}],"defaultReasoningEffort":"low","serviceTiers":[{"id":"priority","name":"Fast","description":""}],"isDefault":false},{"id":"codex-internal","model":"codex-internal","displayName":"Internal","hidden":true,"supportedReasoningEfforts":[],"defaultReasoningEffort":"low","isDefault":false}],"nextCursor":null}"#).unwrap();

        let catalog = catalog(response["data"].as_array().unwrap(), Some((0, 177, 3)), 0);

        assert_eq!(catalog.provider, "codex");
        assert_eq!(catalog.default_model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(catalog.models.len(), 2);
        let luna = &catalog.models[0];
        assert_eq!(luna.name, "GPT-6-Luna");
        assert!(!luna.legacy && !luna.update_required);
        assert_eq!(
            luna.efforts,
            [Effort::Low, Effort::Medium, Effort::Xhigh, Effort::Max]
        );
        assert_eq!(luna.default_effort, Some(Effort::Medium));
        assert!(!luna.fast_mode && !luna.ultracode);
        let terra = &catalog.models[1];
        assert!(terra.legacy && !terra.update_required);
        assert_eq!(terra.efforts, [Effort::Low]);
        assert!(terra.fast_mode && terra.ultracode);
        assert_eq!(fast_tier(&response["data"][1]).as_deref(), Some("priority"));
    }

    #[test]
    fn gpt_6_3_astra_is_the_default_and_older_clis_ask_for_an_update() {
        let with_astra = vec![
            json!({
                "model": "gpt-6-astra",
                "displayName": "GPT-6 Astra",
                "isDefault": true,
                "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }, { "reasoningEffort": "high" }],
                "defaultReasoningEffort": "high",
            }),
            json!({
                "model": "gpt-6.3-astra",
                "displayName": "GPT-6.3 Astra",
                "isDefault": false,
                "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }, { "reasoningEffort": "high" }],
                "defaultReasoningEffort": "high",
            }),
        ];
        let latest = catalog(&with_astra, Some((0, 177, 3)), 0);
        assert_eq!(latest.default_model.as_deref(), Some("gpt-6.3-astra"));
        assert!(latest.models.iter().all(|model| !model.update_required));
        let astra6 = latest
            .models
            .iter()
            .find(|model| model.slug == "gpt-6-astra")
            .unwrap();
        assert_eq!(astra6.default_effort, Some(Effort::Medium));
        let astra63 = latest
            .models
            .iter()
            .find(|model| model.slug == "gpt-6.3-astra")
            .unwrap();
        assert_eq!(astra63.default_effort, Some(Effort::High));

        let without_astra = vec![
            json!({ "model": "gpt-6.1-sol", "displayName": "GPT-6.1 Sol", "isDefault": true }),
            json!({ "model": "gpt-6-astra", "displayName": "GPT-6 Astra", "isDefault": false }),
            json!({ "model": "gpt-6-luna", "displayName": "GPT-6 Luna", "isDefault": false }),
            json!({ "model": "gpt-6-sol", "displayName": "GPT-6 Sol", "isDefault": false }),
            json!({ "model": "gpt-6.4-nova", "displayName": "GPT-6.4 Nova", "isDefault": false }),
        ];
        let older = catalog(&without_astra, Some((0, 177, 2)), 0);
        assert_eq!(older.default_model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(older.models[0].slug, "gpt-6.3-astra");
        assert_eq!(older.models[0].name, "GPT-6.3 Astra");
        assert!(older.models[0].update_required && !older.models[0].legacy);
        let sol6 = older
            .models
            .iter()
            .find(|model| model.slug == "gpt-6-sol")
            .unwrap();
        assert!(sol6.legacy);
        let nova = older
            .models
            .iter()
            .find(|model| model.slug == "gpt-6.4-nova")
            .unwrap();
        assert!(!nova.legacy && !nova.update_required);

        let up_to_date = catalog(&without_astra, Some((0, 177, 3)), 0);
        assert!(!up_to_date.models.iter().any(|model| model.update_required));

        let prefixed = vec![json!({
            "model": "openai.gpt-6.3-astra",
            "displayName": "GPT-6.3 Astra",
            "isDefault": false,
        })];
        let gateway = catalog(&prefixed, Some((0, 177, 2)), 0);
        assert_eq!(
            gateway.default_model.as_deref(),
            Some("openai.gpt-6.3-astra")
        );
        assert!(
            !gateway
                .models
                .iter()
                .any(|model| model.slug == "gpt-6.3-astra" && model.update_required)
        );
    }

    #[test]
    fn a_free_plans_month_and_a_paid_plans_session_and_week() {
        let free: Value = serde_json::from_str(r#"{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","primary":{"usedPercent":1,"windowDurationMins":43200,"resetsAt":1795561547},"secondary":null,"planType":"free"},"rateLimitsByLimitId":{"codex":{"limitId":"codex","limitName":null,"primary":{"usedPercent":1,"windowDurationMins":43200,"resetsAt":1795561547},"secondary":null,"credits":{"hasCredits":false,"unlimited":false,"balance":null},"planType":"free","rateLimitReachedType":null}},"rateLimitResetCredits":{"availableCount":0,"credits":[]},"rateLimitUpsell":null}"#).unwrap();
        let paid = json!({
            "rateLimits": {
                "limitId": "codex",
                "primary": { "usedPercent": 37.6, "resetsAt": 1_795_561_547 },
                "secondary": { "usedPercent": 120, "windowDurationMins": 10_080 },
                "planType": "plus",
            },
            "rateLimitResetCredits": {
                "availableCount": 2,
                "credits": [
                    { "id": "credit_b", "status": "available", "expiresAt": 1_795_600_000, "grantedAt": 1, "resetType": "session" },
                    { "id": "credit_a", "status": "redeemed", "expiresAt": 1_795_500_000, "grantedAt": 1, "resetType": "session" },
                ],
            },
        });

        let free = usage_limits(&free);
        let paid = usage_limits(&paid);

        assert_eq!(
            free.windows,
            [UsageWindow {
                kind: UsageWindowKind::Weekly,
                model: None,
                used_percent: 1,
                window_minutes: MONTH_MINUTES,
                resets_at: Some("2026-11-24T23:05:47Z".into()),
            }]
        );
        assert_eq!(
            free.banked_resets,
            Some(BankedResets {
                count: 0,
                next_grant_id: None,
                expires_at: Vec::new(),
                grants: Vec::new(),
            })
        );
        assert_eq!(paid.windows[0].kind, UsageWindowKind::Session);
        assert_eq!(paid.windows[0].window_minutes, SESSION_MINUTES);
        assert_eq!(paid.windows[0].used_percent, 38);
        assert_eq!(paid.windows[1].kind, UsageWindowKind::Weekly);
        assert_eq!(paid.windows[1].used_percent, 100);
        let banked = paid.banked_resets.unwrap();
        assert_eq!(banked.count, 2);
        assert_eq!(banked.next_grant_id.as_deref(), Some("credit_b"));
        assert_eq!(banked.expires_at.len(), 1);
        assert_eq!(
            banked.grants,
            [BankedGrant {
                id: "credit_b".into(),
                kind: ResetKind::Session,
                resets: 1,
                expires_at: Some("2026-11-25T09:46:40Z".into()),
            }]
        );
        assert_eq!(free.extra_usage, None);
    }

    #[test]
    fn a_workspace_credit_limit_and_bought_credits_are_its_extra_usage() {
        let limits = |snapshot: Value| usage_limits(&json!({ "rateLimits": snapshot })).extra_usage;
        let credits = |balance: Option<u64>, unlimited| ExtraUsage {
            unit: SpendUnit::Credits { exponent: 2 },
            used: None,
            limit: None,
            balance,
            unlimited,
            resets_at: None,
        };

        assert_eq!(
            limits(json!({
                "limitId": "codex",
                "individualLimit": {
                    "limit": "2000",
                    "used": "512.5",
                    "remainingPercent": 74,
                    "resetsAt": 1_795_561_547,
                },
                "credits": { "hasCredits": true, "unlimited": false, "balance": "40.25" },
            })),
            Some(ExtraUsage {
                used: Some(51_250),
                limit: Some(200_000),
                resets_at: Some("2026-11-24T23:05:47Z".into()),
                ..credits(Some(4_025), false)
            })
        );
        assert_eq!(
            limits(
                json!({ "credits": { "hasCredits": true, "unlimited": true, "balance": null } })
            ),
            Some(credits(None, true))
        );
        assert_eq!(
            limits(
                json!({ "credits": { "hasCredits": false, "unlimited": false, "balance": "5" } })
            ),
            None
        );
        assert_eq!(
            limits(json!({ "individualLimit": { "limit": "lots", "used": "1" } })),
            None
        );
    }

    #[test]
    fn another_limits_update_leaves_the_plans_windows_alone() {
        let own: Value = serde_json::from_str(r#"{"rateLimits":{"limitId":"codex","limitName":null,"normalModelSlug":null,"primary":{"usedPercent":1,"windowDurationMins":43200,"resetsAt":1795561546},"secondary":null,"credits":{"hasCredits":false,"unlimited":false,"balance":null},"individualLimit":null,"spendControlReached":null,"planType":"free","rateLimitReachedType":null}}"#).unwrap();
        let other =
            json!({ "rateLimits": { "limitId": "gpt-6-astra", "primary": { "usedPercent": 50 } } });

        assert_eq!(usage_update(&own).unwrap().windows.len(), 1);
        assert_eq!(usage_update(&other), None);
    }

    #[test]
    fn the_account_names_its_email_and_plan() {
        let signed_in: Value = serde_json::from_str(r#"{"account":{"type":"chatgpt","email":"nxtvoid@example.com","planType":"pro","workspaceName":null},"requiresOpenaiAuth":true}"#).unwrap();
        let signed_out = json!({ "account": null, "requiresOpenaiAuth": true });
        let api_key = json!({ "account": { "type": "apiKey" }, "requiresOpenaiAuth": true });

        assert_eq!(
            account(&signed_in),
            Some(ProviderAccount {
                email: Some("nxtvoid@example.com".into()),
                plan: Some(ProviderPlan::Pro),
            })
        );
        assert!(!super::signed_out(&signed_in));
        assert!(super::signed_out(&signed_out));
        assert_eq!(account(&signed_out), None);
        assert_eq!(
            account(&api_key),
            Some(ProviderAccount {
                email: None,
                plan: None
            })
        );
    }
}
