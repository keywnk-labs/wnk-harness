//! Configure providers and models in `models.toml`. The CLI or library host
//! chooses the file location.
//!
//! ```toml
//! default_model = "vllm/Qwen/Qwen3-Coder-30B-A3B-Instruct"
//!
//! [providers.vllm]
//! base_url = "http://127.0.0.1:8000/v1"
//! api_key = "${VLLM_API_KEY}"
//!
//! [[providers.vllm.models]]
//! id = "Qwen/Qwen3-Coder-30B-A3B-Instruct"
//! name = "Qwen3 Coder 30B"
//! context_window = 65536
//! max_tokens = 8192
//! ```
//!
//! Values in `base_url`, `api_key` and `headers` may name environment
//! variables (`${NAME}`), expanded when a turn starts so keys stay out of
//! the file and out of backups.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::expand;

pub const FILE: &str = "models.toml";
const PROVIDER_MAX: usize = 48;
/// Default context window (in tokens) when a model does not specify one.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 32_768;
/// Smallest context window that makes sense for a tool-using conversation.
const MIN_CONTEXT_WINDOW: u64 = 1_024;

/// The `--init` template includes a commented example for a local vLLM server.
pub const TEMPLATE: &str = r#"# OpenAI-compatible providers and models for wnk-harness.
# Changes take effect on the next turn.
# Use ${ENV_VAR} for API keys so secrets never sit in plain text.

# default_model = "vllm/Qwen/Qwen3-Coder-30B-A3B-Instruct"

# [routing]
# fast = "vllm/fast-model"
# fast_max_chars = 0

# [providers.vllm]
# protocol = "chat_completions"  # or "anthropic", "responses"
# prompt_caching = true  # optional for Anthropic only
# base_url = "http://127.0.0.1:8000/v1"
# api_key = "${VLLM_API_KEY}"
#
# [providers.vllm.extra_body]
# top_k = 20
#
# [[providers.vllm.models]]
# id = "Qwen/Qwen3-Coder-30B-A3B-Instruct"
# name = "Qwen3 Coder 30B"
# Optional limits. Omit these to use provider metadata.
# context_window = 65536
# max_tokens = 8192
# vision = false
# Optional US cents per million tokens.
# price = { input = 100, output = 200, cached = 20 }
# extra_body = { temperature = 0.2, chat_template_kwargs = { enable_thinking = true } }
"#;

/// Optional routing policy for a new turn: which work goes to a fast model in place of the
/// default one. Explicit choices pin the whole turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    pub fast: String,
    /// Allow the fast model for short, fresh text prompts. Zero disables this.
    #[serde(default)]
    pub fast_max_chars: usize,
}

/// Every choice between the two models is made here. `None` is the default model. A turn whose
/// model the user named is not routed at all: it and the work it delegates stay with that model.
impl Routing {
    /// For a turn: the fast model if the request suits it.
    pub(crate) fn for_turn(&self, request: &crate::Request) -> Option<&str> {
        let effort = request.effort.as_deref().unwrap_or("").trim();
        let short = self.fast_max_chars > 0
            && request.resume.is_none()
            && request.prompt.chars().count() <= self.fast_max_chars;
        let fast = request.images.is_empty() && (matches!(effort, "low" | "minimal") || (effort.is_empty() && short));
        fast.then_some(self.fast.as_str())
    }

    /// For work that a turn delegates: the fast model to look, the default one to change files.
    pub(crate) fn for_child(&self, edit: bool) -> Option<&str> {
        (!edit).then_some(self.fast.as_str())
    }

    /// For the summary of a conversation.
    pub(crate) fn for_summary(&self) -> &str {
        &self.fast
    }
}

/// All providers and models configured in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsBook {
    /// Default `provider/model-id` when the request omits its model.
    /// An empty value selects the first model of the first provider.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing: Option<Routing>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderSpec>,
}

/// The provider wire format: `chat_completions`, `anthropic` or `responses`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    ChatCompletions,
    Anthropic,
    Responses,
}

