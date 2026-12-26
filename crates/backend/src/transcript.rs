//! The transcript as records — the format `mycelium-agents` writes to
//! `session/<id>/log`, so a session written by one app reads back in another.
//!
//! A record is one thing that happened in a conversation: a prompt, the
//! model's answer, the results of its calls. The model's exact blocks are
//! kept (thinking with its signature, tool calls with their input, images)
//! because sending them back unchanged is what keeps a conversation's prompt
//! cache valid.
//!
//! Compatibility: every field `mycelium-agents` requires is written, and what
//! it does not know yet (images on a prompt, the error flag on a result) goes
//! in extra fields that its parser ignores.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use shroom_ai::{Content, Image, Message, Origin, Role};

/// One entry in a session's log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    UserMessage {
        #[serde(default = "local")]
        author: String,
        #[serde(default = "local")]
        device: String,
        text: String,
        /// Not in `mycelium-agents` yet: images sent with the prompt.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    /// An instruction added mid-conversation (never changes the system prompt).
    MidSystemMessage {
        #[serde(default = "local")]
        author: String,
        text: String,
    },
    AssistantMessage {
        #[serde(default)]
        message_id: String,
        #[serde(default)]
        model: String,
        /// Where the turn came from (provider/api/model): replay keeps
        /// its thinking only for that exact origin. Not in
        /// mycelium-agents yet: an extra field its parser ignores.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<Origin>,
        content: Vec<Block>,
        #[serde(default)]
        stop_reason: Stop,
        #[serde(default)]
        usage: Usage,
    },
    ToolResults {
        results: Vec<ToolResult>,
    },
    /// The conversation from here is exactly these records: a rewind, or a
    /// compaction that folded the earlier turns into a summary. Never written
    /// to a session's own file (which holds one snapshot); it is how a shared
    /// log says a snapshot replaced what came before it. Readers that predate
    /// it skip the line; `mycelium-agents` folds it like shroom does.
    Rewrite {
        records: Vec<Record>,
    },
    /// A startup snapshot of the conversation: folds only when the log was
    /// empty or this snapshot is an exact extension of it, so two apps that
    /// open the same session together do not duplicate its history.
    Seed {
        records: Vec<Record>,
    },
}

impl Record {
    /// The role this record's message has when it is read back.
    pub fn role(&self) -> Role {
        match self {
            Record::UserMessage { .. } | Record::MidSystemMessage { .. } => Role::User,
            Record::AssistantMessage { .. } => Role::Assistant,
            Record::ToolResults { .. } => Role::Tool,
            Record::Rewrite { .. } | Record::Seed { .. } => Role::User,
        }
    }
}

/// One content block, as the model receives it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        /// Empty for providers that do not sign their reasoning.
        #[serde(default)]
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        /// The provider's thought signatures for this call, kept so a
        /// reloaded session can replay them to the same provider.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thought_signatures: Vec<String>,
    },
    /// Not in `mycelium-agents` yet: a picture the model was shown.
    Image {
        image: Image,
    },
    /// OpenRouter reasoning_details: verbatim provider blocks.
    ReasoningDetail {
        data: Value,
    },
    /// A summary that replaced everything before it.
    Compaction {
        content: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    #[default]
    EndTurn,
    ToolUse,
    MaxTokens,
    PauseTurn,
    Refusal,
    StopSequence,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

fn local() -> String {
    "local".into()
}

/// A conversation as records, in order.
pub fn records(messages: &[Message]) -> Vec<Record> {
    let mut records = Vec::with_capacity(messages.len());
    for message in messages {
        match message.role {
            Role::User => {
                let mut text = String::new();
                let mut images = Vec::new();
                for content in &message.content {
                    match content {
                        Content::Text { text: part } => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(part);
                        }
                        Content::Image(image) => images.push(image.clone()),
                        // A prompt holds text and images; anything else came
                        // from a hand-built message and is kept as text.
                        other => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&format!("{other:?}"));
                        }
                    }
                }
                records.push(Record::UserMessage {
                    author: local(),
                    device: local(),
                    text,
                    images,
                });
            }
            Role::Assistant => {
                let content = message
                    .content
                    .iter()
                    .map(|content| match content {
                        Content::Text { text } => Block::Text { text: text.clone() },
                        Content::Thinking { text, signature } => Block::Thinking {
                            thinking: text.clone(),
                            signature: signature.clone().unwrap_or_default(),
                        },
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                            thought_signatures,
                        } => Block::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: arguments.clone(),
                            thought_signatures: thought_signatures.clone(),
                        },
                        Content::Image(image) => Block::Image {
                            image: image.clone(),
                        },
                        Content::ReasoningDetail { data } => {
                            Block::ReasoningDetail { data: data.clone() }
                        }
                    })
                    .collect();
                records.push(Record::AssistantMessage {
                    message_id: String::new(),
                    model: message
                        .origin
                        .as_ref()
                        .map(|origin| origin.model.clone())
                        .unwrap_or_default(),
                    origin: message.origin.clone(),
                    content,
                    stop_reason: Stop::default(),
                    usage: Usage::default(),
                });
            }
            Role::Tool => {
                let content = message
                    .content
                    .first()
                    .and_then(|content| match content {
                        Content::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let tool_use_id = message.tool_call_id.clone().unwrap_or_default();
                records.push(Record::ToolResults {
                    results: vec![ToolResult {
                        tool_use_id,
                        content,
                        is_error: false,
                    }],
                });
            }
        }
    }
    records
}

