//! Model list from models.dev: which models exist, what they cost, how big
//! their context is, whether and how they think. Cached on disk, refreshed
//! in the background; a missing network never blocks startup.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime};

use genai::resolver::{AuthData, Endpoint};
use genai::{ModelIden, ServiceTarget};
use serde::Deserialize;

use crate::{AdapterKind, Effort, Model, Price};

pub const URL: &str = "https://models.dev/api.json";
/// Older caches are refreshed (in the background) on the next start.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// How often a spawned refresher checks models.dev again.
const REFRESH_EVERY: Duration = Duration::from_secs(3600);

/// One usable model.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub provider: String,
    pub provider_name: String,
    pub id: String,
    pub name: String,
    /// API key variables; the model is usable when one is set.
    pub env: Vec<String>,
    /// OpenAI-compatible base URL, for providers without a native adapter.
    pub api: Option<String>,
    /// Thinking levels the model accepts, weakest first; empty = no thinking control.
    pub efforts: Vec<Effort>,
    pub context: u64,
    pub output: u64,
    pub price: Option<Price>,
    /// Earlier reasoning must be sent back as `reasoning_content`.
    pub passback: bool,
    /// Takes image input (models.dev `modalities.input`); unknown = yes, so
    /// a missing field never hides images from a model that could see them.
    pub vision: bool,
}

impl Entry {
    /// `provider/model`, the id users type and settings store.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// The first configured API key variable, if any.
    pub fn key_env(&self) -> Option<&str> {
        self.env
            .iter()
            .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
            .map(String::as_str)
    }

    /// A key is set, or the provider takes none (`env` empty: a local
    /// server from providers.json).
    pub fn available(&self) -> bool {
        self.env.is_empty()
            || self.key_env().is_some()
            || (self.provider == "anthropic" && crate::claude::active())
            || (self.provider == crate::agy::PROVIDER && crate::agy::signed_in())
    }

    /// A ready-to-call model: native genai adapter where one exists,
    /// otherwise the provider's OpenAI-compatible endpoint.
    pub fn model(&self) -> Option<Model> {
        if self.provider == crate::agy::PROVIDER {
            let mut model = Model::agy(self.id.clone());
            model.vision = self.vision;
            model.price = self.price;
            return Some(model);
        }
        let native = match self.provider.as_str() {
            "deepseek" => Some(AdapterKind::DeepSeek),
            "anthropic" => Some(AdapterKind::Anthropic),
            "openai" => Some(AdapterKind::OpenAI),
            _ => None,
        };
        let mut model = match (native, &self.api) {
            (Some(AdapterKind::Anthropic), _) => Model::anthropic(self.id.clone()),
            (Some(kind), _) => Model::any(kind, self.id.clone()),
            (None, Some(api)) => {
                let base = if api.ends_with('/') {
                    api.clone()
                } else {
                    format!("{api}/")
                };
                let target = ServiceTarget {
                    endpoint: Endpoint::from_owned(base),
                    auth: match self.key_env().or(self.env.first().map(String::as_str)) {
                        Some(name) => AuthData::from_env(name),
                        None => AuthData::from_single("none"),
                    },
                    model: ModelIden::new(AdapterKind::OpenAI, self.id.clone()),
                };
                Model::from_target(target)
            }
            (None, None) => return None,
        };
        // Provenance is the catalog provider (the gateway), not the wire
        // adapter: the same model id served by opencode-go and by OpenAI
        // proper are different origins, and thinking replays only to its own.
        model.origin.provider = self.provider.clone();
        // OpenRouter documents `reasoning_content` as an alias of `reasoning`;
        // DeepSeek and the Kimi-style interleaved field need it. OpenAI proper
        // takes no such message field, so a reasoning model alone is not enough.
        let gateway = self.provider == "openrouter" || self.provider.starts_with("opencode");
        model.reasoning_passback = self.passback || self.provider == "deepseek" || gateway;
        // `reasoning_details` is an OpenRouter (and OpenCode gateway) field.
        model.details_passback = gateway;
        model.opencode = self.provider.starts_with("opencode");
        model.vision = self.vision;
        model.price = self.price;
        Some(model)
    }

