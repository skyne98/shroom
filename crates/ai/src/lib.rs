//! Unified LLM client: one context, one event stream, any provider.
//!
//! Thin adapter over [`genai`] (openai, anthropic, gemini, groq, deepseek, xai,
//! ollama, cohere, ...). It exists only to give the app one stable shape:
//! [`Context`] in, [`Event`] stream out, with unified tools, thinking blocks,
//! usage and cost. Providers, SSE parsing and auth stay in genai.
//!
//! ```no_run
//! # async fn run() -> Result<(), shroom_ai::Error> {
//! use futures_util::StreamExt;
//! use shroom_ai::{Client, Context, Event, Message, Model, Tool};
//!
//! let model = Model::anthropic("claude-sonnet-4-20250514");
//! let mut ctx = Context::new().system("be brief");
//! ctx.messages.push(Message::user("hi"));
//! ctx.tools.push(Tool::new("get_time", "current time", serde_json::json!({"type":"object"})));
//!
//! let mut stream = Client::new().stream(&model, &ctx);
//! while let Some(event) = stream.next().await {
//!     match event? {
//!         Event::TextDelta { delta, .. } => print!("{delta}"),
//!         Event::Done { usage, .. } => println!("\n{usage:?}"),
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::pin::Pin;

use futures_util::{Stream, StreamExt};
pub use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, ContentPart, MessageContent, ToolCall,
    ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{ModelIden, ModelSpec, ServiceTarget};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod agy;
pub mod agy_mcp;
pub mod agy_session;
pub mod catalog;
pub mod claude;
pub mod detach;
mod faux;
pub mod image;
pub mod usage;

pub use image::Image;

pub use faux::faux;

pub type EventStream = Pin<Box<dyn Stream<Item = Result<Event, Error>> + Send>>;

/// Why a model call failed, sorted by what the caller should do about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 401/403 or no key: the user has to fix their key.
    Auth,
    /// 402 or quota wording: the account is out of credit.
    Billing,
    /// 429: wait and retry.
    RateLimit,
    /// 5xx, 529, "overloaded": the provider is struggling; retry.
    Overloaded,
    /// Connection reset, DNS, TLS, timeout, stream cut: retry.
    Network,
    /// The stream went quiet for too long: retry.
    Stalled,
    /// The conversation no longer fits the model's context window (413, or a
    /// 400 that says so). Retrying only helps after compacting it.
    Overflow,
    /// 400 / 404 / 422: the request itself is wrong (model id, parameters).
    /// Retrying the same request won't help.
    Request,
    /// 404: the model or endpoint does not exist. Pick another model;
    /// retrying the same request will not help.
    NotFound,
    /// The provider refused the content itself (safety or policy).
    /// Retrying the same request will not help; rephrasing might.
    Refused,
    /// The provider answered with nothing usable: retry once or twice.
    Empty,
    Cancelled,
    Other,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub kind: Kind,
    pub status: Option<u16>,
    /// Seconds the provider asked us to wait (`retry-after`).
    pub retry_after: Option<f64>,
    /// The provider's own error code or type (insufficient_quota,
    /// model_not_found, ...), when the error body carried one.
    pub code: Option<String>,
    /// First line of the provider's message.
    pub message: String,
}

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            retry_after: None,
            code: None,
            message: message.into(),
        }
    }

    /// Worth trying the same request again.
    pub fn retryable(&self) -> bool {
        matches!(
            self.kind,
            Kind::RateLimit | Kind::Overloaded | Kind::Network | Kind::Stalled | Kind::Empty
        )
    }

    fn from_genai(err: &genai::Error) -> Self {
        // Streaming errors carry the HTTP status only in their text
        // ("Status: 429 Too Many Requests"), not in status().
        let status = err.status().map(|status| status.as_u16()).or_else(|| {
            let text = err.to_string();
            let at = text.find("Status: ")? + "Status: ".len();
            text[at..].get(..3)?.parse().ok()
        });
        let retry_after = err.headers().and_then(retry_after);
        let text = err.to_string();
        if std::env::var_os("SHROOM_AI_DEBUG").is_some() {
            eprintln!("[shroom-ai] provider error (status {status:?}): {text:?}");
        }
        let mut error = classify(status, &text);
        error.retry_after = retry_after;
        error
    }
}

/// Kind from the HTTP status, else from the provider's wording.
pub fn classify(status: Option<u16>, text: &str) -> Error {
    let lower = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let overflow = has(&[
        "context length",
        "context_length",
        "context window",
        "context size",
        "maximum context",
        "prompt is too long",
        "input is too long",
        "too many tokens",
        "input token count",
        "reduce the length",
    ]);
    // A 403 that names a region or a forbidden country is not a key
    // problem: retrying with a new key cannot fix it, and blaming the key
    // sends the user chasing the wrong setting. Other 403s still mean the
    // credentials were refused.
    let region_blocked = has(&[
        "regionerror",
        "not available in your country",
        "not available in your region",
    ]);
    let code = provider_code(text);
    let from_code = code.as_deref().and_then(kind_for_code);
    let kind = from_code.unwrap_or_else(|| match status {
        Some(403) if region_blocked => Kind::Request,
        Some(401 | 403) => Kind::Auth,
        Some(404) => Kind::NotFound,
        Some(402) => Kind::Billing,
        Some(429) if has(&["quota", "insufficient", "billing", "balance", "credit"]) => {
            Kind::Billing
        }
        Some(429) => Kind::RateLimit,
        Some(408) => Kind::Network,
        Some(500..=599) => Kind::Overloaded,
        Some(413) => Kind::Overflow,
        Some(400..=499) | None if overflow => Kind::Overflow,
        Some(400..=499) => Kind::Request,
        _ if has(&[
            "api key",
            "api_key",
            "apikey",
            "no auth",
            "unauthorized",
            "missingkey",
            "authentication",
        ]) =>
        {
            Kind::Auth
        }
        _ if has(&[
            "insufficient balance",
            "insufficient_quota",
            "billing",
            "payment required",
        ]) =>
        {
            Kind::Billing
        }
        _ if has(&["overloaded", "rate limit", "too many requests"]) => Kind::Overloaded,
        _ if has(&[
            "connection",
            "connect",
            "timed out",
            "timeout",
            "dns",
            "tls",
            "reset",
            "broken pipe",
            "eof",
            "network",
            "error decoding",
            "stream",
            "body",
            "hyper",
            "unexpected end",
        ]) =>
        {
            Kind::Network
        }
        _ => Kind::Other,
    });
    Error {
        kind,
        status,
        retry_after: None,
        code,
        message: first_line(text),
    }
}

/// The provider's error code or type from a JSON error body, if any:
/// error.code first, then error.type, then a top-level code or type.
fn provider_code(text: &str) -> Option<String> {
    let json: Value = serde_json::from_str(&text[text.find('{')?..]).ok()?;
    json["error"]["code"]
        .as_str()
        .or_else(|| json["error"]["type"].as_str())
        .or_else(|| json["code"].as_str())
        .or_else(|| json["type"].as_str())
        .map(str::to_string)
}

/// What a provider code means for the caller, when it is unambiguous.
/// Codes win over the HTTP status: a 429 whose code says the quota is
/// spent is a billing problem, not a rate limit to retry through.
fn kind_for_code(code: &str) -> Option<Kind> {
    Some(match code {
        "insufficient_quota"
        | "billing_hard_limit_reached"
        | "credit_balance_too_low"
        | "payment_required" => Kind::Billing,
        "invalid_api_key"
        | "api_key_expired"
        | "invalid_x_api_key"
        | "authentication_error"
        | "invalid_authentication"
        | "unauthorized"
        | "missing_api_key"
        | "no_api_key" => Kind::Auth,
        "rate_limit_exceeded"
        | "rate_limit_error"
        | "too_many_requests"
        | "resource_exhausted"
        | "rate_limit" => Kind::RateLimit,
        "overloaded_error" | "server_is_overloaded" | "server_overloaded" | "overloaded" => {
            Kind::Overloaded
        }
        "context_length_exceeded"
        | "max_context_length_exceeded"
        | "prompt_too_long"
        | "max_tokens_exceeded"
        | "context_window_exceeded" => Kind::Overflow,
        "model_not_found" | "not_found" => Kind::NotFound,
        "content_policy_violation" | "content_filter" | "safety_violation" | "blocked" => {
            Kind::Refused
        }
        _ => return None,
    })
}

/// The provider's own message: JSON `error.message` when the body has one.
fn first_line(text: &str) -> String {
    let message = text
        .find('{')
        .and_then(|at| serde_json::from_str::<Value>(&text[at..]).ok())
        .and_then(|json| {
            json["error"]["message"]
                .as_str()
                .or_else(|| json["message"].as_str())
                .or_else(|| json["error"].as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("unknown error")
                .to_string()
        });
    message.chars().take(200).collect()
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let get = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok()) {
        return Some(ms / 1000.0);
    }
    get("retry-after").and_then(|v| v.trim().parse::<f64>().ok())
}