/// The conversation the model sees, read back from records.
pub fn messages(records: &[Record]) -> Vec<Message> {
    let mut messages = Vec::with_capacity(records.len());
    for record in records {
        match record {
            Record::UserMessage { text, images, .. } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(Content::Text { text: text.clone() });
                }
                content.extend(images.iter().cloned().map(Content::Image));
                messages.push(Message {
                    role: Role::User,
                    content,
                    tool_call_id: None,
                    origin: None,
                });
            }
            Record::MidSystemMessage { text, .. } => {
                messages.push(Message::user(text.clone()));
            }
            Record::AssistantMessage {
                content, origin, ..
            } => {
                let content = content
                    .iter()
                    .filter_map(|block| match block {
                        Block::Text { text } => Some(Content::Text { text: text.clone() }),
                        Block::Thinking {
                            thinking,
                            signature,
                        } => Some(Content::Thinking {
                            text: thinking.clone(),
                            signature: (!signature.is_empty()).then(|| signature.clone()),
                        }),
                        Block::ToolUse {
                            id,
                            name,
                            input,
                            thought_signatures,
                        } => Some(Content::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: input.clone(),
                            thought_signatures: thought_signatures.clone(),
                        }),
                        Block::Image { image } => Some(Content::Image(image.clone())),
                        Block::ReasoningDetail { data } => {
                            Some(Content::ReasoningDetail { data: data.clone() })
                        }
                        // What shroom has no block for is kept as its text, so
                        // an answer read from another app still reads.
                        Block::Compaction { content } => Some(Content::Text {
                            text: content.clone(),
                        }),
                        Block::RedactedThinking { .. } => None,
                    })
                    .collect();
                let mut message = Message::assistant(content);
                message.origin = origin.clone();
                messages.push(message);
            }
            // A snapshot replaces everything read so far.
            Record::Rewrite { records } => messages = self::messages(records),
            // A startup snapshot fills an empty conversation or extends an
            // exact prefix; a later stream is never rolled back.
            Record::Seed { records } => {
                let seeded = self::messages(records);
                if messages.is_empty()
                    || (seeded.len() > messages.len() && seeded.starts_with(&messages))
                {
                    messages = seeded;
                }
            }
            Record::ToolResults { results } => {
                for result in results {
                    messages.push(Message {
                        role: Role::Tool,
                        content: vec![Content::Text {
                            text: result.content.clone(),
                        }],
                        tool_call_id: Some(result.tool_use_id.clone()),
                        origin: None,
                    });
                }
            }
        }
    }
    messages
}

/// One record per line; a line that does not parse (an app's kind we do not
/// know, a torn write) is skipped rather than failing the whole session.
pub fn parse(text: &str) -> Vec<Record> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Serialize a single message into one JSONL record line.
pub fn record_line(message: &Message) -> Option<String> {
    records(std::slice::from_ref(message))
        .into_iter()
        .next()
        .and_then(|record| serde_json::to_string(&record).ok())
}

/// Serialize conversation messages into individual JSONL record lines.
pub fn record_lines(messages: &[Message]) -> Vec<String> {
    records(messages)
        .into_iter()
        .filter_map(|record| serde_json::to_string(&record).ok())
        .collect()
}

/// The log's on-disk text: one JSON record per line.
pub fn write(messages: &[Message]) -> String {
    let mut out = String::new();
    for line in record_lines(messages) {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Converts a legacy JSON conversation message array into `.log` lines.
pub fn from_conversation_json(text: &str) -> Option<String> {
    let messages: Vec<Message> = serde_json::from_str(text).ok()?;
    Some(write(&messages))
}
