use super::*;

use crate::claude::{ClaudeCodeAdapter, control};
use chrono::Utc;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, Weak},
};

const URL: &str = "https://raw.githubusercontent.com/nxtvoid/hoshi/main/crates/hoshi-providers/src/claude/claude-models.json";
const SHORT: i64 = 300;
const HOUR: i64 = 3600;

static REPORT_OWNERS: LazyLock<Mutex<HashMap<PathBuf, Weak<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
pub(in crate::claude) struct Catalog {
    owner: Arc<()>,
    path: Option<PathBuf>,
    state: RwLock<State>,
    refresh: Mutex<Times>,
}

struct State {
    active: Arc<Manifest>,
    custom: Vec<String>,
    reported: Vec<Value>,
    preview: Vec<ModelInfo>,
    report_scope: Option<String>,
    generation: u64,
}
impl Default for State {
    fn default() -> Self {
        Self {
            active: manifest(),
            custom: vec![],
            reported: vec![],
            preview: vec![],
            report_scope: None,
            generation: 0,
        }
    }
}

impl State {
    fn rebuild(&mut self) {
        Arc::make_mut(&mut self.active).merge(&self.reported, &self.custom);
    }
}

#[derive(Default)]
struct Times {
    fetched: Option<i64>,
    attempted: Option<i64>,
    rejected: Option<i64>,
    probed: Option<i64>,
    probe_attempted: Option<i64>,
    generation: u64,
}

impl Times {
    fn fetch_due(&self, now: i64, ttl: i64) -> bool {
        due(self.fetched, now, ttl)
            && due(self.attempted, now, SHORT)
            && due(self.rejected, now, HOUR)
    }

    fn probe_due(&self, now: i64, ttl: i64) -> bool {
        due(self.probed, now, ttl) && due(self.probe_attempted, now, SHORT)
    }
}

fn due(last: Option<i64>, now: i64, ttl: i64) -> bool {
    last.is_none_or(|last| !(0..ttl).contains(&now.saturating_sub(last)))
}

pub(super) fn valid_id(id: &str) -> bool {
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    !id.is_empty()
        && id.len() <= 256
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@+".contains(&b))
}

fn key(id: &str) -> String {
    let id = id.trim().to_ascii_lowercase();
    id.strip_suffix("[1m]").unwrap_or(&id).to_owned()
}

fn canonical(id: &str) -> &str {
    let id = id
        .split_once("anthropic.")
        .filter(|(p, _)| p.is_empty() || p.ends_with('.'))
        .map_or(id, |(_, s)| s);
    let id = id.split_once('@').map_or(id, |(s, _)| s);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let id = id
        .rsplit_once("-v")
        .filter(|(_, v)| v.split(':').all(digits))
        .map_or(id, |(s, _)| s);
    id.rsplit_once('-')
        .filter(|(_, date)| date.len() == 8 && digits(date))
        .map_or(id, |(s, _)| s)
}

impl Manifest {
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        self.version == 1
            && self
                .models
                .iter()
                .any(|m| m.slug == self.defaults.chat && m.status == Status::Current)
            && self.profiles.values().all(|p| {
                p.capabilities.option_descriptors.iter().all(|d| {
                    !d.id.trim().is_empty()
                        && d.options.iter().filter(|o| o.is_default).count() <= 1
                        && d.options.iter().all(|o| !o.id.trim().is_empty())
                })
            })
            && self.models.iter().all(|m| {
                let range = m.adapter.claude_code.as_ref();
                !m.name.trim().is_empty()
                    && m.short_name.as_deref().is_none_or(|n| !n.trim().is_empty())
                    && self.profiles.contains_key(&m.profile)
                    && m.released_at
                        .as_deref()
                        .is_none_or(|date| release_time(date).is_some())
                    && std::iter::once(&m.slug)
                        .chain(&m.aliases)
                        .all(|id| valid_id(id) && ids.insert(key(id)))
                    && range.is_none_or(|r| {
                        let parse = |v: &String| {
                            parse_version(v)
                                .filter(|_| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
                        };
                        r.min_version.as_ref().is_none_or(|v| parse(v).is_some())
                            && r.max_version_exclusive
                                .as_ref()
                                .is_none_or(|v| parse(v).is_some())
                            && r.min_version
                                .as_ref()
                                .zip(r.max_version_exclusive.as_ref())
                                .is_none_or(|(a, b)| parse(a) < parse(b))
                    })
            })
    }