// ---------------------------------------------------------------- messages

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Content {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        /// Anthropic's signature over the block: with it the block can be
        /// sent back, unchanged, so the model keeps its reasoning across
        /// tool calls. None for other providers and older sessions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        /// The provider's thought signature for this call: Gemini's
        /// thoughtSignature, or a Responses turn's encrypted reasoning
        /// that genai rides on the call. Replayed verbatim to the same
        /// provider and stripped for any other (see transform_messages).
        /// Empty when the provider gave none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thought_signatures: Vec<String>,
    },
    /// A prepared image (see [`image`]); sent with its `[Image #N]` label.
    Image(Image),
    /// OpenRouter's reasoning_details: the provider's own reasoning blocks
    /// (signed text, encrypted blocks, summaries) that must go back verbatim
    /// and in order to keep continuity across tool rounds. Stored as raw JSON
    /// so nothing is lost; sent as Custom parts with type reasoning.*.
    #[serde(rename = "reasoningDetail")]
    ReasoningDetail {
        data: Value,
    },
}

/// Where an assistant turn came from: provider, api flavor and model id.
/// Pi stamps this triple on every assistant message and replays signed or
/// encrypted thinking only when the target model matches it exactly;
/// shroom does the same (see transform_messages).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub provider: String,
    pub api: String,
    pub model: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Content>,
    /// Set on [`Role::Tool`] messages: the call this result answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Origin of an assistant turn, stamped when the reply is captured.
    /// None on user/tool turns and on sessions stored before origins
    /// existed; those count as foreign at replay time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![Content::Text { text: text.into() }],
            tool_call_id: None,
            origin: None,
        }
    }

    pub fn assistant(content: Vec<Content>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            tool_call_id: None,
            origin: None,
        }
    }

    /// Stamp where this assistant turn came from (see Origin).
    pub fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn tool(call_id: impl Into<String>, result: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: vec![Content::Text {
                text: result.into(),
            }],
            tool_call_id: Some(call_id.into()),
            origin: None,
        }
    }

    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|content| match content {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.content.iter().filter_map(|content| match content {
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
}

impl Tool {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// How a turn's current-time stamp opens (`[Current time: Friday, …]`).
/// The backend stamps each outgoing call with it; lanes that fingerprint
/// conversations (agy) strip it back off before hashing.
pub const CURRENT_TIME_PREFIX: &str = "[Current time: ";

/// Whether a text block is a current-time stamp.
pub fn is_time_stamp(text: &str) -> bool {
    text.starts_with(CURRENT_TIME_PREFIX)
}

#[derive(Clone, Debug, Default)]
pub struct Context {
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// None = provider default.
    pub effort: Option<Effort>,
    /// Groups requests that share a prefix, so the provider routes them to
    /// the same prompt cache (OpenAI `prompt_cache_key`). One per session.
    pub cache_key: Option<String>,
}

/// How hard the model thinks. `Off` disables thinking where the provider
/// supports a toggle (DeepSeek, Anthropic); levels map to the provider's own.
/// `XHigh` is its own level (wire `"xhigh"`), distinct from `Max`
/// (`"max"`): some chat templates accept one and not the other (Qwen 3.x
/// accepts low/medium/xhigh and rejects max).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub fn label(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "off" | "none" | "zero" | "toggle" => Effort::Off,
            "low" | "minimal" => Effort::Low,
            "medium" => Effort::Medium,
            "high" => Effort::High,
            "xhigh" => Effort::XHigh,
            "max" => Effort::Max,
            _ => return None,
        })
    }

    fn genai(self) -> genai::chat::ReasoningEffort {
        use genai::chat::ReasoningEffort as G;
        match self {
            Effort::Off => G::Zero,
            Effort::Low => G::Low,
            Effort::Medium => G::Medium,
            Effort::High => G::High,
            Effort::XHigh => G::XHigh,
            Effort::Max => G::Max,
        }
    }
}

impl Context {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn message(mut self, message: Message) -> Self {
        self.messages.push(message);
        self
    }
}

// ---------------------------------------------------------------- events

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopReason {
    #[default]
    EndTurn,
    MaxTokens,
    ToolUse,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// USD, computed from [`Price`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    pub total: f64,
}

/// USD per million tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Start,
    TextStart {
        index: usize,
    },
    TextDelta {
        index: usize,
        delta: String,
    },
    TextEnd {
        index: usize,
        text: String,
    },
    ThinkingStart {
        index: usize,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    ThinkingEnd {
        index: usize,
        text: String,
    },
    ToolCallStart {
        index: usize,
    },
    ToolCallDelta {
        index: usize,
        delta: String,
    },
    ToolCallEnd {
        index: usize,
        call: (String, String, Value),
    },
    Done {
        message: Message,
        stop: StopReason,
        usage: Usage,
        cost: Cost,
    },
}

// ---------------------------------------------------------------- model

#[derive(Clone)]
pub struct Model {
    spec: ModelSpec,
    /// Pi-style provenance triple stamped onto this model's replies and
    /// compared against stored messages at replay time.
    pub(crate) origin: Origin,
    pub price: Option<Price>,
    /// OpenAI's own API: it takes `prompt_cache_key` (compatible servers
    /// may reject unknown fields, so they never get it).
    cache_key: bool,
    /// Send earlier turns' reasoning back as `reasoning_content`, which
    /// OpenRouter documents as an alias of `reasoning`. DeepSeek thinking mode
    /// requires it once tools are in the request and ignores it otherwise;
    /// Anthropic and OpenAI proper take no such field, so it stays off there.
    pub(crate) reasoning_passback: bool,
    /// Send OpenRouter's `reasoning_details` blocks back (signed, encrypted
    /// and summary reasoning). Only gateways that document the field get it:
    /// OpenAI proper rejects unknown message fields, and Anthropic refuses
    /// reasoning it did not sign.
    pub(crate) details_passback: bool,
    /// Send signed thinking blocks back (Anthropic). Within a tool-use turn
    /// the API needs them, and without them the model loses its reasoning
    /// after every tool call and plans again from scratch.
    pub(crate) signed_thinking: bool,
    /// OpenCode (Zen, Go): it asks every coding agent for a stable
    /// `x-opencode-session` per conversation and its own user agent, and
    /// refuses Go requests without the session.
    pub(crate) opencode: bool,
    /// Takes image input. When it doesn't, images go as their metadata
    /// (size, format, file), decided per request: the conversation keeps
    /// the images for a model that can see them.
    pub(crate) vision: bool,
    /// Anthropic through the Claude subscription login (see [`claude`]).
    claude: bool,
    /// Gemini through the Google subscription, run by agy (see [`agy`]).
    agy: bool,
    /// For agy models: where agy works, the tools it is offered, and the
    /// handler that runs its calls.
    pub agy_cwd: std::path::PathBuf,
    pub agy_tools: Vec<serde_json::Value>,
    pub agy_handler: Option<std::sync::Arc<dyn agy_mcp::ToolHandler>>,
    /// The agy session this model's turns share, kept across turns (one
    /// per chat, one per subagent). None: every call gets its own session.
    pub agy_lane: Option<String>,
    /// Persistent HOME for the lane's agy process. When set, agy's session DB
    /// survives shroom restarts and is resumed via `session/resume` so the
    /// prompt cache stays warm without replaying `<conversation_so_far>`.
    pub agy_home: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("spec", &self.spec)
            .field("agy", &self.agy)
            .field("claude", &self.claude)
            .finish_non_exhaustive()
    }
}

impl Origin {
    /// The triple for a genai adapter + model id, named like Pi's:
    /// provider opencode-go with api openai-responses differs from api
    /// openai-completions on the same gateway.
    fn for_adapter(adapter: AdapterKind, model: impl Into<String>) -> Self {
        let (provider, api): (String, &str) = match adapter {
            AdapterKind::Anthropic => ("anthropic".into(), "anthropic-messages"),
            AdapterKind::DeepSeek => ("deepseek".into(), "openai-completions"),
            AdapterKind::Gemini => ("google".into(), "google-generative-ai"),
            AdapterKind::Ollama => ("ollama".into(), "ollama"),
            AdapterKind::OpenAI => ("openai".into(), "openai-completions"),
            AdapterKind::OpenAIResp => ("openai".into(), "openai-responses"),
            // Adapters shroom does not name above are mostly
            // OpenAI-compatible; provenance only needs a stable slug.
            other => (other.to_string().to_lowercase(), "openai-completions"),
        };
        Self {
            provider,
            api: api.into(),
            model: model.into(),
        }
    }
}

