//! Model list from models.dev: which models exist, what they cost, how big
//! their context is, whether and how they think. Cached on disk, refreshed
//! in the background; a missing network never blocks startup.

use std::path::Path;
use std::time::{Duration, SystemTime};

use genai::resolver::{AuthData, Endpoint};
use genai::{ModelIden, ServiceTarget};
use serde::Deserialize;
use serde_json::Value;

use crate::{AdapterKind, Effort, Model, Price};

pub const URL: &str = "https://models.dev/api.json";
/// Older caches are refreshed (in the background) on the next start.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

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
        model.reasoning_passback = self.passback || self.provider == "deepseek";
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
    pub entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct RawProvider {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    env: Vec<String>,
    api: Option<String>,
    #[serde(default)]
    models: serde_json::Map<String, Value>,
}

impl Catalog {
    pub fn parse(json: &str) -> Result<Self, String> {
        let providers: serde_json::Map<String, Value> =
            serde_json::from_str(json).map_err(|err| err.to_string())?;
        let mut entries = Vec::new();
        for (key, value) in providers {
            let Ok(provider) = serde_json::from_value::<RawProvider>(value) else {
                continue;
            };
            let id = if provider.id.is_empty() {
                key
            } else {
                provider.id
            };
            let native = matches!(id.as_str(), "deepseek" | "anthropic" | "openai");
            if !native && provider.api.is_none() {
                continue;
            }
            for (model_id, model) in &provider.models {
                // Agents need tools; skip models that can't call them.
                if model["tool_call"].as_bool() != Some(true) {
                    continue;
                }
                entries.push(Entry {
                    provider: id.clone(),
                    provider_name: provider.name.clone(),
                    id: model["id"].as_str().unwrap_or(model_id).to_string(),
                    name: model["name"].as_str().unwrap_or(model_id).to_string(),
                    env: provider.env.clone(),
                    api: provider.api.clone(),
                    efforts: efforts(model),
                    context: model["limit"]["context"].as_u64().unwrap_or(0),
                    output: model["limit"]["output"].as_u64().unwrap_or(0),
                    price: price(&model["cost"]),
                    passback: model["interleaved"]["field"].as_str() == Some("reasoning_content"),
                    vision: model["modalities"]["input"]
                        .as_array()
                        .is_none_or(|input| input.iter().any(|kind| kind == "image")),
                });
            }
        }
        entries.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
        Ok(Self { entries })
    }

    /// The cached list, if there is one.
    pub fn load(cache: &Path) -> Option<Self> {
        Self::parse(&std::fs::read_to_string(cache).ok()?).ok()
    }

    /// Plus the user's own providers at `path` (models.dev's format), e.g. a
    /// local gateway; one without `env` takes no key.
    pub fn with_local(mut self, path: &Path) -> Self {
        if let Some(local) = Self::load(path) {
            self.entries.extend(local.entries);
        }
        self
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
    pub fn with_agy_models(mut self, models: &[(String, String)]) -> Self {
        for (id, name) in models {
            let (id, name) = (id.clone(), name.clone());
            self.entries.push(Entry {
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

    /// By `provider/model`, or by bare model id (first usable match wins).
    pub fn find(&self, key: &str) -> Option<&Entry> {
        match key.split_once('/') {
            Some((provider, id)) => self
                .entries
                .iter()
                .find(|entry| entry.provider == provider && entry.id == id),
            None => self
                .entries
                .iter()
                .filter(|entry| entry.id == key)
                .max_by_key(|entry| entry.available()),
        }
    }

    /// Models whose API key is set: what a picker should offer.
    pub fn available(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|entry| entry.available())
            .collect()
    }
}

fn efforts(model: &Value) -> Vec<Effort> {
    if model["reasoning"].as_bool() != Some(true) {
        return Vec::new();
    }
    let options = model["reasoning_options"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut levels = Vec::new();
    if options.iter().any(|o| o["type"] == "toggle") {
        levels.push(Effort::Off);
    }
    for option in &options {
        for value in option["values"].as_array().into_iter().flatten() {
            if let Some(effort) = value.as_str().and_then(Effort::parse)
                && !levels.contains(&effort)
            {
                levels.push(effort);
            }
        }
    }
    levels
}

fn price(cost: &Value) -> Option<Price> {
    let input = cost["input"].as_f64()?;
    Some(Price {
        input,
        output: cost["output"].as_f64().unwrap_or(0.0),
        cache_read: cost["cache_read"].as_f64().unwrap_or(input),
        cache_write: cost["cache_write"].as_f64().unwrap_or(input),
    })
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
                .entries
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).unwrap();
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
    fn parses_what_we_can_call() {
        let catalog = Catalog::parse(SAMPLE).unwrap();
        let keys: Vec<String> = catalog.entries.iter().map(Entry::key).collect();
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
}