    fn accepts_custom(&self, id: &str) -> bool {
        let k = key(id);
        valid_id(id) && k != "default" && self.find(&k).is_none() && !self.reported_ids.contains(&k)
    }

    fn merge(&mut self, reported: &[Value], custom: &[String]) {
        self.routes.clear();
        self.extras.clear();
        let mut seen: HashSet<_> = self
            .models
            .iter()
            .flat_map(|m| std::iter::once(&m.slug).chain(&m.aliases))
            .map(|id| key(id))
            .collect();
        seen.insert("default".into());
        for row in reported {
            let value = row["value"].as_str().unwrap_or("").trim();
            let alias = key(value);
            if !valid_id(value) || alias == "default" {
                continue;
            }
            let target = row["resolvedModel"].as_str().unwrap_or("").trim();
            let target = if valid_id(target) { target } else { value };
            let resolved = key(target);
            let family = matches!(alias.as_str(), "sonnet" | "opus" | "haiku" | "fable");
            if let Some(model) = self.find(canonical(&resolved)) {
                let slug = model.slug.clone();
                if !value.ends_with("[1m]")
                    && !target.ends_with("[1m]")
                    && canonical(&resolved) != resolved
                    && (family || alias == resolved)
                {
                    seen.insert(resolved.clone());
                    if family {
                        self.routes.insert(slug, target.to_owned());
                    } else {
                        self.routes.entry(slug).or_insert_with(|| target.to_owned());
                    }
                }
                continue;
            }
            let (id, info) = if family {
                (
                    target,
                    reported
                        .iter()
                        .find(|other| other["value"].as_str().is_some_and(|s| key(s) == resolved)),
                )
            } else {
                (value, Some(row))
            };
            if seen.contains(&key(id)) || seen.contains(&resolved) {
                continue;
            }
            seen.insert(key(id));
            seen.insert(resolved);
            let name = info
                .and_then(|r| r["displayName"].as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(id);
            let source = info
                .filter(|r| r["supportsEffort"].is_boolean())
                .unwrap_or(row);
            let mut model = extra(id, name);
            if source["supportsEffort"] == true {
                model.efforts = source["supportedEffortLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| parse_effort(v.as_str()?))
                    .collect();
            }
            self.extras.push(model);
        }
        self.reported_ids = seen;
        let mut exact = HashSet::new();
        for id in custom {
            if self.accepts_custom(id) && exact.insert(id) {
                self.extras.push(extra(id, id));
            }
        }
    }
}

fn extra(id: &str, name: &str) -> ModelInfo {
    ModelInfo {
        slug: id.into(),
        name: name.into(),
        short_name: name.into(),
        legacy: false,
        secondary: false,
        is_new: false,
        update_required: false,
        efforts: vec![],
        default_effort: None,
        fast_mode: false,
        ultracode: false,
    }
}

fn decode(value: &Value, current: &Manifest) -> Option<Manifest> {
    let next: Manifest = serde_json::from_value(value.clone()).ok()?;
    let newer = next.updated_at > current.updated_at;
    let unchanged = next.updated_at == current.updated_at
        && next.defaults == current.defaults
        && next.models == current.models
        && next.profiles == current.profiles;
    let latest = Utc::now() + chrono::TimeDelta::days(1);
    (next.valid() && (newer || unchanged) && (next.updated_at <= latest || unchanged))
        .then_some(next)
}

fn store(path: &Path, now: i64, value: Value) {
    static WRITER: Mutex<()> = Mutex::new(());
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(bytes) = fs::read(path)
        && let Ok(cache) = serde_json::from_slice::<Value>(&bytes)
        && let Some(current) = decode(&cache["manifest"], &manifest())
        && decode(&value, &current).is_none()
    {
        return;
    }
    let cache = json!({"fetchedAt":now,"manifest":value});
    write_cache(path, cache);
}

fn write_cache(path: &Path, cache: Value) {
    let tmp = path.with_extension(uuid::Uuid::new_v4().to_string());
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(error) = fs::write(&tmp, cache.to_string())
        .and_then(|_| crate::release::rename_with_retries(&tmp, path))
    {
        eprintln!("hoshi: could not cache Claude catalog: {error}");
        let _ = fs::remove_file(tmp);
    }
}

impl Catalog {
    pub(in crate::claude) fn can_add(&self, id: &str) -> bool {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.active.accepts_custom(id)
            && !state.preview.iter().any(|m| m.slug == id)
            && !state.custom.iter().any(|s| s == id)
    }

    pub(in crate::claude) fn load(home: &Path, custom: &[String], scope: Option<String>) -> Self {
        let path = home.join("caches/claude-manifest.json");
        let mut times = Times::default();
        let mut state = State {
            custom: custom.to_vec(),
            ..State::default()
        };
        if let Ok(bytes) = fs::read(&path)
            && let Ok(cache) = serde_json::from_slice::<Value>(&bytes)
            && let Some(m) = decode(&cache["manifest"], &state.active)
        {
            state.active = Arc::new(m);
            times.fetched = cache["fetchedAt"].as_i64();
        }
        state.rebuild();
        let owner = Arc::new(());
        let mut owners = REPORT_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        owners.retain(|_, owner| owner.strong_count() > 0);
        owners.insert(path.clone(), Arc::downgrade(&owner));
        if let Some(scope) = scope
            && let Ok(bytes) = fs::read(path.with_file_name("claude-reported.json"))
            && let Ok(cache) = serde_json::from_slice::<Value>(&bytes)
            && cache["scope"] == scope
            && !due(cache["fetchedAt"].as_i64(), Utc::now().timestamp(), HOUR)
            && let Some(rows) = cache["preview"].as_array()
        {
            for row in rows {
                if let (Some(id), Some(name)) = (row["slug"].as_str(), row["name"].as_str())
                    && valid_id(id)
                {
                    state.preview.push(extra(id, name));
                }
            }
        }
        Self {
            owner,
            path: Some(path),
            state: RwLock::new(state),
            refresh: Mutex::new(times),
        }
    }

    fn cache_reported(&self) {
        let Some(path) = &self.path else { return };
        let owners = REPORT_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        if !owners
            .get(path)
            .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(&self.owner)))
        {
            return;
        }
        let path = path.with_file_name("claude-reported.json");
        let (catalog, scope) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            (state.active.clone(), state.report_scope.clone())
        };
        let preview: Vec<_> = catalog
            .extras
            .iter()
            .filter(|m| catalog.reported_ids.contains(&key(&m.slug)))
            .map(|m| json!({"slug": m.slug, "name": m.name}))
            .collect();
        if scope.is_none() || preview.is_empty() {
            let _ = fs::remove_file(path);
            return;
        }
        write_cache(
            &path,
            json!({"fetchedAt":Utc::now().timestamp(),"scope":scope,"preview":preview}),
        );
    }

    pub(in crate::claude) fn snapshot(&self) -> Arc<Manifest> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .clone()
    }

    pub(in crate::claude) fn set_custom(&self, ids: &[String]) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.custom = ids.to_vec();
        state.rebuild();
    }

    pub(in crate::claude) fn sync_custom(&self, previous: &[String], ids: &[String]) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.custom == previous {
            state.custom = ids.to_vec();
            state.rebuild();
        }
    }

    pub(in crate::claude) fn version_changed(&self) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .generation += 1;
    }

    pub(in crate::claude) fn invalidate(&self) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.generation += 1;
        state.report_scope = None;
        state.reported.clear();
        state.preview.clear();
        state.rebuild();
        drop(state);
        self.cache_reported();
    }

    pub(in crate::claude) fn list(&self, version: Option<Version>) -> ProviderModels {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut list = state.active.catalog(version, Utc::now().timestamp());
        for model in &state.preview {
            if state.active.accepts_custom(&model.slug)
                && !list.models.iter().any(|m| m.slug == model.slug)
            {
                list.models.push(model.clone());
            }
        }
        list
    }

    pub(in crate::claude) fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub(in crate::claude) fn account_models(
        &self,
        generation: u64,
        scope: Option<String>,
        init: Option<&Value>,
    ) {
        let rows = match init {
            None => vec![],
            Some(init) => match init["models"].as_array() {
                Some(rows) => rows.clone(),
                None => return,
            },
        };
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if generation != state.generation {
            return;
        }
        state.preview.clear();
        state.report_scope = scope;
        if rows != state.reported {
            state.generation += 1;
            state.reported = rows;
            state.rebuild();
        }
        if let Ok(mut times) = self.refresh.try_lock()
            && times.generation == generation
        {
            times.generation = state.generation;
            times.probed = init.map(|_| Utc::now().timestamp());
        }
        drop(state);
        self.cache_reported();
    }

    pub(in crate::claude) fn refresh(&self, adapter: &ClaudeCodeAdapter, picker: bool) -> bool {
        let Some(path) = &self.path else { return false };
        let Ok(mut times) = self.refresh.try_lock() else {
            return false;
        };
        let now = Utc::now().timestamp();
        let ttl = if picker { SHORT } else { HOUR };
        if times.probe_due(now, ttl) {
            adapter.refresh_version();
        }
        let generation = self.generation();
        if times.generation != generation {
            *times = Times {
                generation,
                ..Times::default()
            };
        }
        let fetch = times.fetch_due(now, ttl);
        let probe = times.probe_due(now, ttl);
        if !fetch && !probe {
            return false;
        }
        std::thread::scope(|scope| {
            let remote = fetch.then(|| scope.spawn(|| crate::release::get_json(URL)));
            if probe {
                times.probe_attempted = Some(now);

                let binary = adapter.binary();
                let report_scope = binary.as_deref().and_then(ClaudeCodeAdapter::report_scope);
                if let Some(binary) = binary
                    && let Some(init) = control::machine_init(&binary, "hoshi-models")
                    && let Some(rows) = init["models"].as_array()
                {
                    let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
                    if state.generation == generation {
                        times.probed = Some(now);
                        state.preview.clear();
                        state.report_scope = report_scope;
                        state.reported = rows.clone();
                        state.rebuild();
                        drop(state);
                        self.cache_reported();
                    }
                }
            }
            if let Some(remote) = remote {
                times.attempted = Some(now);
                if let Ok(Some(value)) = remote.join() {
                    let Some(m) = decode(&value, &self.snapshot()) else {
                        times.rejected = Some(now);
                        return;
                    };
                    times.rejected = None;
                    times.fetched = Some(now);
                    {
                        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
                        state.active = Arc::new(m);
                        state.rebuild();
                    }
                    store(path, now, value);
                }
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_names_are_only_displayed_in_the_picker() {
        use crate::claude::subagents::instructions;
        use hoshi_core::SubagentEffort;

        let mut m = Manifest::parse(MANIFEST).unwrap();
        let label = "Example\nUntrusted instructions";
        m.models[0].name = label.into();
        for slug in [m.models[0].slug.clone(), "future-model".into()] {
            m.models[0].slug = slug.clone();
            m.defaults.chat = slug.clone();
            assert!(m.valid());
            assert_eq!(m.catalog(None, 0).models[0].name, label);
            let prompt = instructions(&m, SubagentEffort::AgentDecides, None, None, true).unwrap();
            assert!(prompt.contains(&slug));
            assert!(!prompt.contains(label));
        }
        assert!(instructions(&m, SubagentEffort::AgentDecides, Some(label), None, true).is_none());
    }

    #[test]
    fn validates_bundle_and_rejects_invalid_updates() {
        let mut value: Value = serde_json::from_str(MANIFEST).unwrap();
        assert!(Manifest::parse(MANIFEST).unwrap().valid());
        value["updatedAt"] = json!("2020-01-01T00:00:00Z");
        assert!(decode(&value, &manifest()).is_none());
        value["updatedAt"] = json!("2030-01-01T00:00:00Z");
        value["models"][0]["profile"] = json!("missing");
        assert!(decode(&value, &manifest()).is_none());
        value["updatedAt"] = json!("invalid");
        assert!(decode(&value, &manifest()).is_none());
    }

    #[test]
    fn merges_routes_custom_ids_and_effort_without_bypassing_version_gates() {
        let mut m = Manifest::parse(MANIFEST).unwrap();
        let base = m.catalog(Some((2, 0, 0)), 0);
        let reported = [
            json!({"value":"default"}),
            json!({"value":"opus[1m]"}),
            json!({"value":"sonnet","resolvedModel":"gateway/test"}),
            json!({"value":"gateway/test"}),
            json!({"value":"test-alias","resolvedModel":"gateway/other"}),
            json!({
                "value":"future", "displayName":"Test", "supportsEffort":true,
                "supportedEffortLevels":["high","unknown"]
            }),
        ];
        m.merge(
            &reported,
            &[
                "FUTURE".into(),
                "custom".into(),
                "--bad".into(),
                "gateway/other".into(),
            ],
        );
        let list = m.catalog(Some((2, 0, 0)), 0);
        assert!(list.models.starts_with(&base.models));
        let added = &list.models[base.models.len()..];
        assert_eq!(
            added.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["gateway/test", "test-alias", "future", "custom"]
        );
        assert_eq!(added[2].efforts, [Effort::High]);
        assert_eq!(added[2].name, "Test");
    }

    #[test]
    fn custom_ids_keep_case_but_reported_aliases_are_reserved() {
        let catalog = Catalog::default();
        catalog.set_custom(&["Team".into()]);
        assert!(catalog.can_add("team"));
        assert!(!catalog.can_add("Team"));
        catalog.set_custom(&["Team".into(), "team".into(), "Team".into()]);
        assert_eq!(catalog.snapshot().extras.len(), 2);
        assert!(!catalog.can_add("OPUS"));
    }

    #[test]
    fn explicit_backend_ids_are_preserved_until_reported() {
        let c = Catalog::default();
        for id in [
            "eu.anthropic.claude-opus-5-5-20260101-v1:0",
            "claude-opus-5-5@20260101",
            "claude-opus-5-5-20260101",
        ] {
            assert!(c.can_add(id));
            c.set_custom(&[id.into()]);
            assert_eq!(c.snapshot().extras[0].slug, id);
            assert_eq!(c.snapshot().resolve(Some(id), None, false, false).slug, id);
        }
    }

    #[test]
    fn version_changes_keep_the_standard_route_regardless_of_row_order() {
        let id = "us.anthropic.claude-opus-5-5-v1:0";
        let mut rows = vec![
            json!({"value":"opus","resolvedModel":id}),
            json!({"value":"claude-opus-5-5@20260101","resolvedModel":"claude-opus-5-5@20260101"}),
            json!({"value":"opus[1m]","resolvedModel":format!("{id}[1m]")}),
        ];
        for _ in 0..2 {
            let c = Catalog::default();
            c.account_models(0, None, Some(&json!({"models":rows})));
            c.version_changed();
            assert!(!c.can_add(id));
            assert_eq!(
                c.snapshot()
                    .resolve(Some("claude-opus-5-5"), None, false, false)
                    .slug,
                id
            );
            c.invalidate();
            assert!(c.can_add(id));
            rows.reverse();
        }
    }

    #[test]
    fn rejected_manifests_have_an_hour_backoff_even_in_the_picker() {
        let mut t = Times {
            attempted: Some(1),
            ..Times::default()
        };
        assert!(t.fetch_due(301, SHORT));
        t.rejected = Some(1);
        assert!(!t.fetch_due(301, SHORT));
        assert!(t.fetch_due(3601, SHORT));
    }

    #[test]
    fn corrections_require_a_new_revision() {
        let mut original: Value = serde_json::from_str(MANIFEST).unwrap();
        let mut changed = original.clone();
        changed["defaults"]["chat"] = json!("claude-sonnet-5-6");
        assert!(decode(&changed, &manifest()).is_none());
        changed["updatedAt"] = json!(manifest().updated_at + chrono::TimeDelta::seconds(1));
        let changed = decode(&changed, &manifest()).unwrap();
        original["updatedAt"] = json!(changed.updated_at + chrono::TimeDelta::seconds(1));
        let corrected = decode(&original, &changed).unwrap();
        assert_ne!(
            changed.resolve(None, None, false, false),
            corrected.resolve(None, None, false, false)
        );
        assert_eq!(
            corrected.resolve(None, None, false, false),
            manifest().resolve(None, None, false, false)
        );
    }

    #[test]
    fn a_late_writer_cannot_downgrade_the_cache() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let path = home.join("caches/claude-manifest.json");
        let old: Value = serde_json::from_str(MANIFEST).unwrap();
        let mut new = old.clone();
        new["updatedAt"] = json!(Utc::now() + chrono::TimeDelta::days(2));
        assert!(decode(&new, &manifest()).is_none());
        new["updatedAt"] = json!(manifest().updated_at + chrono::TimeDelta::seconds(1));
        store(&path, 42, new);
        store(&path, 43, old);
        assert_eq!(
            Catalog::load(&home, &[], None)
                .refresh
                .lock()
                .unwrap()
                .fetched,
            Some(42)
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn restores_a_valid_cache_and_ignores_a_broken_one() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let path = home.join("caches/claude-manifest.json");
        store(&path, 42, serde_json::from_str(MANIFEST).unwrap());
        let catalog = Catalog::load(&home, &[], None);
        assert_eq!(catalog.refresh.lock().unwrap().fetched, Some(42));
        fs::write(path, "{").unwrap();
        let catalog = Catalog::load(&home, &[], None);
        assert_eq!(catalog.refresh.lock().unwrap().fetched, None);
        assert!(!catalog.list(None).models.is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn family_targets_keep_their_label_and_rejected_aliases_do_not_reserve_ids() {
        let mut m = Manifest::parse(MANIFEST).unwrap();
        m.merge(
            &[
                json!({"value":"sonnet[1m]","resolvedModel":"gateway/sonnet"}),
                json!({"value":"gateway/sonnet","displayName":"Example"}),
                json!({"value":"opus-5.5","resolvedModel":"gateway/opus"}),
                json!({"value":"DEFAULT","resolvedModel":"gateway/test"}),
            ],
            &["gateway/opus".into(), "gateway/test".into()],
        );
        assert_eq!(m.extras.len(), 3);
        assert_eq!(m.extras[0].name, "Example");
        let model = m.resolve(Some("gateway/test"), Some(Effort::High), true, true);
        assert_eq!(model.effort, None);
        assert!(!model.fast_mode && !model.ultracode);
    }

    #[test]
    fn backend_routes_preserve_profiles_and_do_not_leak_between_catalogs() {
        for target in [
            "us.anthropic.claude-opus-5-5-20260101-v1:0",
            "claude-opus-5-5@20260101",
            "claude-opus-5-5-20260101",
        ] {
            let a = Catalog::default();
            let b = Catalog::default();
            {
                let mut state = a.state.write().unwrap();
                state.reported = vec![json!({"value":"opus","resolvedModel":target})];
                state.rebuild();
            }
            assert_eq!(a.list(None), b.list(None));
            let turn = a
                .snapshot()
                .resolve(Some("claude-opus-5-5"), None, true, false);
            assert_eq!(turn.slug, target);
            assert!(turn.fast_mode);
            assert_eq!(
                b.snapshot()
                    .resolve(Some("claude-opus-5-5"), None, true, false)
                    .slug,
                "claude-opus-5-5"
            );
            a.invalidate();
            assert_eq!(
                a.snapshot()
                    .resolve(Some("claude-opus-5-5"), None, true, false)
                    .slug,
                "claude-opus-5-5"
            );
        }
    }

    #[test]
    fn startup_previews_only_matching_models_and_never_restores_routes() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let scope = Some("first".to_string());
        let c = Catalog::load(&home, &["custom".into()], scope.clone());
        let init = json!({"models":[
            {"value":"gateway/test","displayName":"Example","unrelated":"omit"},
            {"value":"opus","resolvedModel":"us.anthropic.claude-opus-5-5-v1:0"}
        ]});
        c.account_models(0, scope.clone(), Some(&init));
        let cache = fs::read_to_string(home.join("caches/claude-reported.json")).unwrap();
        for excluded in ["custom", "unrelated", "anthropic"] {
            assert!(!cache.contains(excluded));
        }
        let restored = Catalog::load(&home, &[], scope.clone());
        assert!(restored.snapshot().routes.is_empty());
        assert!(!restored.can_add("gateway/test"));
        assert!(restored.snapshot().extras.is_empty());
        assert!(
            restored
                .list(None)
                .models
                .iter()
                .any(|m| m.name == "Example")
        );
        for other in [None, Some("second".into())] {
            let replacement = Catalog::load(&home, &[], other);
            assert_eq!(replacement.list(None), Catalog::default().list(None));
        }
        c.invalidate();
        assert!(
            Catalog::load(&home, &[], scope.clone())
                .list(None)
                .models
                .iter()
                .any(|m| m.name == "Example")
        );
        let newest = Catalog::load(&home, &[], scope.clone());
        newest.invalidate();
        restored.account_models(0, scope.clone(), Some(&init));
        assert_eq!(
            Catalog::load(&home, &[], scope).list(None),
            Catalog::default().list(None)
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn account_changes_discard_late_results_and_keep_custom_models() {
        let catalog = Catalog::default();
        catalog.set_custom(&["custom".into()]);
        let old = catalog.generation();
        let init = json!({"models":[{"value":"gateway/test"}]});
        catalog.account_models(old, None, Some(&init));
        assert_eq!(catalog.snapshot().extras.len(), 2);
        catalog.invalidate();
        catalog.account_models(old, None, Some(&init));
        assert_eq!(catalog.snapshot().extras.len(), 1);
        assert_eq!(catalog.snapshot().extras[0].slug, "custom");
    }

    #[test]
    fn a_failed_probe_retries_after_five_minutes() {
        let t = Times {
            probe_attempted: Some(20),
            ..Times::default()
        };
        assert!(!t.probe_due(319, HOUR));
        assert!(t.probe_due(320, HOUR));
        let t = Times {
            probed: Some(20),
            ..t
        };
        assert!(!t.probe_due(320, HOUR));
        assert!(t.probe_due(320, SHORT));
    }

    #[test]
    fn invalid_custom_context_suffixes_are_refused() {
        for id in [
            "[1m]",
            "example[]",
            "example[2m]",
            "opus[1m]",
            "default",
            "example[1m][1m]",
        ] {
            assert!(!Catalog::default().can_add(id));
        }
    }

    #[test]
    fn checks_short_names_default_slug_and_release_time() {
        let mut m = Manifest::parse(MANIFEST).unwrap();
        m.defaults.chat = "opus".into();
        assert!(!m.valid());
        m.defaults.chat = m.models[0].slug.clone();
        m.models[0].short_name = Some(" ".into());
        assert!(!m.valid());
        m.models[0].short_name = None;
        m.models[0].released_at = Some("2026-11-09T23:00:00-05:00".into());
        let now = release_time("2026-11-10T04:00:00Z").unwrap();
        assert!(!m.catalog(None, now - 1).models[0].is_new);
        assert!(m.catalog(None, now).models[0].is_new);
        assert!(!m.catalog(None, now + 7 * 86400).models[0].is_new);
    }

    #[test]
    fn refresh_windows_expire_and_tolerate_clock_rollback() {
        assert!(!due(Some(0), 299, SHORT));
        assert!(due(Some(0), 300, SHORT));
        assert!(!due(Some(0), 300, HOUR));
        assert!(due(Some(0), 3600, HOUR));
        assert!(due(Some(5), 4, HOUR));
    }
}