impl Model {
    /// Any genai adapter; the id is whatever that provider calls the model.
    pub fn any(adapter: AdapterKind, id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            origin: Origin::for_adapter(adapter, id.clone()),
            spec: ModelSpec::from_iden(ModelIden::new(adapter, id)),
            price: None,
            cache_key: matches!(adapter, AdapterKind::OpenAI | AdapterKind::OpenAIResp),
            reasoning_passback: false,
            details_passback: false,
            signed_thinking: adapter == AdapterKind::Anthropic,
            opencode: false,
            vision: true,
            claude: false,
            agy: false,
            agy_cwd: std::path::PathBuf::new(),
            agy_tools: Vec::new(),
            agy_handler: None,
            agy_lane: None,
            agy_home: None,
        }
    }

    pub fn openai(id: impl Into<String>) -> Self {
        Self::any(AdapterKind::OpenAI, id)
    }

    /// Through the Claude subscription when logged in (or given a
    /// subscription token), else with `ANTHROPIC_API_KEY`.
    pub fn anthropic(id: impl Into<String>) -> Self {
        Self {
            claude: claude::active(),
            agy: false,
            agy_cwd: std::path::PathBuf::new(),
            agy_tools: Vec::new(),
            agy_handler: None,
            agy_lane: None,
            agy_home: None,
            ..Self::any(AdapterKind::Anthropic, id)
        }
    }

    pub fn gemini(id: impl Into<String>) -> Self {
        Self::any(AdapterKind::Gemini, id)
    }

    /// Gemini through the Google subscription: agy runs the model, shroom's
    /// js tool reaches it over MCP (see [`agy`]).
    pub fn agy(id: impl Into<String>) -> Self {
        let mut model = Self::any(AdapterKind::Gemini, id);
        model.agy = true;
        model.origin.provider = agy::PROVIDER.into();
        model.origin.api = "agy".into();
        model
    }

    /// Gemini through the Google subscription (agy), which calls its tools over MCP.
    pub fn is_agy(&self) -> bool {
        self.agy
    }

    /// The model name agy is asked to run (its id from the catalog).
    pub fn agy_model_id(&self) -> String {
        match &self.spec {
            ModelSpec::Iden(iden) => iden.model_name.to_string(),
            ModelSpec::Target(target) => target.model.model_name.to_string(),
            _ => String::new(),
        }
    }

    /// The agy lane (the session kept across turns, see [`agy::close`]),
    /// work directory, tools and handler (see [`agy`]). Lanes named
    /// `<lane>/...` close with `<lane>`.
    pub fn with_agy(
        mut self,
        lane: impl Into<String>,
        cwd: std::path::PathBuf,
        tools: Vec<serde_json::Value>,
        handler: std::sync::Arc<dyn agy_mcp::ToolHandler>,
    ) -> Self {
        self.agy_lane = Some(lane.into());
        self.agy_cwd = cwd;
        self.agy_tools = tools;
        self.agy_handler = Some(handler);
        self
    }

    /// Persistent HOME directory for this lane's agy session, enabling
    /// `session/resume` across shroom restarts and idle evictions.
    pub fn with_agy_home(mut self, home: std::path::PathBuf) -> Self {
        self.agy_home = Some(home);
        self
    }

    pub fn ollama(id: impl Into<String>) -> Self {
        Self::any(AdapterKind::Ollama, id)
    }

    pub fn deepseek(id: impl Into<String>) -> Self {
        Self {
            reasoning_passback: true,
            ..Self::any(AdapterKind::DeepSeek, id)
        }
    }

    /// A fully specified endpoint, auth and adapter.
    pub fn from_target(target: ServiceTarget) -> Self {
        let adapter = target.model.adapter_kind;
        let id = target.model.model_name.to_string();
        Self {
            spec: target.into(),
            // A custom endpoint is not OpenAI's own API: no cache key.
            cache_key: false,
            ..Self::any(adapter, id)
        }
    }

    /// OpenAI-compatible gateway at `base_url`, key read from `key_env`.
    pub fn compatible(
        base_url: impl Into<String>,
        key_env: impl Into<String>,
        id: impl Into<String>,
    ) -> Self {
        let target = ServiceTarget {
            endpoint: Endpoint::from_owned(base_url.into()),
            auth: AuthData::from_env(key_env.into()),
            model: ModelIden::new(AdapterKind::OpenAI, id.into()),
        };
        Self::from_target(target)
    }

    /// Whether this model is sent images (else their metadata).
    pub fn sees_images(&self) -> bool {
        self.vision
    }

    pub fn price(mut self, price: Price) -> Self {
        self.price = Some(price);
        self
    }

    fn cost(&self, usage: Usage) -> Cost {
        let Some(price) = self.price else {
            return Cost::default();
        };
        let per_mtok = |tokens: u64, usd: f64| tokens as f64 * usd / 1_000_000.0;
        // `input` counts every prompt token, cached and cache-written ones
        // included (genai normalizes all providers to that), so only the rest
        // is billed at the full input price.
        let fresh = usage
            .input
            .saturating_sub(usage.cache_read + usage.cache_write);
        let input = per_mtok(fresh, price.input)
            + per_mtok(usage.cache_read, price.cache_read)
            + per_mtok(usage.cache_write, price.cache_write);
        let output = per_mtok(usage.output, price.output);
        Cost {
            input,
            output,
            total: input + output,
        }
    }
}

// ---------------------------------------------------------------- client

#[derive(Clone)]
pub struct Client {
    inner: genai::Client,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

/// Install rustls' ring provider once, before any HTTPS client exists.
/// reqwest is built without a provider of its own (see Cargo.toml).
pub fn tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Err only if another provider is already installed: fine either way.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

impl Client {
    /// ponytail: panics only if TLS init fails, which is fatal anyway.
    pub fn new() -> Self {
        tls();
        Self {
            inner: genai::Client::new().expect("genai client init"),
        }
    }

    /// Streams one assistant turn. Errors arrive in-band as `Err`.
    pub fn stream(&self, model: &Model, ctx: &Context) -> EventStream {
        if model.agy {
            return agy::stream(model, ctx);
        }
        let client = self.inner.clone();
        let spec = model.spec.clone();
        let claude = match (&spec, model.claude) {
            (ModelSpec::Iden(iden), true) => Some(iden.clone()),
            _ => None,
        };
        let price = model.price;
        let signs = model.signed_thinking;
        let origin = model.origin.clone();
        let request = request(ctx, model);
        let mut options = ChatOptions::default()
            .with_capture_usage(true)
            .with_capture_content(true)
            .with_capture_tool_calls(true)
            .with_capture_reasoning_content(true);
        if let Some(effort) = ctx.effort {
            options = options.with_reasoning_effort(effort.genai());
        }
        if model.cache_key
            && let Some(key) = &ctx.cache_key
        {
            options = options.with_prompt_cache_key(key.clone());
        }
        if model.opencode {
            options = options.with_extra_headers(opencode_headers(ctx.cache_key.as_deref()));
        }
        // One sink, two jobs: the optional wire trace, and the reasoning
        // details genai's streaming adapter drops.
        let details: Details = std::sync::Arc::default();
        let tap = DetailTap {
            details: details.clone(),
            trace: Trace::from_env(),
        };
        options = options.with_raw_frame_sink_arc(std::sync::Arc::new(tap));

        Box::pin(async_stream::stream! {
            // The subscription token may need a refresh: fetched per call.
            let spec = match claude {
                Some(iden) => match claude::target(iden).await {
                    Ok(target) => ModelSpec::Target(target),
                    Err(err) => {
                        yield Err(Error::new(Kind::Auth, err));
                        return;
                    }
                },
                None => spec,
            };
            let response = match client.exec_chat_stream(spec, request, Some(&options)).await {
                Ok(response) => response,
                Err(err) => {
                    yield Err(Error::from_genai(&err));
                    return;
                }
            };
            let mut stream = Box::pin(response.stream);

            let mut accum = Accum {
                signs,
                origin: Some(origin.clone()),
                ..Accum::default()
            };
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => for event in accum.on(event) { yield Ok(event) },
                    Err(err) => {
                        yield Err(Error::from_genai(&err));
                        return;
                    }
                }
            }
            // The wire carried the provider's own reasoning blocks; keep them
            // so the next call can send them back (and the log keeps them).
            let tapped = std::mem::take(
                &mut *details
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            for data in tapped {
                append_detail(&mut accum.details, data);
            }
            for event in accum.finish(price) {
                yield Ok(event);
            }
        })
    }

    /// Drains [`Client::stream`] into the final assistant message.
    pub async fn complete(&self, model: &Model, ctx: &Context) -> Result<Message, Error> {
        let mut stream = self.stream(model, ctx);
        while let Some(event) = stream.next().await {
            if let Event::Done { message, .. } = event? {
                return Ok(message);
            }
        }
        Err(Error::new(
            Kind::Network,
            "stream ended without a done event",
        ))
    }
}

/// `SHROOM_TRACE=<file>`: append every raw provider frame as JSON lines, so a
/// garbled answer can be pinned on the wire (provider) or on us.
struct Trace(std::sync::Mutex<std::fs::File>);

impl Trace {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os("SHROOM_TRACE")?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()?;
        Some(Self(std::sync::Mutex::new(file)))
    }

    fn write(&self, line: serde_json::Value) {
        use std::io::Write;
        if let Ok(mut file) = self.0.lock() {
            let _ = writeln!(file, "{line}");
        }
    }
}

impl genai::chat::ChatFrameSink for Trace {
    fn on_frame(&self, ctx: &genai::chat::FrameCtx, frame: genai::chat::RawFrameRef<'_>) {
        self.write(serde_json::json!({
            "pid": std::process::id(),
            "stream": ctx.stream_id,
            "i": frame.index,
            "us": frame.elapsed_us,
            "data": frame.data,
        }));
    }

    fn on_error(&self, ctx: &genai::chat::FrameCtx, err: &genai::Error) {
        self.write(serde_json::json!({
            "pid": std::process::id(),
            "stream": ctx.stream_id,
            "error": err.to_string(),
        }));
    }
}

/// Captures OpenRouter `reasoning_details` off the wire.
///
/// genai's streaming adapter keeps the plaintext `reasoning` but drops
/// `reasoning_details`, and only the non-streaming path keeps them. A streamed
/// turn loses the provider's signed/encrypted reasoning with them, so the model
/// plans again after every tool call. The frames carry them; this reads them
/// and merges each fragment the way pi does (same index appends).
type Details = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

struct DetailTap {
    details: Details,
    trace: Option<Trace>,
}