    /// Next thinking level after `current`, wrapping; None when not adjustable.
    pub fn next_effort(&self, current: Option<Effort>) -> Option<Effort> {
        if self.efforts.is_empty() {
            return None;
        }
        let at = current.and_then(|effort| self.efforts.iter().position(|e| *e == effort));
        Some(match at {
            Some(index) => self.efforts[(index + 1) % self.efforts.len()],
            None => self.efforts[0],
        })
    }

    /// The level used when the user never picked one: the provider's own
    /// default where known (high), else the strongest below max.
    pub fn default_effort(&self) -> Option<Effort> {
        if self.efforts.contains(&Effort::High) {
            return Some(Effort::High);
        }
        self.efforts
            .iter()
            .rev()
            .find(|e| **e != Effort::Max)
            .copied()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    entries: Arc<RwLock<Vec<Entry>>>,
}

/// models.dev's document, as far as a model choice reads it: typed all the
/// way down, so a 7 MB list never becomes a tree of JSON values (that cost
/// 77 MB of heap, and the allocator kept it). Every field is optional: one
/// odd entry must not sink the list.
#[derive(Deserialize)]
struct RawProvider {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    env: Option<Vec<String>>,
    api: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, Option<RawModel>>,
}

#[derive(Deserialize)]
struct RawModel {
    id: Option<String>,
    name: Option<String>,
    tool_call: Option<bool>,
    reasoning: Option<bool>,
    reasoning_options: Option<Vec<RawReasoning>>,
    limit: Option<RawLimit>,
    cost: Option<RawCost>,
    interleaved: Option<RawInterleaved>,
    modalities: Option<RawModalities>,
}

#[derive(Deserialize)]
struct RawReasoning {
    #[serde(rename = "type")]
    kind: Option<String>,
    values: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawLimit {
    context: Option<u64>,
    output: Option<u64>,
}

#[derive(Deserialize)]
struct RawCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

/// models.dev writes this both ways: a flag, or the field the reasoning goes
/// back in.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawInterleaved {
    Field {
        field: Option<String>,
    },
    /// A bare `true`: interleaved, but it names no field to send back into.
    Flag(#[allow(dead_code)] bool),
}

#[derive(Deserialize)]
struct RawModalities {
    input: Option<Vec<String>>,
}

impl Catalog {
    pub fn parse(json: &str) -> Result<Self, String> {
        Self::from_bytes(json.as_bytes())
    }

    pub fn from_bytes(json: &[u8]) -> Result<Self, String> {
        let providers: BTreeMap<String, Option<RawProvider>> =
            serde_json::from_slice(json).map_err(|err| err.to_string())?;
        let mut entries = Vec::new();
        for (key, provider) in providers {
            let Some(provider) = provider else {
                continue;
            };
            let RawProvider {
                id: listed,
                name,
                env,
                api,
                models,
            } = provider;
            let id = if listed.is_empty() { key } else { listed };
            let native = matches!(id.as_str(), "deepseek" | "anthropic" | "openai");
            if !native && api.is_none() {
                continue;
            }
            let mut env = env.unwrap_or_default();
            // Some providers share a key variable with a sibling that takes a
            // different key (OpenCode Zen and OpenCode Go both name
            // OPENCODE_API_KEY): their own variable comes first.
            if let Some(own) = own_key(&id)
                && !env.iter().any(|name| name == own)
            {
                env.insert(0, own.to_string());
            }
            for (model_id, model) in models {
                let Some(model) = model else {
                    continue;
                };
                // Agents need tools; skip models that can't call them.
                if model.tool_call != Some(true) {
                    continue;
                }
                let limit = model.limit.as_ref();
                entries.push(Entry {
                    provider: id.clone(),
                    provider_name: name.clone(),
                    id: model.id.unwrap_or_else(|| model_id.clone()),
                    name: model.name.unwrap_or(model_id),
                    env: env.clone(),
                    api: api.clone(),
                    efforts: efforts(model.reasoning, model.reasoning_options.as_deref()),
                    context: limit.and_then(|limit| limit.context).unwrap_or(0),
                    output: limit.and_then(|limit| limit.output).unwrap_or(0),
                    price: price(model.cost.as_ref()),
                    passback: match &model.interleaved {
                        Some(RawInterleaved::Field { field }) => {
                            field.as_deref() == Some("reasoning_content")
                        }
                        // A bare flag names no field: send nothing back.
                        Some(RawInterleaved::Flag(_)) | None => false,
                    },
                    vision: model
                        .modalities
                        .as_ref()
                        .and_then(|modalities| modalities.input.as_ref())
                        .is_none_or(|input| input.iter().any(|kind| kind == "image")),
                });
            }
        }
        entries.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
        trim();
        Ok(Self {
            entries: Arc::new(RwLock::new(entries)),
        })
    }