/// A model API endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSpec {
    pub protocol: Protocol,
    pub prompt_caching: bool,
    /// Base URL including `/v1` when the server expects it, e.g.
    /// `http://127.0.0.1:8000/v1`.
    pub base_url: String,
    /// Optional Bearer token (or `${ENV_VAR}`). Empty: no `Authorization`
    /// header is sent unless `headers` sets one.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Additional HTTP headers sent on every request.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Extra JSON fields merged into `/chat/completions` requests for every
    /// model of this provider.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, Value>,
    pub models: Vec<ModelSpec>,
}

/// One model served by a [`ProviderSpec`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSpec {
    /// Model identifier sent in the API `model` field, e.g.
    /// `Qwen/Qwen3-Coder-30B-A3B-Instruct`.
    pub id: String,
    /// Display name. An empty value falls back to `id`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Total context length in tokens (`--max-model-len` in vLLM).
    pub context_window: Option<u64>,
    /// Optional cap on completion tokens per step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Whether image attachments may be sent as `image_url` parts.
    pub vision: Option<bool>,
    #[serde(skip)]
    pub detected: Option<super::discovery::Metadata>,
    /// Optional integer US cents per million tokens. Never inferred from model names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<Price>,
    /// Model-specific extra JSON fields (override `provider.extra_body`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub input: u64,
    pub output: u64,
    pub cached: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

/// A model available for selection by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// Full `<provider>/<model.id>` key for [`Request::model`](crate::Request::model).
    pub key: String,
    /// Friendly label (`name`, or `id`).
    pub label: String,
    pub context_window: u64,
    pub detected: Option<super::discovery::Metadata>,
    pub estimated: bool,
    /// Whether the model accepts image input.
    pub vision: bool,
    /// Selected when the request does not name a model.
    pub default_model: bool,
}

/// A model resolved for a turn, with `${ENV}` placeholders expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub protocol: Protocol,
    /// `<provider>/<id>`.
    pub key: String,
    /// Raw model id sent in the JSON body (`model`).
    pub id: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub context_window: u64,
    pub max_tokens: Option<u32>,
    pub vision: bool,
    /// What its tokens cost, for a host that keeps accounts.
    pub price: Option<Price>,
    pub extra_body: BTreeMap<String, Value>,
}

/// Where a provider is reached, with `${ENV}` placeholders expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Without a trailing `/`.
    pub base_url: String,
    /// `None` when it is empty.
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl ProviderSpec {
    /// Where it is reached, with `${ENV}` variables expanded via `variable`.
    /// A turn and a check reach a provider the same way.
    pub fn endpoint(&self, variable: &dyn Fn(&str) -> Option<String>) -> Endpoint {
        let base_url = expand(self.base_url.trim(), variable).trim_end_matches('/').to_string();
        let api_key = expand(self.api_key.trim(), variable).trim().to_string();
        let mut api_key = Some(api_key).filter(|key| !key.is_empty());
        let mut headers: Vec<_> = self.headers.iter().map(|(k, v)| (k.clone(), expand(v, variable))).collect();
        if self.protocol == Protocol::Anthropic {
            if let Some(key) = api_key.take()
                && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-api-key"))
            {
                headers.push(("x-api-key".into(), key));
            }
            if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("anthropic-version")) {
                headers.push(("anthropic-version".into(), "2023-06-01".into()));
            }
        }
        Endpoint { base_url, api_key, headers }
    }
}