impl genai::chat::ChatFrameSink for DetailTap {
    fn on_frame(&self, ctx: &genai::chat::FrameCtx, frame: genai::chat::RawFrameRef<'_>) {
        // Parse first: forwarding moves the frame.
        if let Ok(json) = serde_json::from_str::<Value>(frame.data) {
            for at in [
                "/choices/0/delta/reasoning_details",
                "/choices/0/message/reasoning_details",
            ] {
                let Some(list) = json.pointer(at).and_then(Value::as_array) else {
                    continue;
                };
                if list.is_empty() {
                    continue;
                }
                let mut details = self
                    .details
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for detail in list.iter().filter(|detail| detail.is_object()) {
                    append_detail(&mut details, detail.clone());
                }
            }
        }
        if let Some(trace) = &self.trace {
            trace.on_frame(ctx, frame);
        }
    }

    fn on_error(&self, ctx: &genai::chat::FrameCtx, err: &genai::Error) {
        if let Some(trace) = &self.trace {
            trace.on_error(ctx, err);
        }
    }
}

/// Pi's transformMessages: an assistant turn keeps its thinking blocks
/// (signed, encrypted, plaintext) only when it came from this exact model
/// -- same provider, same api flavor, same model id. Foreign thinking is
/// dropped (it can neither be converted nor replayed; the signing gateway
/// refuses it under another model), while text and tool calls carry over.
/// Stored history is untouched: switch back and the thinking resumes.
fn transform_messages(messages: &[Message], model: &Model) -> Vec<Message> {
    messages
        .iter()
        .map(|msg| {
            if msg.role != Role::Assistant || msg.origin.as_ref() == Some(&model.origin) {
                return msg.clone();
            }
            let mut msg = msg.clone();
            msg.content.retain(|c| {
                !matches!(
                    c,
                    Content::Thinking { .. } | Content::ReasoningDetail { .. }
                )
            });
            // Like pi: a foreign provider must not see another's
            // tool-call thought signatures (encrypted reasoning blobs are
            // private to the provider that signed them). The calls
            // themselves stay; only the signatures go.
            for content in &mut msg.content {
                if let Content::ToolCall {
                    thought_signatures, ..
                } = content
                {
                    thought_signatures.clear();
                }
            }
            msg
        })
        .collect()
}

fn request(ctx: &Context, model: &Model) -> ChatRequest {
    let mut messages = Vec::new();
    // Images seen so far, for their [Image #N] labels.
    let mut images = 0;
    // Two prompt-cache breakpoints, for providers that need them marked
    // (Anthropic; OpenAI's newest models): the system prompt, which never
    // changes, and the last message, which caches the whole conversation so
    // the next call (the same messages plus a few) reads it back. Providers
    // that cache on their own (DeepSeek, Gemini, older OpenAI) ignore them.
    let mark = || genai::chat::MessageOptions::from(genai::chat::CacheControl::Ephemeral);
    // Subscription tokens are only served to Claude Code: its identity first.
    if model.claude {
        messages.push(ChatMessage::system(MessageContent::from_text(
            claude::IDENTITY,
        )));
    }
    if let Some(system) = &ctx.system {
        messages.push(
            ChatMessage::system(MessageContent::from_text(system.as_str())).with_options(mark()),
        );
    }
    let transformed = transform_messages(&ctx.messages, model);
    for message in &transformed {
        if message.role == Role::Assistant && message.content.is_empty() {
            continue;
        }
        let converted = match message.role {
            Role::User
                if message
                    .content
                    .iter()
                    .any(|c| matches!(c, Content::Image(_))) =>
            {
                ChatMessage::user(MessageContent::from_parts(user_parts(
                    message,
                    &mut images,
                    model.vision,
                )))
            }
            Role::User => ChatMessage::user(MessageContent::from_text(message.text())),
            Role::Tool => {
                ChatMessage::tool(MessageContent::from_tool_responses(vec![ToolResponse {
                    call_id: message.tool_call_id.clone().unwrap_or_default(),
                    fn_name: None,
                    content: message.text(),
                }]))
            }
            Role::Assistant => ChatMessage::assistant(MessageContent::from_parts(
                message
                    .content
                    .iter()
                    .flat_map(|content| content_parts(content, model))
                    .collect::<Vec<_>>(),
            )),
        };
        messages.push(converted);
    }
    if !ctx.messages.is_empty()
        && let Some(last) = messages.pop()
    {
        messages.push(last.with_options(mark()));
    }

    if std::env::var_os("SHROOM_AI_DEBUG").is_some() {
        eprintln!(
            "[shroom-ai] request messages: {}",
            serde_json::to_string(&messages).unwrap_or_default()
        );
    }
    let mut request = ChatRequest::new(messages);
    for tool in &ctx.tools {
        let mut converted =
            genai::chat::Tool::new(genai::chat::ToolName::Custom(tool.name.clone()));
        converted.description = Some(tool.description.clone());
        converted.schema = Some(tool.parameters.clone());
        request = request.append_tool(converted);
    }
    request
}

/// A user message with images: its text, then each image as its
/// `[Image #N] …` label followed by the image itself (or, for a model that
/// can't see, its metadata). `count` numbers images across the whole
/// conversation, so labels never change between requests. An image whose
/// file is gone is sent as its placeholder text.
fn user_parts(message: &Message, count: &mut usize, vision: bool) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    for content in &message.content {
        match content {
            Content::Text { text } if !text.is_empty() => {
                parts.push(ContentPart::Text(text.clone()))
            }
            Content::Image(image) if !vision => {
                *count += 1;
                parts.push(ContentPart::Text(image.metadata(*count)));
            }
            Content::Image(image) => {
                *count += 1;
                match image.base64() {
                    Ok(data) => {
                        parts.push(ContentPart::Text(image.label(*count)));
                        parts.push(ContentPart::Binary(genai::chat::Binary::from_base64(
                            image.mime.clone(),
                            data,
                            Some(image.name.clone()),
                        )));
                    }
                    Err(_) => parts.push(ContentPart::Text(
                        image.placeholder(*count, "its file is gone"),
                    )),
                }
            }
            _ => {}
        }
    }
    parts
}

fn content_parts(content: &Content, model: &Model) -> Vec<ContentPart> {
    match content {
        // Images only ride in user messages (see user_parts).
        Content::Image(image) => vec![ContentPart::Text(image.label(0))],
        Content::Text { text } => vec![ContentPart::Text(text.clone())],
        // genai pairs reasoning and signature by position into one
        // `thinking` block, ahead of the text and tool calls.
        Content::Thinking {
            text,
            signature: Some(signature),
        } if model.signed_thinking => vec![
            ContentPart::ReasoningContent(text.clone()),
            ContentPart::ThoughtSignature(signature.clone()),
        ],
        // Unsigned reasoning is never sent to Anthropic: it would be refused.
        Content::Thinking { .. } if model.signed_thinking => Vec::new(),
        // genai hoists this into the assistant's `reasoning_content` field.
        Content::Thinking { text, .. } if model.reasoning_passback => {
            vec![ContentPart::ReasoningContent(text.clone())]
        }
        Content::Thinking { .. } => Vec::new(),
        // OpenRouter's blocks go back only to a gateway that documents the
        // field; OpenAI proper rejects unknown message fields, and Anthropic
        // refuses reasoning it did not sign.
        Content::ReasoningDetail { data } if model.details_passback => {
            vec![ContentPart::Custom(genai::chat::CustomPart {
                data: data.clone(),
                model_iden: None,
            })]
        }
        Content::ReasoningDetail { .. } => Vec::new(),
        Content::ToolCall {
            id,
            name,
            arguments,
            thought_signatures,
        } => vec![ContentPart::ToolCall(ToolCall {
            call_id: id.clone(),
            fn_name: name.clone(),
            fn_arguments: arguments.clone(),
            // Same-origin signatures ride along (transform_messages
            // already stripped foreign ones); genai turns them back into
            // the provider's own replay form.
            thought_signatures: (!thought_signatures.is_empty())
                .then(|| thought_signatures.clone()),
        })],
    }
}

/// What OpenCode asks of a coding agent: who it is, and which conversation
/// a request belongs to (for routing and prompt caching). Without a cache
/// key the session is this process.
fn opencode_headers(cache_key: Option<&str>) -> genai::Headers {
    static PROCESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let session = match cache_key {
        Some(key) => key.to_string(),
        None => PROCESS
            .get_or_init(|| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                format!("shroom-{}-{now}", std::process::id())
            })
            .clone(),
    };
    genai::Headers::from(vec![
        ("x-opencode-session".to_string(), session),
        (
            "user-agent".to_string(),
            concat!("shroom/", env!("CARGO_PKG_VERSION")).to_string(),
        ),
    ])
}

// ---------------------------------------------------------------- accumulation

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
    /// Thought signatures seen for this call, in arrival order.
    thought_signatures: Vec<String>,
}