    /// The cached list, if there is one.
    pub fn load(cache: &Path) -> Option<Self> {
        Self::from_bytes(&std::fs::read(cache).ok()?).ok()
    }

    /// Plus the user's own providers at `path` (models.dev's format), e.g. a
    /// local gateway; one without `env` takes no key.
    pub fn with_local(self, path: &Path) -> Self {
        if let Some(local) = Self::load(path) {
            self.write_entries().extend(local.entries().iter().cloned());
        }
        self
    }

    /// Like `with_local`, with the providers JSON held in memory/disk store.
    pub fn with_local_bytes(self, bytes: Option<&[u8]>) -> Self {
        if let Some(local) = bytes.and_then(|bytes| Self::from_bytes(bytes).ok()) {
            self.write_entries().extend(local.entries().iter().cloned());
        }
        self
    }

    /// Download and parse models.dev without touching the filesystem.
    pub async fn fetch() -> Result<(Self, String), String> {
        crate::tls();
        let body = reqwest::get(URL)
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|err| err.to_string())?
            .text()
            .await
            .map_err(|err| err.to_string())?;
        let catalog = Self::parse(&body)?;
        Ok((catalog, body))
    }

    /// The Gemini subscription models agy offers, from its own list (`agy
    /// models` output). Only when agy is signed in. Context comes from the
    /// Gemini API entry of the same family when models.dev has one.
    pub fn with_agy(self, agy_output: &str) -> Self {
        if !crate::agy::signed_in() {
            return self;
        }
        self.with_agy_models(&crate::agy::models(agy_output))
    }

    /// Adds one subscription entry per (id, name), without checking the login.
    pub fn with_agy_models(self, models: &[(String, String)]) -> Self {
        for (id, name) in models {
            let (id, name) = (id.clone(), name.clone());
            self.write_entries().push(Entry {
                provider: crate::agy::PROVIDER.into(),
                provider_name: crate::agy::PROVIDER_NAME.into(),
                id,
                name,
                env: Vec::new(),
                api: None,
                efforts: Vec::new(),
                context: 1_000_000,
                output: 64_000,
                price: None,
                passback: false,
                vision: true,
            });
        }
        self
    }

    pub fn stale(cache: &Path) -> bool {
        let modified = std::fs::metadata(cache).and_then(|meta| meta.modified());
        modified.map_or(true, |at| {
            SystemTime::now().duration_since(at).unwrap_or_default() > MAX_AGE
        })
    }

    /// Download, store, parse. The cache is replaced only by a list that parses.
    pub async fn refresh(cache: &Path) -> Result<Self, String> {
        crate::tls();
        let body = reqwest::get(URL)
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|err| err.to_string())?
            .text()
            .await
            .map_err(|err| err.to_string())?;
        let catalog = Self::parse(&body)?;
        if let Some(dir) = cache.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let partial = cache.with_extension("part");
        std::fs::write(&partial, &body).map_err(|err| err.to_string())?;
        std::fs::rename(&partial, cache).map_err(|err| err.to_string())?;
        Ok(catalog)
    }