/// Whether `name` is a valid provider key (`letters`, `digits`, `-`, `_`).
pub fn is_provider_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= PROVIDER_MAX
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl ModelsBook {
    /// Parse and validate `text` as a `models.toml` document.
    pub fn read(text: &str) -> anyhow::Result<Self> {
        let mut book: Self = toml::from_str(text)?;
        // Normalized once here: every lookup compares names as they are held.
        book.default_model = book.default_model.trim().to_string();
        for model in book.providers.values_mut().flat_map(|provider| &mut provider.models) {
            model.id = model.id.trim().to_string();
            model.name = model.name.trim().to_string();
        }
        book.check()?;
        Ok(book)
    }

    /// Validate every provider, model, and `default_model`.
    pub fn check(&self) -> anyhow::Result<()> {
        for (provider_id, provider) in &self.providers {
            if !is_provider_id(provider_id) {
                bail!(trf!(
                    "provider \"{provider_id}\": name must be letters, digits, - or _",
                    "供應商「{provider_id}」：名稱只能包含英文字母、數字、- 或 _"
                ));
            }
            if provider.prompt_caching && provider.protocol != Protocol::Anthropic {
                bail!("prompt_caching requires the anthropic protocol for {provider_id}")
            }
            let url = provider.base_url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                bail!(trf!(
                    "provider \"{provider_id}\": base_url must start with http:// or https://",
                    "供應商「{provider_id}」：base_url 必須以 http:// 或 https:// 開頭"
                ));
            }
            if provider.models.is_empty() {
                bail!(trf!("provider \"{provider_id}\" lists no models", "供應商「{provider_id}」沒有列出任何模型"));
            }
            let mut seen = HashSet::new();
            for model in &provider.models {
                let id = model.id.as_str();
                if id.is_empty() {
                    bail!(trf!(
                        "provider \"{provider_id}\" has a model with an empty id",
                        "供應商「{provider_id}」有一個沒有填 id 的模型"
                    ));
                }
                if !seen.insert(id) {
                    bail!(trf!(
                        "provider \"{provider_id}\" lists model \"{id}\" twice",
                        "供應商「{provider_id}」重複列出了模型「{id}」"
                    ));
                }
                if model.context_window.is_some_and(|n| n < MIN_CONTEXT_WINDOW) {
                    bail!(trf!(
                        "model \"{provider_id}/{id}\": context_window must be at least {MIN_CONTEXT_WINDOW}",
                        "模型「{provider_id}/{id}」：context_window 至少需要 {MIN_CONTEXT_WINDOW}"
                    ));
                }
                // Messages takes no request without it, and no length is right for every model.
                if provider.protocol == Protocol::Anthropic && model.max_tokens.is_none() {
                    bail!(trf!(
                        "model \"{provider_id}/{id}\": set max_tokens, which the anthropic protocol requires",
                        "模型「{provider_id}/{id}」：anthropic 協定需要設定 max_tokens"
                    ));
                }
                if model.max_tokens == Some(0) {
                    bail!(trf!(
                        "model \"{provider_id}/{id}\": max_tokens must be greater than 0",
                        "模型「{provider_id}/{id}」：max_tokens 必須大於 0"
                    ));
                }
            }
        }
        if let Some(Routing { fast, .. }) = &self.routing
            && (fast.trim().is_empty() || self.find_spec(Some(fast)).is_none())
        {
            bail!("Unknown routing model: {fast}");
        }
        let default = &self.default_model;
        if !default.is_empty() && self.find_spec(Some(default)).is_none() {
            bail!(trf!(
                "default_model \"{default}\" does not match any configured provider/model",
                "default_model「{default}」未對應到任何已設定的 provider/model"
            ));
        }
        Ok(())
    }

    pub fn model_count(&self) -> usize {
        self.providers.values().map(|provider| provider.models.len()).sum()
    }

    pub fn has_models(&self) -> bool {
        self.model_count() > 0
    }

    /// Every configured model in deterministic order, for UI pickers.
    pub fn choices(&self) -> Vec<ModelChoice> {
        let default = self.find_spec(None).map(|(provider, _, model)| (provider, model.id.as_str()));
        let mut out = Vec::new();
        for (provider_id, provider) in &self.providers {
            for model in &provider.models {
                let id = &model.id;
                let label = if model.name.is_empty() { id.clone() } else { model.name.clone() };
                out.push(ModelChoice {
                    key: format!("{provider_id}/{id}"),
                    label,
                    context_window: model.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
                    detected: model.detected.clone(),
                    estimated: model.context_window.is_none(),
                    vision: model.vision.unwrap_or_default(),
                    default_model: default == Some((provider_id, id)),
                });
            }
        }
        out
    }

    /// Look up `wanted` (`Some("provider/model")` or `Some("model")`), or
    /// the default model when `wanted` is `None` / empty.
    pub fn find_spec(&self, wanted: Option<&str>) -> Option<(&str, &ProviderSpec, &ModelSpec)> {
        let wanted = wanted.map(str::trim).filter(|s| !s.is_empty());
        let target = match wanted {
            Some(explicit) => explicit,
            None if !self.default_model.is_empty() => self.default_model.as_str(),
            None => {
                let (provider_id, provider) = self.providers.iter().next()?;
                let model = provider.models.first()?;
                return Some((provider_id.as_str(), provider, model));
            }
        };
        if let Some((provider_id, model_id)) = target.split_once('/')
            && let Some((key, provider)) = self.providers.get_key_value(provider_id)
            && let Some(model) = provider.models.iter().find(|m| m.id == model_id)
        {
            return Some((key.as_str(), provider, model));
        }
        // Fallback: match an unambiguous bare `model.id` (including HF ids like `Org/Model`).
        let mut matches = self
            .providers
            .iter()
            .flat_map(|(pid, p)| p.models.iter().filter(move |m| m.id == target).map(move |m| (pid.as_str(), p, m)));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// Resolve `wanted` with `${ENV}` variables expanded via `variable`.
    pub fn resolve(
        &self,
        wanted: Option<&str>,
        variable: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<ResolvedModel> {
        if !self.has_models() {
            bail!(tr!("no models are configured in models.toml yet", "models.toml 中尚未設定任何模型"));
        }
        let Some((provider_id, provider, model)) = self.find_spec(wanted) else {
            let asked = wanted.unwrap_or_default().trim();
            bail!(trf!("model \"{asked}\" was not found in models.toml", "在 models.toml 中找不到模型「{asked}」"));
        };
        let Endpoint { base_url, api_key, headers } = provider.endpoint(variable);
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            bail!(trf!(
                "provider \"{provider_id}\": base_url resolved to an empty or non-HTTP address",
                "供應商「{provider_id}」：base_url 展開後不是有效的 HTTP 位址"
            ));
        }
        let mut extra_body = provider.extra_body.clone();
        if provider.prompt_caching {
            extra_body.entry("cache_control".into()).or_insert_with(|| serde_json::json!({"type":"ephemeral"}));
        }
        for (k, v) in &model.extra_body {
            extra_body.insert(k.clone(), v.clone());
        }
        let id = model.id.clone();
        Ok(ResolvedModel {
            protocol: provider.protocol,
            key: format!("{provider_id}/{id}"),
            id,
            base_url,
            api_key,
            headers,
            context_window: model.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            max_tokens: model.max_tokens,
            vision: model.vision.unwrap_or_default(),
            price: model.price,
            extra_body,
        })
    }
}