#[derive(Default)]
struct Accum {
    text: String,
    text_open: bool,
    thinking: String,
    thinking_open: bool,
    /// The model's thinking blocks are signed (Anthropic): keep each one
    /// with its signature, as the stream's end reports them.
    signs: bool,
    /// Signed blocks in order: (reasoning, signature).
    signed: Vec<(String, String)>,
    /// OpenRouter reasoning_details: verbatim provider blocks that must
    /// go back unchanged to keep continuity across tool rounds.
    details: Vec<Value>,
    calls: Vec<Call>,
    usage: Usage,
    stop: StopReason,
    /// Stamped onto the finished message (see Origin).
    origin: Option<Origin>,
}
fn append_detail(details: &mut Vec<Value>, detail: Value) {
    // Pi's appendOpenAIReasoningDetail: merge same-index text/summary
    let same_index = |a: &Value, b: &Value| {
        let a_idx = a.get("index").and_then(|v| v.as_i64());
        let b_idx = b.get("index").and_then(|v| v.as_i64());
        a_idx.is_none() || b_idx.is_none() || a_idx == b_idx
    };
    if let Some(last) = details.last_mut() {
        let last_type = last.get("type").and_then(|v| v.as_str());
        let new_type = detail.get("type").and_then(|v| v.as_str());
        if same_index(last, &detail) {
            if last_type == Some("reasoning.text") && new_type == Some("reasoning.text") {
                if let Some(new_text) = detail.get("text").and_then(|v| v.as_str()) {
                    let merged = match last.get("text").and_then(|v| v.as_str()) {
                        Some(s) => format!("{}{}", s, new_text),
                        None => new_text.to_string(),
                    };
                    last["text"] = Value::String(merged);
                }
                if last.get("signature").is_none() {
                    if let Some(sig) = detail.get("signature").cloned() {
                        last["signature"] = sig;
                    }
                }
                for key in ["id", "format", "index"] {
                    if last.get(key).is_none() {
                        if let Some(v) = detail.get(key).cloned() {
                            last[key] = v;
                        }
                    }
                }
                return;
            }
            if last_type == Some("reasoning.summary") && new_type == Some("reasoning.summary") {
                if let Some(new_sum) = detail.get("summary").and_then(|v| v.as_str()) {
                    let merged = match last.get("summary").and_then(|v| v.as_str()) {
                        Some(s) => format!("{}{}", s, new_sum),
                        None => new_sum.to_string(),
                    };
                    last["summary"] = Value::String(merged);
                }
                for key in ["id", "format", "index"] {
                    if last.get(key).is_none() {
                        if let Some(v) = detail.get(key).cloned() {
                            last[key] = v;
                        }
                    }
                }
                return;
            }
        }
    }
    details.push(detail);
}