    /// The current entries, as a live view: a refresher thread replacing
    /// them shows up here without the caller rebuilding its catalog.
    /// Clones of a Catalog share the one list.
    pub fn entries(&self) -> RwLockReadGuard<'_, Vec<Entry>> {
        self.entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_entries(&self) -> RwLockWriteGuard<'_, Vec<Entry>> {
        self.entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Swap in a freshly fetched list. True when it actually changed (the
    /// refresher uses that to decide whether the cache is worth a write).
    /// Every clone of this catalog sees the new list at once.
    pub fn replace_with(&self, fresh: Catalog) -> bool {
        let fresh = fresh.entries().clone();
        let mut mine = self.write_entries();
        if *mine == fresh {
            return false;
        }
        *mine = fresh;
        true
    }

    /// Keep this catalog current for as long as the process lives: fetch
    /// whenever the cache is stale, then hourly. `merge` folds the fresh
    /// list together with whatever extras this catalog was built with (a
    /// user's own providers, say), so a refresh never drops them. With a
    /// cache path, a changed list is written through to it, the way
    /// `refresh` does. The thread is detached; it ends with the process.
    pub fn spawn_refresher(
        &self,
        cache: Option<PathBuf>,
        merge: impl Fn(Catalog) -> Catalog + Send + Sync + 'static,
    ) -> std::thread::JoinHandle<()> {
        let catalog = self.clone();
        std::thread::spawn(move || {
            loop {
                let due = cache.as_deref().map_or(true, Self::stale);
                if due
                    && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    && let Ok((fresh, body)) = runtime.block_on(Self::fetch())
                    && catalog.replace_with(merge(fresh))
                    && let Some(cache) = &cache
                {
                    if let Some(dir) = cache.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let partial = cache.with_extension("part");
                    if std::fs::write(&partial, &body).is_ok() {
                        let _ = std::fs::rename(&partial, cache);
                    }
                }
                std::thread::sleep(REFRESH_EVERY);
            }
        })
    }

    /// By `provider/model`, or by bare model id (first usable match wins).
    pub fn find(&self, key: &str) -> Option<Entry> {
        let entries = self.entries();
        match key.split_once('/') {
            Some((provider, id)) => entries
                .iter()
                .find(|entry| entry.provider == provider && entry.id == id)
                .cloned(),
            None => entries
                .iter()
                .filter(|entry| entry.id == key)
                .max_by_key(|entry| entry.available())
                .cloned(),
        }
    }

    /// Models whose API key is set: what a picker should offer.
    pub fn available(&self) -> Vec<Entry> {
        self.entries()
            .iter()
            .filter(|entry| entry.available())
            .cloned()
            .collect()
    }
}

fn efforts(reasoning: Option<bool>, options: Option<&[RawReasoning]>) -> Vec<Effort> {
    let options = options.unwrap_or_default();
    if reasoning != Some(true) {
        return Vec::new();
    }
    let mut levels = Vec::new();
    if options
        .iter()
        .any(|option| option.kind.as_deref() == Some("toggle"))
    {
        levels.push(Effort::Off);
    }
    for option in options {
        for value in option.values.iter().flatten() {
            if let Some(effort) = Effort::parse(value)
                && !levels.contains(&effort)
            {
                levels.push(effort);
            }
        }
    }
    levels
}

fn price(cost: Option<&RawCost>) -> Option<Price> {
    let cost = cost?;
    let input = cost.input?;
    Some(Price {
        input,
        output: cost.output.unwrap_or(0.0),
        cache_read: cost.cache_read.unwrap_or(input),
        cache_write: cost.cache_write.unwrap_or(input),
    })
}

/// Reading the list is one burst of small pieces (a 7 MB document of them),
/// and the allocator keeps every page it touched. Hand them back: the catalog
/// itself needs a fraction of that.
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim walks the allocator's own free lists, nothing else.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The key variable a provider reads before the one models.dev lists, where
/// that one is shared with a provider taking other keys.
fn own_key(provider: &str) -> Option<&'static str> {
    match provider {
        "opencode-go" => Some("OPENCODE_GO_API_KEY"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyless_local_providers_join_the_list() {
        let dir = std::env::temp_dir().join(format!("shroom-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("providers.json");
        std::fs::write(
            &path,
            r#"{"bifrost": {"name": "Bifrost", "api": "http://127.0.0.1:8099/openai/v1",
                "models": {"pcai/m": {"tool_call": true, "limit": {"context": 1000}}}}}"#,
        )
        .unwrap();
        let catalog = Catalog::default().with_local(&path);
        let entry = catalog.find("bifrost/pcai/m").expect("listed");
        assert!(entry.available(), "no key needed");
        assert!(entry.model().is_some());
        assert!(
            Catalog::default()
                .with_local(&dir.join("none.json"))
                .entries()
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refresh_replaces_entries_in_place() {
        let catalog = Catalog::parse(SAMPLE).unwrap();
        assert!(catalog.find("deepseek/deepseek-flash").is_some());
        let other = Catalog::parse(
            r#"{"solo": {"id": "solo", "env": ["X"], "api": "https://x.test",
                "models": {"only": {"id": "only", "tool_call": true}}}}"#,
        )
        .unwrap();
        // A catalog cloned before the refresh (as the UI holds) sees it.
        let held = catalog.clone();
        assert!(catalog.replace_with(other.clone()));
        assert!(held.find("solo/only").is_some());
        assert!(held.find("deepseek/deepseek-flash").is_none());
        // Replacing with the same list again changes nothing.
        assert!(!catalog.replace_with(other));
    }

    const SAMPLE: &str = r#"{
      "deepseek": { "id": "deepseek", "name": "DeepSeek", "env": ["SHROOM_TEST_NO_SUCH_KEY"],
        "api": "https://api.deepseek.com", "models": {
          "deepseek-flash": { "id": "deepseek-flash", "name": "DeepSeek V4.1 Flash", "reasoning": true,
            "reasoning_options": [{"type":"toggle"},{"type":"effort","values":["low","high","max"]}],
            "tool_call": true, "interleaved": {"field": "reasoning_content"},
            "limit": {"context": 1000000, "output": 393216},
            "modalities": {"input": ["text", "image"], "output": ["text"]},
            "cost": {"input": 0.15, "output": 0.6, "cache_read": 0.003} },
          "no-tools": { "id": "no-tools", "tool_call": false } } },
      "lonely": { "id": "lonely", "env": ["X"], "models": { "m": { "tool_call": true } } },
      "compat": { "id": "compat", "name": "Compat", "env": ["PATH"], "api": "https://x.test/v1",
        "models": { "m1": { "id": "m1", "tool_call": true, "reasoning": false,
          "modalities": {"input": ["text"], "output": ["text"]} },
          "m2": { "id": "m2", "tool_call": true },
          "m3": { "id": "m3", "tool_call": true, "reasoning": true,
            "reasoning_options": [{"type":"effort","values":["low","medium","xhigh"]}] } } }
    }"#;

    #[test]
    fn opencode_go_reads_its_own_key_first() {
        let json = r#"{
            "opencode": {"id": "opencode", "env": ["OPENCODE_API_KEY"], "api": "https://opencode.ai/inference/openai/v1",
                "models": {"m": {"id": "m", "tool_call": true}}},
            "opencode-go": {"id": "opencode-go", "env": ["OPENCODE_API_KEY"], "api": "https://opencode.ai/inference/go/openai/v1",
                "models": {"m": {"id": "m", "tool_call": true}}}
        }"#;
        let catalog = Catalog::parse(json).unwrap();
        let env = |provider: &str| {
            catalog
                .entries()
                .iter()
                .find(|e| e.provider == provider)
                .unwrap()
                .env
                .clone()
        };
        assert_eq!(
            env("opencode-go"),
            ["OPENCODE_GO_API_KEY", "OPENCODE_API_KEY"]
        );
        assert_eq!(env("opencode"), ["OPENCODE_API_KEY"], "Zen keeps its key");
    }