/// Where `models.toml` lives on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsStore {
    file: PathBuf,
}

impl ModelsStore {
    pub fn at(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Read `models.toml`. An absent file is an empty book. `Err` says why
    /// the file cannot be read or fails its checks.
    pub fn load(&self) -> Result<ModelsBook, String> {
        let read = match std::fs::read_to_string(&self.file) {
            Ok(text) => ModelsBook::read(&text).map_err(|error| format!("{error:#}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ModelsBook::default()),
            Err(error) => Err(error.to_string()),
        };
        read.map_err(|why| {
            let problem = format!("{}: {why}", self.file.display());
            log::warn!("models not loaded: {problem}");
            problem
        })
    }

    /// Create `models.toml` with [`TEMPLATE`] if it does not exist yet, and
    /// return its path so the host can open it in the user's editor.
    pub fn ensure_file(&self) -> anyhow::Result<PathBuf> {
        if !self.file.exists() {
            if let Some(parent) = self.file.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| trf!("cannot create {}", "無法建立 {}", parent.display()))?;
            }
            std::fs::write(&self.file, TEMPLATE)
                .with_context(|| trf!("cannot write {}", "無法寫入 {}", self.file.display()))?;
        }
        Ok(self.file.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE: &str = r#"
default_model = "lab/Qwen/Qwen3-Coder-30B-A3B-Instruct"

[providers.lab]
base_url = "http://192.168.1.50:8000/v1/"
api_key = "${LAB_KEY}"
headers = { X-Team = "core-${TEAM}" }

[providers.lab.extra_body]
top_k = 20
repetition_penalty = 1.05

[[providers.lab.models]]
id = "Qwen/Qwen3-Coder-30B-A3B-Instruct"
name = "Qwen3 Coder 30B"
context_window = 65536
max_tokens = 8192

[providers.lab.models.extra_body]
temperature = 0.2
chat_template_kwargs = { enable_thinking = true }

[providers.local]
base_url = "http://127.0.0.1:8001/v1"

[[providers.local.models]]
id = "gemma-3-12b"
vision = true
"#;

    #[test]
    fn parses_resolves_env_and_merges_extra_body() {
        let book = ModelsBook::read(SAMPLE).unwrap();
        assert_eq!(book.model_count(), 2);
        let choices = book.choices();
        assert_eq!(choices[0].key, "lab/Qwen/Qwen3-Coder-30B-A3B-Instruct");
        assert_eq!(choices[0].label, "Qwen3 Coder 30B");
        assert_eq!(choices[1].key, "local/gemma-3-12b");
        assert_eq!(choices[1].context_window, DEFAULT_CONTEXT_WINDOW);
        assert!(book.resolve(Some("local/gemma-3-12b"), &|_| None).unwrap().vision);

        let env = |name: &str| match name {
            "LAB_KEY" => Some("secret-123".to_string()),
            "TEAM" => Some("ai".to_string()),
            _ => None,
        };
        // Default resolution picks `default_model` and handles `/` inside HF model IDs.
        let resolved = book.resolve(None, &env).unwrap();
        assert_eq!(resolved.id, "Qwen/Qwen3-Coder-30B-A3B-Instruct");
        assert_eq!(resolved.base_url, "http://192.168.1.50:8000/v1");
        assert_eq!(resolved.api_key.as_deref(), Some("secret-123"));
        assert_eq!(resolved.headers, vec![("X-Team".to_string(), "core-ai".to_string())]);
        assert_eq!(resolved.extra_body.get("top_k"), Some(&json!(20)));
        assert_eq!(resolved.extra_body.get("temperature"), Some(&json!(0.2)));
        assert_eq!(resolved.extra_body.get("chat_template_kwargs"), Some(&json!({"enable_thinking": true})));

        // Bare model id resolves when unambiguous across providers.
        let bare = book.resolve(Some("Qwen/Qwen3-Coder-30B-A3B-Instruct"), &|_| None).unwrap();
        assert_eq!(bare.key, "lab/Qwen/Qwen3-Coder-30B-A3B-Instruct");
        assert_eq!(bare.api_key, None);

        // Round-trips through TOML cleanly.
        let encoded = toml::to_string_pretty(&book).unwrap();
        assert_eq!(ModelsBook::read(&encoded).unwrap(), book);
    }

    #[test]
    fn choices_mark_the_resolved_default_and_each_models_vision_support() {
        let mut book = ModelsBook::read(SAMPLE).unwrap();
        book.default_model = "gemma-3-12b".into();
        let choices = book.choices();
        assert!(!choices[0].default_model && !choices[0].vision);
        assert!(choices[1].default_model && choices[1].vision);
        book.default_model.clear();
        assert!(book.choices()[0].default_model);
    }

    #[test]
    fn rejects_invalid_providers_and_models() {
        for bad in [
            "[providers.\"bad name\"]\nbase_url = \"http://localhost:8000\"\n[[providers.\"bad name\".models]]\nid = \"m\"\n",
            "[providers.vllm]\nbase_url = \"ftp://localhost\"\n[[providers.vllm.models]]\nid = \"m\"\n",
            "[providers.vllm]\nbase_url = \"http://localhost:8000\"\n",
            "[providers.vllm]\nbase_url = \"http://localhost:8000\"\n[[providers.vllm.models]]\nid = \" \"\n",
            "[providers.vllm]\nbase_url = \"http://localhost:8000\"\n[[providers.vllm.models]]\nid = \"m\"\n[[providers.vllm.models]]\nid = \"m\"\n",
            "[providers.vllm]\nbase_url = \"http://localhost:8000\"\n[[providers.vllm.models]]\nid = \"m\"\ncontext_window = 512\n",
            "[providers.vllm]\nbase_url = \"http://localhost:8000\"\n[[providers.vllm.models]]\nid = \"m\"\nmax_tokens = 0\n",
            "default_model = \"vllm/missing\"\n[providers.vllm]\nbase_url = \"http://localhost:8000\"\n[[providers.vllm.models]]\nid = \"m\"\n",
        ] {
            assert!(ModelsBook::read(bad).is_err(), "accepted invalid models.toml:\n{bad}");
        }
        // Empty / all-commented template is valid and simply has 0 models.
        let empty = ModelsBook::read(TEMPLATE).unwrap();
        assert!(!empty.has_models());
    }
}