impl Accum {
    fn on(&mut self, event: ChatStreamEvent) -> Vec<Event> {
        match event {
            ChatStreamEvent::Start => vec![Event::Start],
            ChatStreamEvent::Chunk(chunk) => {
                let mut events = Vec::new();
                if !self.text_open {
                    self.text_open = true;
                    events.push(Event::TextStart { index: 0 });
                }
                self.text.push_str(&chunk.content);
                events.push(Event::TextDelta {
                    index: 0,
                    delta: chunk.content,
                });
                events
            }
            ChatStreamEvent::ReasoningChunk(chunk) => {
                let mut events = Vec::new();
                if !self.thinking_open {
                    self.thinking_open = true;
                    events.push(Event::ThinkingStart { index: 1 });
                }
                self.thinking.push_str(&chunk.content);
                events.push(Event::ThinkingDelta {
                    index: 1,
                    delta: chunk.content,
                });
                events
            }
            ChatStreamEvent::ToolCallChunk(chunk) => {
                let call = chunk.tool_call;
                // Providers differ: OpenAI streams fragments, DeepSeek streams the
                // arguments so far. Treat a full-prefix payload as a replacement
                // and anything else as an append.
                let raw = match call.fn_arguments {
                    Value::String(text) => text,
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                let mut events = Vec::new();
                let position = match self
                    .calls
                    .iter()
                    .position(|existing| existing.id == call.call_id)
                {
                    Some(position) => position,
                    None => {
                        self.calls.push(Call {
                            id: call.call_id.clone(),
                            name: call.fn_name.clone(),
                            args: String::new(),
                            thought_signatures: Vec::new(),
                        });
                        events.push(Event::ToolCallStart {
                            index: 2 + self.calls.len() - 1,
                        });
                        self.calls.len() - 1
                    }
                };
                let existing = &mut self.calls[position];
                if !call.fn_name.is_empty() {
                    existing.name = call.fn_name;
                }
                // Some providers ride a tool call's thought signature on
                // the chunk itself; keep it for same-model replay.
                if let Some(signatures) = call.thought_signatures {
                    for signature in signatures {
                        if !existing.thought_signatures.contains(&signature) {
                            existing.thought_signatures.push(signature);
                        }
                    }
                }
                // The delta is only the new tail, whichever way the provider sends it.
                let delta = if raw.starts_with(existing.args.as_str()) {
                    let tail = raw[existing.args.len()..].to_string();
                    existing.args = raw;
                    tail
                } else {
                    existing.args.push_str(&raw);
                    raw
                };
                if !delta.is_empty() {
                    events.push(Event::ToolCallDelta {
                        index: 2 + position,
                        delta,
                    });
                }
                events
            }
            ChatStreamEvent::End(end) => {
                if let Some(captured) = &end.captured_content {
                    if self.signs {
                        // Each block: its signature, then its reasoning if any.
                        for part in captured.parts() {
                            match part {
                                ContentPart::ThoughtSignature(signature) => {
                                    self.signed.push((String::new(), signature.clone()));
                                }
                                ContentPart::ReasoningContent(text) => {
                                    if let Some(last) = self.signed.last_mut() {
                                        last.0.push_str(text);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    // OpenRouter reasoning_details: keep verbatim for passback,
                    // merging same-index text/summary like pi does (appendOpenAIReasoningDetail).
                    for part in captured.parts() {
                        if let ContentPart::Custom(custom) = part
                            && custom.typ().is_some_and(|t| t.starts_with("reasoning."))
                        {
                            append_detail(&mut self.details, custom.data.clone());
                        }
                    }
                    // genai mirrors captured thought signatures (a Responses
                    // turn's encrypted reasoning) onto the first tool call;
                    // keep them with that call so the next request can carry
                    // them back to the same provider, as pi does.
                    for part in captured.parts() {
                        if let ContentPart::ToolCall(tool_call) = part
                            && let Some(signatures) = &tool_call.thought_signatures
                        {
                            let position = self
                                .calls
                                .iter()
                                .position(|existing| existing.id == tool_call.call_id)
                                .or(if self.calls.len() == 1 { Some(0) } else { None });
                            if let Some(position) = position {
                                let existing = &mut self.calls[position];
                                for signature in signatures {
                                    if !existing.thought_signatures.contains(signature) {
                                        existing.thought_signatures.push(signature.clone());
                                    }
                                }
                            }
                        }
                    }
                }
                self.usage = usage(end.captured_usage);
                if let Some(reason) = end.captured_stop_reason {
                    self.stop = stop(reason);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, price: Option<Price>) -> Vec<Event> {
        let mut events = Vec::new();
        let mut content = Vec::new();

        if self.text_open {
            events.push(Event::TextEnd {
                index: 0,
                text: self.text.clone(),
            });
        }
        if !self.text.is_empty() {
            content.push(Content::Text {
                text: std::mem::take(&mut self.text),
            });
        }
        if self.thinking_open {
            events.push(Event::ThinkingEnd {
                index: 1,
                text: self.thinking.clone(),
            });
        }
        if !self.signed.is_empty() {
            // The blocks exactly as the provider signed them, in order: it
            // refuses any that were merged, reordered or edited.
            for (text, signature) in std::mem::take(&mut self.signed) {
                content.push(Content::Thinking {
                    text,
                    signature: Some(signature),
                });
            }
        } else if !self.thinking.is_empty() {
            content.push(Content::Thinking {
                text: std::mem::take(&mut self.thinking),
                signature: None,
            });
        }
        for data in std::mem::take(&mut self.details) {
            content.push(Content::ReasoningDetail { data });
        }
        for (position, call) in std::mem::take(&mut self.calls).into_iter().enumerate() {
            let arguments: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
            events.push(Event::ToolCallEnd {
                index: 2 + position,
                call: (call.id.clone(), call.name.clone(), arguments),
            });
            content.push(Content::ToolCall {
                id: call.id,
                name: call.name,
                arguments: serde_json::from_str(&call.args).unwrap_or(Value::Null),
                thought_signatures: call.thought_signatures,
            });
        }

        let cost = Model {
            spec: ModelSpec::from_name(""),
            origin: Origin::default(),
            price,
            reasoning_passback: false,
            details_passback: false,
            signed_thinking: false,
            opencode: false,
            vision: true,
            cache_key: false,
            claude: false,
            agy: false,
            agy_cwd: std::path::PathBuf::new(),
            agy_tools: Vec::new(),
            agy_handler: None,
            agy_lane: None,
            agy_home: None,
        }
        .cost(self.usage);
        events.push(Event::Done {
            message: Message {
                role: Role::Assistant,
                content,
                tool_call_id: None,
                origin: self.origin.clone(),
            },
            stop: self.stop,
            usage: self.usage,
            cost,
        });
        events
    }
}

fn usage(usage: Option<genai::chat::Usage>) -> Usage {
    let Some(usage) = usage else {
        return Usage::default();
    };
    let to_u64 = |value: Option<i32>| value.unwrap_or(0).max(0) as u64;
    Usage {
        input: to_u64(usage.prompt_tokens),
        output: to_u64(usage.completion_tokens),
        cache_read: to_u64(
            usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens),
        ),
        cache_write: to_u64(
            usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cache_creation_tokens),
        ),
    }
}

fn stop(reason: genai::chat::StopReason) -> StopReason {
    use genai::chat::StopReason as Genai;
    match reason {
        Genai::Completed(_) => StopReason::EndTurn,
        Genai::MaxTokens(_) => StopReason::MaxTokens,
        Genai::ToolCall(_) => StopReason::ToolUse,
        _ => StopReason::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xhigh_is_its_own_level_distinct_from_max() {
        assert_eq!(Effort::parse("xhigh"), Some(Effort::XHigh));
        assert_eq!(Effort::parse("max"), Some(Effort::Max));
        assert_eq!(Effort::XHigh.label(), "xhigh");
        // The OpenAI adapter puts the keyword on the wire (reasoning_effort).
        assert_eq!(Effort::XHigh.genai().as_keyword(), Some("xhigh"));
        assert_eq!(Effort::Max.genai().as_keyword(), Some("max"));
    }

    #[test]
    fn images_go_out_labelled_and_numbered_across_the_conversation() {
        let dir = std::env::temp_dir().join(format!("shroom-req-img-{}", std::process::id()));
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(4, 3))
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        let shot = crate::image::prepare(&png, "shot.png", &dir).unwrap();
        let mut gone = shot.clone();
        gone.path = dir.join("missing.png");
        gone.data = None;
        let ctx = Context {
            messages: vec![
                crate::image::user_message("first", vec![shot.clone()]),
                Message::assistant(vec![Content::Text { text: "ok".into() }]),
                crate::image::user_message("second", vec![shot, gone]),
            ],
            ..Context::default()
        };
        let built = request(&ctx, &Model::openai("m"));
        let parts = |at: usize| built.messages[at].content.parts().to_vec();
        let first = parts(0);
        assert!(matches!(&first[1], ContentPart::Text(t) if t == "[Image #1] shot.png · 4×3"));
        assert!(matches!(&first[2], ContentPart::Binary(b) if b.content_type == "image/png"));
        let second = parts(2);
        assert!(
            matches!(&second[1], ContentPart::Text(t) if t.starts_with("[Image #2]")),
            "numbering continues"
        );
        assert!(
            matches!(&second[3], ContentPart::Text(t) if t.contains("[Image #3]") && t.contains("gone")),
            "a missing file becomes a placeholder"
        );
        let again = request(&ctx, &Model::openai("m"));
        assert_eq!(
            serde_json::to_string(&again.messages).unwrap(),
            serde_json::to_string(&built.messages).unwrap(),
            "identical bytes every request: cache-safe"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_model_that_cannot_see_gets_metadata_every_time_the_same() {
        let dir = std::env::temp_dir().join(format!("shroom-req-blind-{}", std::process::id()));
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(4, 3))
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        let shot = crate::image::prepare_kept(&png, "clipboard", &dir).unwrap();
        let ctx = Context {
            messages: vec![crate::image::user_message("what is it?", vec![shot])],
            ..Context::default()
        };
        let blind = Model {
            vision: false,
            ..Model::openai("text-only")
        };
        assert!(!blind.sees_images());
        let built = request(&ctx, &blind);
        let parts = built.messages[0].content.parts().to_vec();
        assert!(
            parts
                .iter()
                .all(|part| !matches!(part, ContentPart::Binary(_))),
            "no image bytes"
        );
        let text = built.messages[0].content.joined_texts().unwrap_or_default();
        assert!(text.contains("[Image #1] clipboard · 4×3"), "{text}");
        assert!(
            text.contains("image/png") && text.contains("saved as "),
            "{text}"
        );
        assert!(text.contains("can't see images"), "{text}");
        assert_eq!(
            serde_json::to_string(&request(&ctx, &blind).messages).unwrap(),
            serde_json::to_string(&built.messages).unwrap(),
            "cache-safe"
        );
        let seeing = request(&ctx, &Model::openai("m"));
        assert!(
            seeing.messages[0]
                .content
                .parts()
                .iter()
                .any(|p| matches!(p, ContentPart::Binary(_))),
            "the stored conversation keeps the image"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cached_tokens_are_billed_once_at_the_cache_price() {
        let model = Model::deepseek("deepseek-flash").price(Price {
            input: 0.15,
            output: 0.6,
            cache_read: 0.003,
            cache_write: 0.0,
        });
        // A real DeepSeek call: 930 prompt tokens, 384 of them cache hits.
        let cost = model.cost(Usage {
            input: 930,
            output: 141,
            cache_read: 384,
            cache_write: 0,
        });
        let expected_input = (546.0 * 0.15 + 384.0 * 0.003) / 1e6;
        assert!((cost.input - expected_input).abs() < 1e-12, "{cost:?}");
        assert!((cost.output - 141.0 * 0.6 / 1e6).abs() < 1e-12);
    }

    #[test]
    fn cache_breakpoints_mark_the_system_prompt_and_the_last_message() {
        let marked = |message: &ChatMessage| {
            message
                .options
                .as_ref()
                .and_then(|options| options.cache_control.as_ref())
                .is_some()
        };
        let mut ctx = Context::new().system("sys");
        ctx.messages = vec![
            Message::user("a"),
            Message::assistant(vec![Content::Text { text: "b".into() }]),
            Message::user("c"),
        ];
        let built = request(&ctx, &Model::openai("m"));
        let flags: Vec<bool> = built.messages.iter().map(marked).collect();
        assert_eq!(
            flags,
            [true, false, false, true],
            "system + last only (Anthropic allows 4)"
        );
        // The Claude subscription: Claude Code's identity leads the system prompt.
        let claude = Model {
            claude: true,
            ..Model::any(AdapterKind::Anthropic, "m")
        };
        let built = request(&ctx, &claude);
        assert_eq!(
            built.messages[0].content.joined_texts().as_deref(),
            Some(claude::IDENTITY)
        );
        assert_eq!(
            built.messages[1].content.joined_texts().as_deref(),
            Some("sys")
        );
        let empty = request(&Context::new().system("sys"), &Model::openai("m"));
        assert_eq!(empty.messages.len(), 1);
    }

    #[test]
    fn errors_are_classified() {
        let body = |status: u16, msg: &str| {
            format!(
                "Web stream error.\nCause: HTTP error.\nStatus: {status} X\nBody: {{\"error\":{{\"message\":\"{msg}\"}}}}"
            )
        };
        let kind = |status, msg: &str| classify(Some(status), &body(status, msg)).kind;
        assert_eq!(kind(429, "Rate limit reached"), Kind::RateLimit);
        assert_eq!(kind(429, "You exceeded your current quota"), Kind::Billing);
        assert_eq!(kind(529, "overloaded"), Kind::Overloaded);
        assert_eq!(kind(401, "bad key"), Kind::Auth);
        // OpenCode Go region-blocks some models with a 403: that is not a
        // key failure, so it must not read as "enter a new key".
        assert_eq!(
            kind(403, "This model is not available in your country"),
            Kind::Request
        );
        assert_eq!(kind(403, "forbidden"), Kind::Auth);
        assert_eq!(kind(400, "maximum context length"), Kind::Overflow);
        assert_eq!(
            kind(400, "prompt is too long: 210000 tokens > 200000 maximum"),
            Kind::Overflow
        );
        assert_eq!(kind(413, "payload too large"), Kind::Overflow);
        assert_eq!(kind(400, "unknown parameter"), Kind::Request);
        assert_eq!(
            classify(None, "error sending request: connection reset").kind,
            Kind::Network
        );
        assert_eq!(
            classify(Some(400), &body(400, "too long")).message,
            "too long",
            "provider's own message"
        );
    }
    use genai::chat::{StreamChunk, StreamEnd, ToolChunk};

    #[test]
    fn streamed_reasoning_details_are_captured_and_merged_like_pi() {
        use genai::chat::{ChatFrameSink, FrameCtx, RawFrameRef};
        let details: Details = std::sync::Arc::default();
        let tap = DetailTap {
            details: details.clone(),
            trace: None,
        };
        let ctx = FrameCtx {
            stream_id: 1,
            model_iden: genai::ModelIden::new(AdapterKind::OpenAI, "m"),
        };
        fn frame<'a>(index: u32, data: &'a str) -> RawFrameRef<'a> {
            RawFrameRef {
                index,
                event: None,
                data,
                elapsed_us: 0,
            }
        }
        // OpenRouter streams one reasoning block over several frames: the
        // same index appends, a new index starts a new block.
        tap.on_frame(
            &ctx,
            frame(0, r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","index":0,"text":"Read the ","signature":"sig-1"}]}}]}"#),
        );
        tap.on_frame(
            &ctx,
            frame(1, r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","index":0,"text":"file first.","format":"anthropic-claude-v1"}]}}]}"#),
        );
        tap.on_frame(
            &ctx,
            frame(2, r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","index":1,"data":"opaque-bytes"}]}}]}"#),
        );
        let got = details.lock().unwrap().clone();
        assert_eq!(got.len(), 2, "one block per index: {got:?}");
        assert_eq!(got[0]["type"], serde_json::json!("reasoning.text"));
        assert_eq!(got[0]["text"], serde_json::json!("Read the file first."));
        assert_eq!(got[0]["signature"], serde_json::json!("sig-1"));
        assert_eq!(
            got[0]["format"],
            serde_json::json!("anthropic-claude-v1"),
            "a later frame fills the missing field"
        );
        assert_eq!(got[1]["type"], serde_json::json!("reasoning.encrypted"));
        assert_eq!(got[1]["data"], serde_json::json!("opaque-bytes"));

        // And they go back to the provider as the assistant's details.
        let model = Model {
            reasoning_passback: true,
            details_passback: true,
            ..Model::openai("m")
        };
        let parts = content_parts(
            &Content::ReasoningDetail {
                data: got[0].clone(),
            },
            &model,
        );
        assert!(
            matches!(&parts[0], ContentPart::Custom(custom) if custom.typ() == Some("reasoning.text")),
            "{parts:?}"
        );
    }

    #[test]
    fn reasoning_goes_back_only_when_asked() {
        let ctx = Context {
            messages: vec![
                Message::assistant(vec![
                    Content::Thinking {
                        text: "plan".into(),
                        signature: None,
                    },
                    Content::Text {
                        text: "answer".into(),
                    },
                ])
                .with_origin(Model::openai("m").origin.clone()),
            ],
            ..Context::default()
        };
        let reasoning = |passback| {
            let model = Model {
                reasoning_passback: passback,
                details_passback: passback,
                ..Model::openai("m")
            };
            request(&ctx, &model).messages[0]
                .content
                .parts()
                .iter()
                .any(|part| matches!(part, ContentPart::ReasoningContent(text) if text == "plan"))
        };
        assert!(reasoning(true), "deepseek gets its reasoning back");
        assert!(
            !reasoning(false),
            "other providers never see unsigned reasoning"
        );
    }

    #[test]
    fn transform_drops_foreign_thinking_but_keeps_text_and_calls() {
        let anthropic = Model::any(AdapterKind::Anthropic, "claude-haiku-5-5");
        let foreign = Message::assistant(vec![
            Content::Thinking {
                text: "secret plan".into(),
                signature: Some("sig".into()),
            },
            Content::Text {
                text: "answer".into(),
            },
            Content::ToolCall {
                id: "t1".into(),
                name: "js".into(),
                arguments: serde_json::json!({}),
                thought_signatures: Vec::new(),
            },
        ])
        .with_origin(Model::openai("m").origin.clone());
        let ctx = Context {
            messages: vec![foreign],
            ..Context::default()
        };
        let built = request(&ctx, &anthropic);
        let parts = built.messages[0].content.parts();
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text(t) if t == "answer")),
            "text carries over: {parts:?}"
        );
        assert!(
            parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))),
            "tool calls carry over: {parts:?}"
        );
        assert!(
            !parts.iter().any(|p| matches!(
                p,
                ContentPart::ReasoningContent(_) | ContentPart::ThoughtSignature(_)
            )),
            "foreign thinking never replays: {parts:?}"
        );
        // A turn that was only foreign thinking disappears entirely.
        let only = Message::assistant(vec![Content::Thinking {
            text: "x".into(),
            signature: None,
        }])
        .with_origin(Model::openai("m").origin.clone());
        let ctx = Context {
            messages: vec![only],
            ..Context::default()
        };
        assert!(request(&ctx, &anthropic).messages.is_empty());
    }

    #[test]
    fn details_go_back_only_to_a_gateway_that_takes_them() {
        let detail = Content::ReasoningDetail {
            data: serde_json::json!({
                "type": "reasoning.encrypted",
                "data": "opaque-bytes",
                "index": 1
            }),
        };
        let parts = |details: bool| {
            let model = Model {
                details_passback: details,
                ..Model::openai("m")
            };
            content_parts(&detail, &model)
        };
        assert!(
            matches!(&parts(true)[0], ContentPart::Custom(custom) if custom.typ() == Some("reasoning.encrypted")),
            "the gateway gets the block back verbatim"
        );
        assert!(
            parts(false).is_empty(),
            "OpenAI and Anthropic must not receive it"
        );
    }

    #[test]
    fn cumulative_tool_call_chunks_merge_into_one_call() {
        let mut accum = Accum::default();
        let mut events = Vec::new();
        for args in ["", "{\"path", "{\"path\": \".\"}"] {
            events.extend(accum.on(ChatStreamEvent::ToolCallChunk(ToolChunk {
                tool_call: ToolCall {
                    call_id: "call_1".into(),
                    fn_name: "list_dir".into(),
                    fn_arguments: Value::String(args.into()),
                    thought_signatures: None,
                },
            })));
        }
        events.extend(accum.finish(None));

        let message = events
            .iter()
            .find_map(|event| match event {
                Event::Done { message, .. } => Some(message),
                _ => None,
            })
            .expect("done event");
        let calls: Vec<_> = message.tool_calls().collect();
        assert_eq!(calls.len(), 1, "one tool result per call id");
        assert_eq!(calls[0].2, &serde_json::json!({ "path": "." }));
        let count = |f: fn(&Event) -> bool| events.iter().filter(|e| f(e)).count();
        assert_eq!(
            count(|e| matches!(e, Event::ToolCallStart { .. })),
            1,
            "one start per call"
        );
        assert_eq!(
            count(|e| matches!(e, Event::ToolCallEnd { .. })),
            1,
            "one end per call"
        );
        let deltas: String = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolCallDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, "{\"path\": \".\"}", "deltas are only new tails");
    }

    #[test]
    fn classify_reads_provider_codes_before_status() {
        // The provider's own code wins over the HTTP status: a 429 the
        // provider calls a billing failure is billing, not rate limiting.
        let billing = classify(
            Some(429),
            r#"{"error":{"code":"insufficient_quota","message":"out of credit"}}"#,
        );
        assert!(matches!(billing.kind, Kind::Billing));
        assert_eq!(billing.code.as_deref(), Some("insufficient_quota"));
        assert!(!billing.retryable());

        let missing = classify(
            Some(404),
            r#"{"error":{"code":"model_not_found","message":"no such model"}}"#,
        );
        assert!(matches!(missing.kind, Kind::NotFound));
        assert_eq!(missing.code.as_deref(), Some("model_not_found"));
        assert!(!missing.retryable());

        let refused = classify(
            Some(400),
            r#"{"error":{"code":"content_policy_violation","message":"blocked"}}"#,
        );
        assert!(matches!(refused.kind, Kind::Refused));
        assert_eq!(refused.code.as_deref(), Some("content_policy_violation"));
        assert!(!refused.retryable());

        let overflow = classify(
            Some(400),
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#,
        );
        assert!(matches!(overflow.kind, Kind::Overflow));
        assert_eq!(overflow.code.as_deref(), Some("context_length_exceeded"));

        let auth = classify(
            Some(401),
            r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#,
        );
        assert!(matches!(auth.kind, Kind::Auth));
        assert_eq!(auth.code.as_deref(), Some("invalid_api_key"));

        let limited = classify(
            Some(429),
            r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
        );
        assert!(matches!(limited.kind, Kind::RateLimit));
        assert_eq!(limited.code.as_deref(), Some("rate_limit_exceeded"));
        assert!(limited.retryable());
    }

    /// The per-provider replay contract, one fixed conversation against
    /// every target flavor: signed thinking, a gateway reasoning detail,
    /// plain text and a signed tool call, stamped with the origin they
    /// came from. Same-origin turns replay verbatim (each flavor through
    /// its own channel); foreign turns lose the thinking, the detail and
    /// the tool-call signature, and keep the text and the call.
    #[test]
    fn conformance_matrix() {
        let turn = |origin: Origin| {
            Message::assistant(vec![
                Content::Thinking {
                    text: "plan".into(),
                    signature: Some("sig1".into()),
                },
                Content::ReasoningDetail {
                    data: serde_json::json!({
                        "type": "reasoning.encrypted",
                        "data": "opaque",
                        "index": 1
                    }),
                },
                Content::Text { text: "hi".into() },
                Content::ToolCall {
                    id: "call_1".into(),
                    name: "js".into(),
                    arguments: serde_json::json!({ "code": "1" }),
                    thought_signatures: vec!["tsig1".into()],
                },
            ])
            .with_origin(origin)
        };
        // (signed thinking back, plain reasoning back, gateway detail
        // back, text and call kept, tool-call signatures)
        let probe = |model: &Model, origin: Origin| {
            let ctx = Context {
                messages: vec![turn(origin)],
                ..Context::default()
            };
            let built = request(&ctx, model);
            let parts = built.messages[0].content.parts();
            let signed = parts
                .iter()
                .any(|part| matches!(part, ContentPart::ThoughtSignature(sig) if sig == "sig1"));
            let reasoning = parts
                .iter()
                .any(|part| matches!(part, ContentPart::ReasoningContent(text) if text == "plan"));
            let detail = parts
                .iter()
                .any(|part| matches!(part, ContentPart::Custom(custom) if custom.typ() == Some("reasoning.encrypted")));
            let kept = parts
                .iter()
                .any(|part| matches!(part, ContentPart::Text(text) if text == "hi"))
                && parts.iter().any(
                    |part| matches!(part, ContentPart::ToolCall(call) if call.call_id == "call_1"),
                );
            let signatures = parts.iter().find_map(|part| match part {
                ContentPart::ToolCall(call) => call.thought_signatures.clone(),
                _ => None,
            });
            (signed, reasoning, detail, kept, signatures)
        };
        let signed = Some(vec!["tsig1".to_string()]);

        // Anthropic, same-origin: signed thinking verbatim, no detail.
        let anthropic = Model {
            signed_thinking: true,
            reasoning_passback: false,
            details_passback: false,
            ..Model::anthropic("claude-x")
        };
        let got = probe(&anthropic, anthropic.origin.clone());
        assert_eq!(
            got,
            (true, true, false, true, signed.clone()),
            "anthropic same-origin"
        );

        // Anthropic target, foreign turn: thinking and tool signature
        // stripped, text and call kept.
        let got = probe(&anthropic, Model::openai("m").origin.clone());
        assert_eq!(got, (false, false, false, true, None), "anthropic foreign");

        // OpenAI with reasoning passback: plain reasoning channel, the
        // signature never leaves, the tool signature does.
        let openai = Model {
            signed_thinking: false,
            reasoning_passback: true,
            details_passback: false,
            ..Model::openai("m")
        };
        let got = probe(&openai, openai.origin.clone());
        assert_eq!(
            got,
            (false, true, false, true, signed.clone()),
            "openai same-origin"
        );

        // A gateway that documents reasoning details gets the block back
        // verbatim as a custom part.
        let gateway = Model {
            signed_thinking: false,
            reasoning_passback: true,
            details_passback: true,
            ..Model::openai("m")
        };
        let got = probe(&gateway, gateway.origin.clone());
        assert_eq!(
            got,
            (false, true, true, true, signed.clone()),
            "gateway same-origin"
        );

        // DeepSeek native: reasoning_content back, details never.
        let deepseek = Model {
            signed_thinking: false,
            reasoning_passback: true,
            details_passback: false,
            ..Model::deepseek("deepseek-v4-pro")
        };
        let got = probe(&deepseek, deepseek.origin.clone());
        assert_eq!(
            got,
            (false, true, false, true, signed.clone()),
            "deepseek same-origin"
        );

        // Responses: the tool-call signature rides along same-origin and
        // is stripped on a foreign replay.
        let responses = Model {
            signed_thinking: false,
            ..Model::any(AdapterKind::OpenAIResp, "gpt-x")
        };
        let got = probe(&responses, responses.origin.clone());
        assert_eq!(got.3, true, "responses keeps the call");
        assert_eq!(got.4, signed, "responses same-origin signature");
        let got = probe(&responses, Model::anthropic("claude-x").origin.clone());
        assert_eq!(got.3, true, "responses foreign keeps the call");
        assert_eq!(got.4, None, "responses foreign signature stripped");
    }

    /// An Anthropic reply: two signed thinking blocks, then a tool call.
    fn signed_reply(signs: bool) -> Message {
        let mut accum = Accum {
            signs,
            origin: Some(Origin::for_adapter(
                AdapterKind::Anthropic,
                "claude-haiku-5-5",
            )),
            ..Accum::default()
        };
        let mut events = Vec::new();
        for text in ["first ", "block", "second"] {
            events.extend(accum.on(ChatStreamEvent::ReasoningChunk(StreamChunk {
                content: text.into(),
            })));
        }
        let call = ToolCall {
            call_id: "toolu_1".into(),
            fn_name: "js".into(),
            fn_arguments: serde_json::json!({ "code": "return 1" }),
            thought_signatures: None,
        };
        events.extend(accum.on(ChatStreamEvent::ToolCallChunk(ToolChunk {
            tool_call: call.clone(),
        })));
        events.extend(accum.on(ChatStreamEvent::End(StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("sig-1".into()),
                ContentPart::ReasoningContent("first block".into()),
                ContentPart::ThoughtSignature("sig-2".into()),
                ContentPart::ReasoningContent("second".into()),
                ContentPart::ToolCall(call),
            ])),
            ..Default::default()
        })));
        events.extend(accum.finish(None));
        events
            .into_iter()
            .find_map(|event| match event {
                Event::Done { message, .. } => Some(message),
                _ => None,
            })
            .expect("done event")
    }