    #[test]
    fn parses_what_we_can_call() {
        let catalog = Catalog::parse(SAMPLE).unwrap();
        let keys: Vec<String> = catalog.entries().iter().map(Entry::key).collect();
        assert_eq!(
            keys,
            [
                "compat/m1",
                "compat/m2",
                "compat/m3",
                "deepseek/deepseek-flash"
            ],
            "no tools / no endpoint skipped"
        );
        let flash = catalog.find("deepseek-flash").unwrap();
        assert_eq!(
            flash.efforts,
            [Effort::Off, Effort::Low, Effort::High, Effort::Max]
        );
        assert_eq!(flash.default_effort(), Some(Effort::High));
        assert_eq!(flash.next_effort(Some(Effort::Max)), Some(Effort::Off));
        assert_eq!(flash.context, 1_000_000);
        assert!(flash.passback);
        assert_eq!(
            flash.price.unwrap().cache_write,
            0.15,
            "missing price falls back to input"
        );
        assert!(!flash.available(), "key not set");

        // A template that takes low/medium/xhigh (Qwen 3.x shape): xhigh
        // stays its own level and is the default (strongest below max).
        let m3 = catalog.find("compat/m3").unwrap();
        assert_eq!(m3.efforts, [Effort::Low, Effort::Medium, Effort::XHigh]);
        assert_eq!(m3.default_effort(), Some(Effort::XHigh));
        assert_eq!(m3.next_effort(Some(Effort::XHigh)), Some(Effort::Low));

        let compat = catalog.find("compat/m1").unwrap();
        assert!(compat.available(), "PATH is always set");
        assert!(compat.efforts.is_empty());
        assert_eq!(compat.next_effort(None), None);
        assert!(compat.model().is_some());
        assert!(flash.vision && flash.model().is_some_and(|m| m.sees_images()));
        assert!(!compat.vision, "text-only input");
        assert!(!compat.model().unwrap().sees_images());
        assert!(
            catalog.find("compat/m2").unwrap().vision,
            "no modalities listed: assume it sees"
        );
        assert_eq!(catalog.available().len(), 3);
    }