    #[test]
    fn signed_thinking_blocks_are_kept_one_by_one_with_their_signatures() {
        let message = signed_reply(true);
        let blocks: Vec<_> = message
            .content
            .iter()
            .filter_map(|content| match content {
                Content::Thinking { text, signature } => Some((text.as_str(), signature.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            blocks,
            vec![
                ("first block", Some("sig-1".to_string())),
                ("second", Some("sig-2".to_string()))
            ]
        );
        assert_eq!(message.tool_calls().count(), 1);
        // Other providers: the streamed reasoning, unsigned, as before.
        let plain = signed_reply(false);
        assert!(matches!(
            &plain.content[0],
            Content::Thinking { text, signature: None } if text == "first blocksecond"
        ));
    }

    #[test]
    fn hidden_thinking_keeps_its_signature() {
        // Claude 5 hides thinking unless asked: an empty block, still signed.
        let mut accum = Accum {
            signs: true,
            ..Accum::default()
        };
        let _ = accum.on(ChatStreamEvent::End(StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("sig".into()),
                ContentPart::Text("hi".into()),
            ])),
            ..Default::default()
        }));
        accum.text = "hi".into();
        let message = accum
            .finish(None)
            .into_iter()
            .find_map(|event| match event {
                Event::Done { message, .. } => Some(message),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            &message.content[1],
            Content::Thinking { text, signature: Some(s) } if text.is_empty() && s == "sig"
        ));
    }

    #[test]
    fn anthropic_gets_its_signed_thinking_back_and_nothing_unsigned() {
        let ctx = Context {
            messages: vec![
                Message::user("go"),
                signed_reply(true),
                Message::tool("toolu_1", "1"),
                Message::assistant(vec![
                    Content::Thinking {
                        text: "from another provider".into(),
                        signature: None,
                    },
                    Content::Text {
                        text: "done".into(),
                    },
                ]),
            ],
            ..Context::default()
        };
        let built = request(
            &ctx,
            &Model::any(AdapterKind::Anthropic, "claude-haiku-5-5"),
        );
        let parts = |i: usize| built.messages[i].content.parts().clone();
        let first = parts(1);
        assert!(matches!(&first[0], ContentPart::ReasoningContent(t) if t == "first block"));
        assert!(matches!(&first[1], ContentPart::ThoughtSignature(s) if s == "sig-1"));
        assert!(matches!(&first[2], ContentPart::ReasoningContent(t) if t == "second"));
        assert!(matches!(&first[3], ContentPart::ThoughtSignature(s) if s == "sig-2"));
        assert!(matches!(&first[4], ContentPart::ToolCall(_)));
        assert!(
            !parts(3)
                .iter()
                .any(|p| matches!(p, ContentPart::ReasoningContent(_))),
            "unsigned reasoning would be refused"
        );
        // Other providers never get signatures.
        let openai = request(&ctx, &Model::openai("m"));
        assert!(!openai.messages[1].content.parts().iter().any(|p| matches!(
            p,
            ContentPart::ThoughtSignature(_) | ContentPart::ReasoningContent(_)
        )));
    }

    #[test]
    fn opencode_requests_name_their_session_and_client() {
        let headers = opencode_headers(Some("shroom-42"));
        let get = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.as_str() == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(get("x-opencode-session").as_deref(), Some("shroom-42"));
        assert!(get("user-agent").unwrap().starts_with("shroom/"));
        // Without a cache key: one stable session for the process.
        let a = opencode_headers(None);
        let b = opencode_headers(None);
        let session = |h: &genai::Headers| {
            h.iter()
                .find(|(k, _)| k.as_str() == "x-opencode-session")
                .map(|(_, v)| v.clone())
        };
        assert_eq!(session(&a), session(&b));
    }

    #[test]
    fn sessions_saved_before_signatures_still_load() {
        let old = r#"{"type":"thinking","text":"plan"}"#;
        let content: Content = serde_json::from_str(old).unwrap();
        assert_eq!(
            content,
            Content::Thinking {
                text: "plan".into(),
                signature: None
            }
        );
        assert_eq!(
            serde_json::to_string(&content).unwrap(),
            old,
            "no null written"
        );
    }

    #[test]
    fn stream_events_assemble_into_one_assistant_message() {
        let mut accum = Accum::default();
        let mut events = Vec::new();
        events.extend(accum.on(ChatStreamEvent::Start));
        for text in ["Hel", "lo"] {
            events.extend(accum.on(ChatStreamEvent::Chunk(StreamChunk {
                content: text.into(),
            })));
        }
        events.extend(accum.on(ChatStreamEvent::ReasoningChunk(StreamChunk {
            content: "hmm".into(),
        })));
        events.extend(accum.on(ChatStreamEvent::ToolCallChunk(ToolChunk {
            tool_call: ToolCall {
                call_id: "call_1".into(),
                fn_name: "get_time".into(),
                fn_arguments: serde_json::json!({ "tz": "UTC" }),
                thought_signatures: None,
            },
        })));
        events.extend(accum.on(ChatStreamEvent::End(StreamEnd {
            captured_stop_reason: Some(genai::chat::StopReason::ToolCall("tool_calls".into())),
            ..Default::default()
        })));
        events.extend(accum.finish(Some(Price {
            input: 3.0,
            output: 15.0,
            ..Price::default()
        })));

        let (message, stop, cost) = events
            .iter()
            .find_map(|event| match event {
                Event::Done {
                    message,
                    stop,
                    cost,
                    ..
                } => Some((message, stop, cost)),
                _ => None,
            })
            .expect("done event");

        assert_eq!(message.text(), "Hello");
        assert_eq!(*stop, StopReason::ToolUse);
        let calls: Vec<_> = message.tool_calls().collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "get_time");
        assert_eq!(calls[0].2, &serde_json::json!({ "tz": "UTC" }));
        assert_eq!(cost.total, 0.0);
        assert!(matches!(events[0], Event::Start));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ToolCallEnd { index: 2, .. }))
        );
    }
}