    #[test]
    fn only_gateways_that_document_the_fields_get_reasoning_back() {
        // OpenRouter: the plaintext alias and reasoning_details are both its
        // own documented fields. DeepSeek: the plaintext field, not details.
        // OpenAI proper: neither — it takes no reasoning on a message.
        let json = r#"
        {
          "openrouter": { "id": "openrouter", "name": "OpenRouter",
            "env": ["OPENROUTER_API_KEY"],
            "api": "https://openrouter.ai/api/v1",
            "models": { "meta/muse-ember-1.1": { "id": "meta/muse-ember-1.1",
              "name": "Muse Ember", "tool_call": true, "reasoning": true } } },
          "deepseek": { "id": "deepseek", "name": "DeepSeek",
            "env": ["DEEPSEEK_API_KEY"],
            "api": "https://api.deepseek.com",
            "models": { "deepseek-flash": { "id": "deepseek-flash",
              "name": "Flash", "tool_call": true, "reasoning": true,
              "interleaved": { "field": "reasoning_content" } } } },
          "openai": { "id": "openai", "name": "OpenAI",
            "env": ["OPENAI_API_KEY"],
            "models": { "gpt-5": { "id": "gpt-5",
              "name": "GPT-5", "tool_call": true, "reasoning": true } } }
        }"#;
        let catalog = Catalog::parse(json).unwrap();
        let router = catalog
            .find("openrouter/meta/muse-ember-1.1")
            .unwrap()
            .model()
            .unwrap();
        assert!(router.reasoning_passback, "openrouter takes the alias");
        assert!(router.details_passback, "and its own details field");
        let deep = catalog
            .find("deepseek/deepseek-flash")
            .unwrap()
            .model()
            .unwrap();
        assert!(deep.reasoning_passback, "deepseek requires it");
        assert!(!deep.details_passback, "deepseek takes no details");
        let openai = catalog.find("openai/gpt-5").unwrap().model().unwrap();
        assert!(
            !openai.reasoning_passback,
            "a reasoning model is not a gateway: OpenAI takes no reasoning field"
        );
        assert!(!openai.details_passback);
    }
}
