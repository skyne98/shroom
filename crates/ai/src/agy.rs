//! Gemini subscription through Google's Antigravity CLI (`agy`), over ACP.
//!
//! `agy acp --stdio` owns the login and the model. Shroom talks JSON-RPC to
//! it, offers its one tool (`js`) over a loopback MCP server, and denies
//! every built-in tool of agy's through a PreToolUse hook. Quota comes from
//! agy's own quota RPC on the port agy listens on.
//!
//! This file holds the pure parts: the JSON-RPC frames, the mapping from ACP
//! `session/update` to [`Event`], the quota summary, and the hook decision.
//! None of it touches the process or the network.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agy_mcp::{self, Server, ToolHandler, ToolResult};
use crate::agy_session::{self, Session};
use crate::usage::{Usage as Plan, Window};
use crate::{
    Content, Context, Cost, Error, Event, EventStream, Kind, Message, Model, Role, StopReason,
    Usage,
};

/// The MCP server name agy prefixes tool names with: `mcp_<server>_<tool>`.
pub const MCP_SERVER: &str = "shroom";
/// Prefix of every tool name shroom allows through the hook.
pub const ALLOWED_PREFIX: &str = "mcp_shroom_";

/// A JSON-RPC request.
pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// A JSON-RPC notification (no id, no reply).
pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// A reply to an agent-to-client request.
pub fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Media file extensions allowed through agy's built-in `read_file` tool so
/// models can visually inspect images, PDFs, audio, and video directly (agy
/// offloads MCP tool image responses to disk instead of passing their pixels
/// into the model's vision context).
const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "avif", "tif", "tiff", "heic", "heif", "pdf",
    "mp4", "mov", "webm", "mp3", "wav", "ogg", "flac", "m4a",
];

/// Whether `path` is an absolute path with a media extension supported by
/// agy's built-in `read_file`.
pub fn is_media_path(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                MEDIA_EXTENSIONS
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            })
}

/// Whether `path` is one of agy's own lazy-loaded MCP tool schema JSON files
/// for shroom (`.../.gemini/antigravity-cli/mcp/shroom/<tool>.json`).
pub fn is_shroom_mcp_schema(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && !p
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        && path.ends_with(".json")
        && path
            .rsplit_once("/.gemini/antigravity-cli/mcp/shroom/")
            .is_some_and(|(_, file)| !file.is_empty() && !file.contains('/'))
}

/// Whether a `session/request_permission` payload is allowed: shroom's own
/// MCP tools (direct or via `call_mcp_tool` with `ServerName == "shroom"`),
/// plus `read_file` for absolute media paths or shroom's lazy MCP schema JSON.
fn allow_permission(params: &Value) -> bool {
    let Some(call) = params.get("toolCall") else {
        return false;
    };
    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
    if allow_tool(name) {
        return true;
    }
    if name == "call_mcp_tool" {
        let mut servers = Vec::new();
        for field in ["rawInput", "args"] {
            if let Some(obj) = call.get(field) {
                for key in ["ServerName", "serverName"] {
                    if let Some(server) = obj.get(key).and_then(Value::as_str) {
                        servers.push(server);
                    }
                }
            }
        }
        return !servers.is_empty() && servers.iter().all(|server| *server == MCP_SERVER);
    }
    if name != "read_file" {
        return false;
    }
    let mut paths = Vec::new();
    for field in ["rawInput", "args"] {
        if let Some(obj) = call.get(field) {
            for key in ["Path", "path"] {
                if let Some(p) = obj.get(key).and_then(Value::as_str) {
                    paths.push(p);
                }
            }
        }
    }
    if let Some(locations) = call.get("locations").and_then(Value::as_array) {
        for loc in locations {
            if let Some(p) = loc.get("path").and_then(Value::as_str) {
                paths.push(p);
            }
        }
    }
    !paths.is_empty()
        && paths
            .iter()
            .all(|path| is_media_path(path) || is_shroom_mcp_schema(path))
}

/// The reply to a session/request_permission: allow shroom's own MCP tools
/// (and `read_file` for media files), refuse everything else (the option whose
/// kind is a reject, else cancelled).
pub fn permission_reply(id: &Value, params: &Value) -> Value {
    let want = if allow_permission(params) {
        "allow"
    } else {
        "reject"
    };
    let option = params
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find(|option| {
                option
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with(want))
            })
        })
        .and_then(|option| option.get("optionId").and_then(Value::as_str));
    match option {
        Some(option) => reply(
            id,
            json!({"outcome": {"outcome": "selected", "optionId": option}}),
        ),
        None => reply(id, json!({"outcome": {"outcome": "cancelled"}})),
    }
}

/// The permission answer for a tool. Shroom's own MCP tools are allowed;
/// anything else is refused. The PreToolUse hook is the primary gate.
pub fn allow_tool(name: &str) -> bool {
    name.starts_with(ALLOWED_PREFIX)
}

/// How a streamed `session/update` changes the turn.
#[derive(Debug, PartialEq)]
pub enum Update {
    Text(String),
    Thinking(String),
    /// A tool call agy started (its own or a shroom MCP tool).
    ToolCall {
        id: String,
        name: String,
    },
    None,
}

/// Maps one `session/update` params object to what it means for the turn.
pub fn update(params: &Value) -> Update {
    let update = match params.get("update") {
        Some(update) => update,
        None => return Update::None,
    };
    let text = || {
        update
            .get("content")
            .and_then(|content| content.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => Update::Text(text()),
        Some("agent_thought_chunk") => Update::Thinking(text()),
        Some("tool_call") => Update::ToolCall {
            id: update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: update
                .get("name")
                .or_else(|| update.get("title"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        _ => Update::None,
    }
}

/// Token usage from a `session/prompt` result. agy reports cached reads and
/// writes separately from `inputTokens`, and thinking separately from
/// `outputTokens`; shroom's [`Usage::input`] is total prompt tokens (cached
/// included), matching genai.
pub fn prompt_usage(result: &Value) -> Usage {
    let number = |key: &str| {
        result
            .get("usage")
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let cache_read = number("cachedReadTokens");
    let cache_write = number("cachedWriteTokens");
    Usage {
        input: number("inputTokens") + cache_read + cache_write,
        output: number("outputTokens") + number("thoughtTokens"),
        cache_read,
        cache_write,
    }
}

/// `stopReason` from a `session/prompt` result.
pub fn prompt_stop(result: &Value) -> StopReason {
    match result.get("stopReason").and_then(Value::as_str) {
        Some("max_tokens") | Some("max_turn_requests") => StopReason::MaxTokens,
        Some("end_turn") | None => StopReason::EndTurn,
        Some(_) => StopReason::Other,
    }
}

/// Builds the assistant message a finished turn produced.
pub fn assistant(text: &str, thinking: &str, calls: Vec<Content>) -> Message {
    let mut content = Vec::new();
    if !thinking.is_empty() {
        content.push(Content::Thinking {
            text: thinking.to_string(),
            signature: None,
        });
    }
    if !text.is_empty() {
        content.push(Content::Text {
            text: text.to_string(),
        });
    }
    content.extend(calls);
    Message {
        role: Role::Assistant,
        content,
        tool_call_id: None,
        origin: None,
    }
}

/// Cost of a turn: agy bills against the subscription, so the cost is zero.
pub fn cost() -> Cost {
    Cost::default()
}

/// One quota bucket as agy reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Bucket {
    pub group: String,
    pub name: String,
    /// Fraction left, 0 to 1.
    pub remaining: f64,
    /// "weekly" or "5h", as agy names the window.
    pub window: String,
    /// ISO-8601 reset time, when agy gives one.
    pub resets: Option<String>,
}

/// Reads the buckets out of a `RetrieveUserQuotaSummary` response body.
pub fn quota_buckets(body: &Value) -> Vec<Bucket> {
    let groups = body
        .get("response")
        .and_then(|response| response.get("groups"))
        .and_then(Value::as_array);
    let mut out = Vec::new();
    for group in groups.into_iter().flatten() {
        let label = group
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for bucket in group
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let remaining = bucket.get("remainingFraction").and_then(Value::as_f64);
            let Some(remaining) = remaining else { continue };
            out.push(Bucket {
                group: label.clone(),
                name: bucket
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                remaining,
                window: bucket
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                resets: bucket
                    .get("resetTime")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    out
}

/// The quota panel: one window per bucket. Used is `1 - remaining`, as a
/// percent, clamped to 0..100.
pub fn plan_usage(buckets: &[Bucket]) -> Plan {
    let windows = buckets
        .iter()
        .map(|bucket| Window {
            name: format!("{} · {}", bucket.group, window_name(&bucket.window)),
            used: ((1.0 - bucket.remaining) * 100.0).clamp(0.0, 100.0),
            resets: bucket.resets.as_deref().and_then(crate::usage::time),
        })
        .collect();
    Plan {
        provider: "google".into(),
        plan: None,
        windows,
        credit: None,
        note: None,
    }
}

fn window_name(window: &str) -> &str {
    match window {
        "5h" => "5 hour",
        "weekly" => "week",
        other => other,
    }
}

/// Keeps the result of the prompt call as shroom's `Done` event.
pub fn done(message: Message, result: &Value) -> Event {
    Event::Done {
        message,
        stop: prompt_stop(result),
        usage: prompt_usage(result),
        cost: cost(),
    }
}

/// Reads the quota summary from the agy process that owns session. agy's
/// quota RPC listens on a loopback port of that process: the owned listener
/// that answers 200 is the one to ask. Needs a live session.
pub async fn quota_summary(pid: u32) -> Result<Vec<Bucket>, String> {
    let ports = owned_ports(pid)?;
    if ports.is_empty() {
        return Err("agy has no quota listener".into());
    }
    crate::tls();
    let client = reqwest::Client::new();
    for port in ports {
        let url = format!("http://127.0.0.1:{port}/{QUOTA_PATH}");
        let Ok(response) = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body("{}")
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let body: Value = response.json().await.map_err(|err| err.to_string())?;
        return Ok(quota_buckets(&body));
    }
    Err("agy's quota listener did not answer".into())
}

/// The RPC path agy serves quota on.
pub const QUOTA_PATH: &str =
    "exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";

/// Loopback TCP ports the process listens on, from ss.
fn owned_ports(pid: u32) -> Result<Vec<u16>, String> {
    let out = std::process::Command::new("ss")
        .args(["-ltnpH"])
        .output()
        .map_err(|err| format!("cannot run ss: {err}"))?;
    Ok(parse_ports(&String::from_utf8_lossy(&out.stdout), pid))
}

/// Parses \`ss -ltnp\` lines for listeners owned by pid on 127.0.0.1.
pub fn parse_ports(text: &str, pid: u32) -> Vec<u16> {
    let owner = format!("pid={pid},");
    let mut ports: Vec<u16> = text
        .lines()
        .filter(|line| line.contains("127.0.0.1:") && line.contains(&owner))
        .filter_map(|line| {
            let local = line.split_whitespace().nth(3)?;
            local.rsplit(':').next()?.parse().ok()
        })
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The gate's file name inside agy's config directory.
pub const GATE_FILE: &str = "shroom-gate.sh";

/// agy's PreToolUse hook. agy sends the call as JSON on stdin. The gate
/// reads `toolCall.name` and `toolCall.args.{Path,path}` structurally via awk
/// (ignoring outer envelope keys or nested arg keys), allowing shroom's MCP
/// tools or `read_file` targeting an absolute media path (image/PDF/audio/video).
/// Each decision is appended to gate.log beside the script.
pub const GATE_SCRIPT: &str = r##"#!/bin/sh
{
  IFS= read -r decision
  IFS= read -r name
  IFS= read -r reason
} <<EOF
$(awk '
{ raw = raw $0 }
END {
    n = length(raw)
    depth = 0; in_str = 0; esc = 0; str = ""
    just_str = 0; expect_val = 0
    in_tc = 0; tc_depth = 0
    in_args = 0; args_depth = 0
    name_count = 0; name_val = ""
    path_count = 0; path_val = ""
    srv_count = 0; srv_val = ""
    cur_key = ""
    for (i = 1; i <= n; i++) {
        c = substr(raw, i, 1)
        if (in_str) {
            if (esc) { str = str c; esc = 0 }
            else if (c == "\\") { esc = 1 }
            else if (c == "\"") {
                in_str = 0; just_str = 1
                if (expect_val) {
                    if (in_tc && depth == tc_depth && cur_key == "name") {
                        name_count++
                        if (name_count == 1) name_val = str
                    } else if (in_args && depth == args_depth) {
                        if (cur_key == "Path" || cur_key == "path") {
                            path_count++
                            if (path_count == 1) path_val = str
                        } else if (cur_key == "ServerName" || cur_key == "serverName") {
                            srv_count++
                            if (srv_count == 1) srv_val = str
                        }
                    }
                    expect_val = 0
                }
            } else { str = str c }
            continue
        }
        if (c == "\"") { in_str = 1; str = ""; just_str = 0; continue }
        if (c ~ /[ \t\r\n]/) continue
        if (c == ":") { if (just_str) { cur_key = str; expect_val = 1 } just_str = 0; continue }
        just_str = 0
        if (c == "{") {
            depth++
            if (expect_val) {
                if (depth == 2 && cur_key == "toolCall") { in_tc = 1; tc_depth = 2 }
                else if (in_tc && depth == tc_depth + 1 && cur_key == "args") { in_args = 1; args_depth = depth }
                expect_val = 0
            }
            continue
        }
        if (c == "}") { if (in_args && depth == args_depth) in_args = 0; if (in_tc && depth == tc_depth) in_tc = 0; depth--; expect_val = 0; continue }
        if (c == "[") { depth++; expect_val = 0; continue }
        if (c == "]") { depth--; expect_val = 0; continue }
        expect_val = 0
    }
    decision = "deny"
    reason = "shroom: built-in tools are off; use the js tool"
    if (name_count == 1) {
        if (name_val ~ /^mcp_shroom_/) {
            decision = "allow"
        } else if (name_val == "call_mcp_tool") {
            if (srv_count == 1 && srv_val == "shroom") {
                decision = "allow"
            }
        } else if (name_val == "read_file") {
            lower = tolower(path_val)
            if (path_count == 1 && path_val ~ /^\//) {
                if (lower ~ /\.(png|jpg|jpeg|webp|gif|bmp|avif|tif|tiff|heic|heif|pdf|mp4|mov|webm|mp3|wav|ogg|flac|m4a)$/) {
                    decision = "allow"
                } else if (path_val !~ /\.\./ && path_val ~ /\/\.gemini\/antigravity-cli\/mcp\/shroom\/[^\/]+\.json$/) {
                    decision = "allow"
                }
            }
            if (decision != "allow") {
                reason = "shroom: read_file is allowed only for absolute image/media paths; use the js tool read() for text files"
            }
        }
    }
    gsub(/[^A-Za-z0-9_.:-]/, "_", name_val)
    printf "%s\n%s\n%s\n", decision, name_val, reason
}
')
EOF
printf '%s %s\n' "$decision" "$name" >> "$(dirname "$0")/gate.log"
if [ "$decision" = allow ]; then
  printf '%s\n' '{"decision":"allow"}'
else
  printf '{"decision":"deny","reason":"%s"}\n' "$reason"
fi
"##;

/// agy's hook config: one group that runs the gate on every tool call.
pub fn hooks(gate: &str) -> Value {
    json!({"shroom-gate": {"PreToolUse": [{"matcher": "", "hooks": [
        {"type": "command", "command": format!("sh '{gate}'"), "timeout": 10}
    ]}]}})
}

/// The mcpServers entry that points agy at shroom's tool server.
pub fn mcp_server(url: &str, token: &str) -> Value {
    json!({"type": "http", "name": MCP_SERVER, "url": url,
           "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_have_the_jsonrpc_shape() {
        let r = request(3, "session/prompt", json!({"sessionId": "s"}));
        assert_eq!(r["jsonrpc"], "2.0");
        assert_eq!(r["id"], 3);
        assert_eq!(r["method"], "session/prompt");
        assert!(notification("x", json!({})).get("id").is_none());
    }

    #[test]
    fn permission_is_refused_with_the_reject_option() {
        let params = json!({"options": [
            {"optionId": "allow", "kind": "allow_once"},
            {"optionId": "no", "kind": "reject_once"}
        ]});
        let r = permission_reply(&json!(9), &params);
        assert_eq!(r["id"], 9);
        assert_eq!(r["result"]["outcome"]["optionId"], "no");
    }

    #[test]
    fn permission_without_a_reject_option_is_cancelled() {
        let r = permission_reply(&json!(1), &json!({"options": []}));
        assert_eq!(r["result"]["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn maps_message_thought_and_tool_updates() {
        let text = json!({"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}});
        assert_eq!(update(&text), Update::Text("hi".into()));
        let thought = json!({"update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}}});
        assert_eq!(update(&thought), Update::Thinking("hmm".into()));
        let call = json!({"update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "name": "mcp_shroom_js"}});
        assert_eq!(
            update(&call),
            Update::ToolCall {
                id: "t1".into(),
                name: "mcp_shroom_js".into()
            }
        );
        assert_eq!(
            update(&json!({"update": {"sessionUpdate": "plan"}})),
            Update::None
        );
    }

    #[test]
    fn prompt_result_gives_usage_and_stop() {
        let result = json!({
            "stopReason": "end_turn",
            "usage": {"inputTokens": 100, "outputTokens": 20, "thoughtTokens": 5,
                      "cachedReadTokens": 50, "cachedWriteTokens": 7, "totalTokens": 182}
        });
        let usage = prompt_usage(&result);
        assert_eq!(
            usage,
            Usage {
                input: 157,
                output: 25,
                cache_read: 50,
                cache_write: 7
            }
        );
        // Heavy cache reuse: cachedReadTokens dwarfs uncached inputTokens, yet
        // total input always covers cache_read so cache share stays <= 100%.
        let cached = prompt_usage(&json!({
            "stopReason": "end_turn",
            "usage": {"inputTokens": 3413, "outputTokens": 118, "thoughtTokens": 394,
                      "cachedReadTokens": 106025}
        }));
        assert_eq!(cached.input, 109438);
        assert_eq!(cached.cache_read, 106025);
        assert_eq!(cached.output, 512);
        assert_eq!(prompt_stop(&result), StopReason::EndTurn);
        assert_eq!(
            prompt_stop(&json!({"stopReason": "max_tokens"})),
            StopReason::MaxTokens
        );
        assert_eq!(
            prompt_stop(&json!({"stopReason": "refusal"})),
            StopReason::Other
        );
    }

    #[test]
    fn assistant_keeps_thinking_before_text_then_calls() {
        let message = assistant(
            "done",
            "plan",
            vec![Content::ToolCall {
                id: "c".into(),
                name: "js".into(),
                arguments: json!({}),
                thought_signatures: Vec::new(),
            }],
        );
        assert_eq!(message.content.len(), 3);
        assert!(matches!(message.content[0], Content::Thinking { .. }));
        assert!(matches!(message.content[1], Content::Text { .. }));
        assert!(matches!(message.content[2], Content::ToolCall { .. }));
    }

    #[test]
    fn reads_quota_buckets_and_skips_ones_without_a_fraction() {
        let body = json!({"response": {"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"displayName": "Weekly", "window": "weekly", "remainingFraction": 0.748, "resetTime": "2026-12-06T12:58:00Z"},
                {"displayName": "5 hour", "window": "5h", "remainingFraction": 0.995, "resetTime": "2026-11-30T19:50:00Z"},
                {"displayName": "broken", "window": "5h"}
            ]},
            {"displayName": "Claude/GPT", "buckets": [
                {"displayName": "Weekly", "window": "weekly", "remainingFraction": 1.0}
            ]}
        ]}});
        let buckets = quota_buckets(&body);
        assert_eq!(buckets.len(), 3);
        assert_eq!(buckets[0].group, "Gemini Models");
        assert_eq!(buckets[0].resets.as_deref(), Some("2026-12-06T12:58:00Z"));
        assert_eq!(buckets[2].resets, None);
    }

    #[test]
    fn quota_becomes_percent_used_per_window() {
        let buckets = quota_buckets(&json!({"response": {"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"window": "weekly", "remainingFraction": 0.748, "resetTime": "2026-12-06T12:58:00Z"},
                {"window": "5h", "remainingFraction": 1.2}
            ]}
        ]}}));
        let plan = plan_usage(&buckets);
        assert_eq!(plan.provider, "google");
        assert_eq!(plan.windows.len(), 2);
        assert_eq!(plan.windows[0].name, "Gemini Models · week");
        assert!((plan.windows[0].used - 25.2).abs() < 1e-9);
        assert!(plan.windows[0].resets.is_some());
        assert_eq!(plan.windows[1].name, "Gemini Models · 5 hour");
        assert_eq!(
            plan.windows[1].used, 0.0,
            "over-full remaining clamps to 0 used"
        );
    }
}

/// Streams one turn. A model with a lane (`Model::agy_lane`) keeps one agy
/// session across turns and Gemini model switches (calling `session/set_model`
/// in place instead of opening a cold session), and sends only what agy has
/// not seen yet. When `Model::agy_home` is set, agy's HOME and lane state are
/// persisted so restarts and idle evictions resume the same session via
/// `session/resume` instead of replaying `<conversation_so_far>`.
pub fn stream(model: &Model, ctx: &Context) -> EventStream {
    let ctx = ctx.clone();
    let cwd = if model.agy_cwd.as_os_str().is_empty() {
        scratch()
    } else {
        model.agy_cwd.clone()
    };
    let tools = model.agy_tools.clone();
    let handler: Arc<dyn ToolHandler> = model
        .agy_handler
        .clone()
        .unwrap_or_else(|| Arc::new(NoTools));
    let id = model.agy_model_id();
    let key = model.agy_lane.clone();
    let persistent_home = model.agy_home.clone();
    let origin = model.origin.clone();
    Box::pin(async_stream::stream! {
        let slot = match &key {
            Some(key) => slot(key),
            None => Slot::default(),
        };
        let mut slot = slot.lock().await;
        // The conversation changed under the lane (compacted, rewritten):
        // agy's copy is stale, so a fresh session gets the new one.
        if slot.as_ref().is_some_and(|lane| lane.unseen(&ctx.messages).is_none()) {
            if let Some(home) = persistent_home.as_deref() {
                clear_saved(home);
            }
            *slot = None;
        }
        if slot.is_none() {
            // Try resuming a persisted agy session first so the server-side
            // prompt cache stays warm across restarts and idle evictions.
            let resumed = match persistent_home.as_deref().and_then(|home| {
                let saved = load_saved(home)?;
                saved.seen.unseen(&ctx.messages)?;
                Some((home, saved))
            }) {
                Some((home, saved)) => {
                    resume_lane(
                        &cwd,
                        &id,
                        tools.clone(),
                        handler.clone(),
                        home,
                        &saved.session_id,
                        saved.seen,
                    )
                    .await
                    .ok()
                }
                None => None,
            };
            match resumed {
                Some(lane) => *slot = Some(lane),
                None => {
                    if let Some(home) = persistent_home.as_deref() {
                        clear_saved(home);
                    }
                    match open_lane_in(
                        &cwd,
                        &id,
                        tools,
                        handler.clone(),
                        persistent_home.as_deref(),
                    )
                    .await
                    {
                        Ok(lane) => *slot = Some(lane),
                        Err(err) => {
                            yield Err(err);
                            return;
                        }
                    }
                }
            }
        }
        let lane = slot.as_mut().expect("lane opened above");
        // Switching between Gemini models / effort levels stays on the same
        // agy session via session/set_model instead of spawning a cold one.
        if lane.model != id {
            if let Err(err) = lane.session.set_model(&lane.session_id, &id).await {
                *slot = None;
                yield Err(err);
                return;
            }
            lane.model = id.clone();
            lane.persist();
        }
        // This turn's calls run on this turn's handler: its agent and its
        // cancel token, not the first turn's.
        lane.tools.point_at(handler);
        lane.used = Instant::now();
        let mut start = lane.unseen(&ctx.messages).unwrap_or(0);
        if start > 0 && start >= ctx.messages.len() {
            // Nothing new: the same turn again (a retry), so ask it again.
            start = turn_start(&ctx.messages);
        }
        let blocks = prompt_blocks(&ctx, start);
        // Sent is seen, even if the turn is stopped before agy answers.
        lane.seen = Some(Seen::of(&ctx.messages));
        lane.persist();
        let mut events = lane.session.clone().prompt(lane.session_id.clone(), blocks);
        while let Some(mut event) = events.next().await {
            if let Ok(Event::Done { message, .. }) = &mut event {
                message.origin = Some(origin.clone());
            }
            match &event {
                // A failed turn leaves agy dead or in an unknown state. Drop
                // the lane before the error leaves: the caller may stop
                // reading here, and the retry must reopen. If the very first
                // turn after a resume failed, drop the saved state too so the
                // retry opens a clean session instead of looping on a bad DB.
                Err(_) => {
                    if let Some(dead) = slot.take()
                        && dead.resumed
                        && let Some(home) = dead.home.persistent_path()
                    {
                        clear_saved(home);
                    }
                }
                Ok(Event::Done { message, .. }) => {
                    if let Some(lane) = slot.as_mut() {
                        lane.resumed = false;
                        if let Some(seen) = lane.seen.as_mut() {
                            seen.reply = Some(message.clone());
                        }
                        lane.persist();
                    }
                }
                Ok(_) => {}
            }
            yield event;
        }
    })
}

/// What the lane has been given. A run writes the calls the provider ran
/// itself into the history after its reply (see `Agent::run` in the backend:
/// agy calls shroom's tool over MCP, and those calls belong in the session).
/// Those are agy's own work, so its session has seen them: the next turn must
/// not send them back as a transcript. Called after such a turn, with the
/// history it left.
pub async fn mark_seen(model: &Model, messages: &[Message]) {
    let Some(lane) = &model.agy_lane else {
        return;
    };
    let Some(slot) = LANES.lock().ok().and_then(|lanes| lanes.get(lane).cloned()) else {
        return;
    };
    let mut slot = slot.lock().await;
    if let Some(lane) = slot.as_mut() {
        lane.seen = Some(Seen::of(messages));
        lane.persist();
    }
}

/// The prompt for one turn: the messages from `start` on, which agy has not
/// seen. The trailing user messages are the turn itself (text and images);
/// anything before them (another model's turns, a stopped turn's partial
/// reply) goes first as a bounded transcript (newest kept, oldest dropped so
/// agy never truncates the user's actual request off the end). A fresh
/// session (`start` 0) also gets shroom's system prompt: agy has its own,
/// which knows nothing of shroom.
pub fn prompt_blocks(ctx: &Context, start: usize) -> Vec<Value> {
    let start = start.min(ctx.messages.len());
    let new = &ctx.messages[start..];
    let (history, turn) = new.split_at(turn_start(new));
    let mut text = String::new();
    // Only a fresh session gets the system prompt, and it is static:
    // the current-time stamp is not part of it (the backend stamps the
    // tail of the messages), so a known session receives the fresh
    // stamp simply as the last of its new messages, below.
    if start == 0
        && let Some(system) = ctx.system.as_deref().filter(|s| !s.trim().is_empty())
    {
        text.push_str(&format!(
            "<shroom_instructions>\n{}\n</shroom_instructions>\n\n",
            system.trim()
        ));
    }
    // Images are numbered across the conversation, as the other providers see them.
    let mut number = crate::image::numbered(&ctx.messages[..start]).count();
    if !history.is_empty() {
        let turn_bytes: usize = turn
            .iter()
            .flat_map(|message| &message.content)
            .map(|content| match content {
                Content::Text { text } => text.len() + 1,
                Content::Image(_) => 64,
                Content::Thinking { .. }
                | Content::ToolCall { .. }
                | Content::ReasoningDetail { .. } => 0,
            })
            .sum();
        let reserved = text.len() + turn_bytes + 128;
        let budget = PROMPT_HISTORY_BYTES.min(MAX_USER_INPUT_BYTES.saturating_sub(reserved));
        // Precompute each history message's starting image index so omitted
        // earlier messages still advance image numbers accurately.
        let mut starts = Vec::with_capacity(history.len());
        for message in history {
            starts.push(number);
            number += message
                .content
                .iter()
                .filter(|c| matches!(c, Content::Image(_)))
                .count();
        }
        let mut kept_rev: Vec<String> = Vec::new();
        let mut used = 0usize;
        let mut omitted = 0usize;
        for (idx, message) in history.iter().enumerate().rev() {
            let mut img = starts[idx];
            let mut entry = String::new();
            transcript(message, &mut img, &mut entry);
            if entry.is_empty() {
                continue;
            }
            if used + entry.len() <= budget {
                used += entry.len();
                kept_rev.push(entry);
            } else {
                omitted = idx + 1;
                break;
            }
        }
        if !kept_rev.is_empty() || omitted > 0 {
            text.push_str("<conversation_so_far>\n");
            if omitted > 0 {
                text.push_str(&format!("…({omitted} earlier messages omitted)…\n"));
            }
            for entry in kept_rev.into_iter().rev() {
                text.push_str(&entry);
            }
            text.push_str("</conversation_so_far>\n\n");
        }
    }
    let mut blocks = Vec::new();
    for message in turn {
        for content in &message.content {
            match content {
                Content::Text { text: part } => {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str(part);
                }
                Content::Image(image) => {
                    number += 1;
                    match image.base64() {
                        Ok(data) => {
                            text.push_str(&format!("\n{}\n", image.label(number)));
                            blocks.push(json!({"type": "text", "text": std::mem::take(&mut text)}));
                            blocks.push(
                                json!({"type": "image", "mimeType": image.mime, "data": data}),
                            );
                        }
                        Err(why) => text.push_str(&format!(
                            "\n{}\n",
                            image.placeholder(number, &format!("it could not be read ({why})"))
                        )),
                    }
                }
                Content::Thinking { .. }
                | Content::ToolCall { .. }
                | Content::ReasoningDetail { .. } => {}
            }
        }
    }
    if !text.is_empty() || blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    blocks
}

/// Where the trailing user messages (the turn being asked) begin.
fn turn_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|message| message.role != Role::User)
        .map_or(0, |last| last + 1)
}

/// Longest piece of one user/assistant text message a transcript keeps.
const TRANSCRIPT_CHARS: usize = 4_000;
/// Longest piece of one historical tool call or tool result a transcript keeps.
const TOOL_TRANSCRIPT_CHARS: usize = 600;
/// Maximum byte budget for `<conversation_so_far>` when seeding a fresh agy
/// session: keeps total `step 0` well below agy's ~190 KB `USER_INPUT`
/// truncation limit and under its ~49 KB compaction `# User Requests` cap.
const PROMPT_HISTORY_BYTES: usize = 40_000;
/// Safety ceiling for total text in one agy `USER_INPUT` prompt (agy truncates
/// from the tail around ~190 KB, which would otherwise chop off the user's
/// latest request).
const MAX_USER_INPUT_BYTES: usize = 160_000;

/// One message as a transcript line or two; thinking is left out.
fn transcript(message: &Message, number: &mut usize, out: &mut String) {
    let who = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool result",
    };
    let text_limit = if message.role == Role::Tool {
        TOOL_TRANSCRIPT_CHARS
    } else {
        TRANSCRIPT_CHARS
    };
    for content in &message.content {
        let line = match content {
            Content::Text { text } if !text.trim().is_empty() => {
                format!("{who}: {}", clip(text.trim(), text_limit))
            }
            Content::ToolCall {
                name, arguments, ..
            } => {
                format!(
                    "assistant called {name}: {}",
                    clip(&arguments.to_string(), TOOL_TRANSCRIPT_CHARS)
                )
            }
            Content::Image(image) => {
                *number += 1;
                format!("{who}: {}", image.label(*number))
            }
            Content::Text { .. } | Content::Thinking { .. } | Content::ReasoningDetail { .. } => {
                continue;
            }
        };
        out.push_str(&line);
        out.push('\n');
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head} …(cut)")
}

#[cfg(test)]
mod lane_tests {
    use super::*;

    fn ctx(system: Option<&str>, messages: Vec<Message>) -> Context {
        Context {
            system: system.map(str::to_string),
            messages,
            ..Default::default()
        }
    }

    fn texts(blocks: &[Value]) -> Vec<&str> {
        blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect()
    }

    #[test]
    fn a_fresh_session_gets_the_instructions_and_the_conversation() {
        let ctx = ctx(
            Some("be shroom"),
            vec![
                Message::user("hi"),
                Message::assistant(vec![
                    Content::Thinking {
                        signature: None,
                        text: "secret".into(),
                    },
                    Content::Text {
                        text: "hello".into(),
                    },
                ]),
                Message::user("now this"),
            ],
        );
        let blocks = prompt_blocks(&ctx, 0);
        assert_eq!(blocks.len(), 1);
        let text = texts(&blocks)[0];
        assert!(text.starts_with("<shroom_instructions>\nbe shroom\n</shroom_instructions>"));
        assert!(
            text.contains(
                "<conversation_so_far>\nuser: hi\nassistant: hello\n</conversation_so_far>"
            )
        );
        assert!(text.ends_with("now this"), "{text}");
        assert!(!text.contains("secret"), "thinking stays out: {text}");
    }

    #[test]
    fn a_known_session_gets_only_the_new_turn() {
        let ctx = ctx(
            Some("be shroom"),
            vec![
                Message::user("hi"),
                Message::assistant(vec![Content::Text {
                    text: "hello".into(),
                }]),
                Message::user("now this"),
            ],
        );
        let blocks = prompt_blocks(&ctx, 2);
        assert_eq!(texts(&blocks), vec!["now this"]);
    }

    #[test]
    fn images_go_as_image_blocks_after_their_label() {
        let dir = std::env::temp_dir().join(format!("shroom-agy-blocks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.png");
        std::fs::write(&path, b"png bytes").unwrap();
        let image = crate::Image {
            path: path.clone(),
            mime: "image/png".into(),
            width: 1,
            height: 1,
            original: None,
            name: "a.png".into(),
            file: None,
            data: None,
        };
        let mut turn = Message::user("look");
        turn.content.push(Content::Image(image.clone()));
        let missing = crate::Image {
            path: dir.join("gone.png"),
            ..image
        };
        turn.content.push(Content::Image(missing));
        let blocks = prompt_blocks(&ctx(None, vec![turn]), 0);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert_eq!(blocks[1]["data"], "cG5nIGJ5dGVz");
        assert!(blocks[0]["text"].as_str().unwrap().starts_with("look"));
        assert!(
            blocks[2]["text"]
                .as_str()
                .unwrap()
                .contains("could not be read"),
            "an unreadable image is a note: {blocks:?}"
        );
    }

    #[test]
    fn a_session_knows_what_it_was_given_and_its_answer() {
        let asked = vec![Message::user("hi")];
        let answer = Message::assistant(vec![Content::Text {
            text: "hello".into(),
        }]);
        let mut seen = Seen::of(&asked);
        seen.reply = Some(answer.clone());
        let unseen = |messages: &[Message]| seen.unseen(messages);
        let next = vec![asked[0].clone(), answer.clone(), Message::user("more")];
        assert_eq!(unseen(&next), Some(2));
        // The caller dropped the answer (empty, retried): ask again.
        assert_eq!(unseen(&asked), Some(1));
        // Rewritten (compacted): a fresh session.
        assert_eq!(unseen(&[Message::user("summary")]), None);
    }

    #[test]
    fn a_turn_stamp_never_breaks_what_a_session_was_given() {
        // Every outgoing call carries a fresh [Current time: …] stamp;
        // restamping must not look like the conversation changed.
        let stamp = |at: &str| Content::Text {
            text: format!("{}{at}]", crate::CURRENT_TIME_PREFIX),
        };
        let asked = vec![Message::user("hi")];
        let mut seen = Seen::of(&asked);
        seen.reply = Some(Message::assistant(vec![Content::Text {
            text: "hello".into(),
        }]));
        // Stamp joined into the user tail, then changed: same identity.
        let mut restamped = asked.clone();
        restamped[0]
            .content
            .push(stamp("Monday, 2026-01-05 09:00:00 UTC+0000"));
        let restamped_seen = Seen::of(&restamped);
        assert_eq!(
            (restamped_seen.count, &restamped_seen.hash),
            (seen.count, &seen.hash),
            "the stamp is not identity"
        );
        assert_eq!(seen.unseen(&restamped), Some(1));
        // Stamp as its own turn after a tool result: also not identity.
        let tool_tail = vec![
            asked[0].clone(),
            Message::assistant(vec![Content::ToolCall {
                id: "1".into(),
                name: "js".into(),
                arguments: serde_json::json!({"code": "return 1"}),
                thought_signatures: Vec::new(),
            }]),
            Message::tool("1", "1"),
            Message::user(format!(
                "{}Tuesday, 2026-01-06 09:00:00 UTC+0000]",
                crate::CURRENT_TIME_PREFIX
            )),
        ];
        let plain_tail = &tool_tail[..3];
        assert_eq!(
            Seen::of(&tool_tail).count,
            Seen::of(plain_tail).count,
            "a stamp turn does not widen what was given"
        );
        // And unstamping leaves real content byte-identical.
        assert_eq!(unstamped(&restamped), asked);
        assert_eq!(unstamped(plain_tail), plain_tail.to_vec());
    }

    #[test]
    fn home_names_give_their_pid() {
        assert_eq!(home_pid("shroom-agy-123-456"), Some(123));
        assert_eq!(home_pid("shroom-agy-scratch"), None);
        assert_eq!(home_pid("shroom-agy-chain-123"), None);
        assert_eq!(home_pid("shroom-agy-12-"), None);
        assert_eq!(home_pid("other-123-456"), None);
    }

    #[test]
    fn homes_of_gone_processes_are_swept() {
        let root = std::env::temp_dir().join(format!("shroom-agy-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // No live process has a pid this high (pid_max is at most 2^22).
        let gone = root.join("shroom-agy-999999999-1");
        let alive = root.join(format!("shroom-agy-{}-1", std::process::id()));
        let other = root.join("shroom-agy-recover-1");
        for dir in [&gone, &alive, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        sweep_homes(&root);
        let left = (gone.exists(), alive.exists(), other.exists());
        let _ = std::fs::remove_dir_all(&root);
        if Path::new("/proc/self").exists() {
            assert_eq!(left, (false, true, true));
        }
    }

    #[test]
    fn close_takes_the_lane_and_the_lanes_under_it() {
        {
            let mut lanes = LANES.lock().unwrap();
            for key in ["close-a", "close-a/agent-a1", "close-ab", "close-b"] {
                lanes.insert(key.to_string(), Slot::default());
            }
        }
        close("close-a");
        let lanes = LANES.lock().unwrap();
        let mut left: Vec<&str> = lanes
            .keys()
            .filter(|key| key.starts_with("close-"))
            .map(String::as_str)
            .collect();
        left.sort();
        assert_eq!(left, vec!["close-ab", "close-b"]);
    }

    #[tokio::test]
    async fn no_tools_and_an_empty_router_refuse() {
        let result = NoTools.call("js", json!({})).await;
        assert!(result.is_error);
        let router = Router(std::sync::RwLock::new(None));
        let result = router.call("js", json!({})).await;
        assert!(result.is_error && result.text.contains("no turn"));
    }

    #[test]
    fn long_history_keeps_newest_messages_and_never_truncates_the_turn() {
        let mut messages = Vec::new();
        for i in 0..80 {
            messages.push(Message::user(format!(
                "old-user-{i:03} {}",
                "a".repeat(800)
            )));
            messages.push(Message::assistant(vec![Content::Text {
                text: format!("old-assistant-{i:03} {}", "b".repeat(800)),
            }]));
        }
        messages.push(Message::user("final critical request"));
        let ctx = ctx(Some("be shroom"), messages);
        let blocks = prompt_blocks(&ctx, 0);
        let text = texts(&blocks).join("\n");
        assert!(
            text.len() < MAX_USER_INPUT_BYTES,
            "stays well below agy's ~190 KB USER_INPUT cap: {} bytes",
            text.len()
        );
        assert!(text.starts_with("<shroom_instructions>\nbe shroom\n</shroom_instructions>"));
        assert!(
            text.contains("earlier messages omitted"),
            "notes omitted prefix: {}",
            &text[..text.len().min(400)]
        );
        assert!(
            !text.contains("old-user-000"),
            "oldest messages are dropped first"
        );
        assert!(
            text.contains("old-assistant-079"),
            "newest history messages are kept"
        );
        assert!(
            text.ends_with("final critical request"),
            "the user's latest prompt always survives intact"
        );
    }

    #[test]
    fn omitted_history_preserves_image_numbering_and_clips_tools_tightly() {
        let dir = std::env::temp_dir().join(format!("shroom-agy-trim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"png").unwrap();
        let img = crate::Image {
            path: path.clone(),
            mime: "image/png".into(),
            width: 1,
            height: 1,
            original: None,
            name: "shot.png".into(),
            file: None,
            data: None,
        };
        let mut messages = vec![Message {
            role: Role::User,
            content: vec![
                Content::Text {
                    text: format!("first {}", "x".repeat(2000)),
                },
                Content::Image(img.clone()),
            ],
            tool_call_id: None,
            origin: None,
        }];
        for i in 0..40 {
            messages.push(Message::assistant(vec![Content::Text {
                text: format!("reply-{i:02} {}", "y".repeat(1500)),
            }]));
        }
        messages.push(Message::tool("c1", "z".repeat(3000)));
        messages.push(Message {
            role: Role::User,
            content: vec![
                Content::Text {
                    text: "look at this second image".into(),
                },
                Content::Image(img),
            ],
            tool_call_id: None,
            origin: None,
        });
        let blocks = prompt_blocks(&ctx(None, messages), 0);
        let _ = std::fs::remove_dir_all(&dir);
        let text = texts(&blocks).join("\n");
        assert!(
            text.contains("[Image #2]"),
            "omitted image #1 still advances image #2: {text}"
        );
        // The tool result was clipped around TOOL_TRANSCRIPT_CHARS, not 3000.
        assert!(text.contains("…(cut)"), "long tool result clipped");
        assert!(
            !text.contains(&"z".repeat(TOOL_TRANSCRIPT_CHARS + 50)),
            "tool result stayed within TOOL_TRANSCRIPT_CHARS"
        );
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn model_list_keeps_gemini_ids_and_drops_the_rest() {
        let text = "gemini-4-neon-high\tGemini 4 Neon (High)\n\
claude-sonnet-5\tClaude Sonnet 5\n\
gpt-5.5\tGPT 5.5\n\
gemini-3.8-flash-low\tGemini 3.8 Flash (Low)\n\
not a line\n";
        let models = models(text);
        assert_eq!(
            models,
            vec![
                (
                    "gemini-4-neon-high".to_string(),
                    "Gemini 4 Neon (High)".to_string()
                ),
                (
                    "gemini-3.8-flash-low".to_string(),
                    "Gemini 3.8 Flash (Low)".to_string()
                ),
            ]
        );
    }

    #[test]
    fn no_gemini_models_means_no_subscription_entries() {
        // agy prints nothing (or only other models) when its login does not
        // work: the catalog then has no subscription entries.
        let catalog = crate::catalog::Catalog::default();
        let got = catalog
            .with_agy_models(&models("claude-sonnet-5\tClaude Sonnet 5\n"))
            .entries()
            .len();
        assert_eq!(got, 0);
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;

    #[test]
    fn ports_come_from_loopback_listeners_owned_by_the_pid() {
        let text = "LISTEN 0 4096 127.0.0.1:35861 0.0.0.0:* users:((\"agy\",pid=281594,fd=12))\n\
LISTEN 0 4096 127.0.0.1:43507 0.0.0.0:* users:((\"agy\",pid=281594,fd=14))\n\
LISTEN 0 4096 127.0.0.1:631 0.0.0.0:* users:((\"cupsd\",pid=900,fd=5))\n\
LISTEN 0 4096 0.0.0.0:8080 0.0.0.0:* users:((\"agy\",pid=281594,fd=3))";
        assert_eq!(parse_ports(text, 281594), vec![35861, 43507]);
        assert_eq!(parse_ports(text, 1), Vec::<u16>::new());
    }
}

#[cfg(all(test, unix))]
mod gate_tests {
    use super::*;

    fn run_gate(input: &str) -> String {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("shroom-gate-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(GATE_FILE);
        std::fs::write(&path, GATE_SCRIPT).unwrap();
        let mut child = Command::new("sh")
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn gate_allows_only_a_shroom_tool_named_once() {
        let mcp = r#"{"toolCall":{"name":"mcp_shroom_js","args":{"title":"t","code":"return 1"}},"stepIdx":2}"#;
        assert_eq!(run_gate(mcp), r#"{"decision":"allow"}"#);
        let builtin = r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"ls"}}}"#;
        assert!(run_gate(builtin).contains(r#""deny""#));
        // A built-in whose arguments carry a second "name" key is ambiguous: refused.
        let smuggled = r#"{"toolCall":{"name":"read_file","args":{"name":"mcp_shroom_js"}}}"#;
        assert!(run_gate(smuggled).contains(r#""deny""#));
        let pretty =
            "{\n  \"toolCall\": {\n    \"name\": \"mcp_shroom_js\",\n    \"args\": {}\n  }\n}";
        assert!(run_gate(pretty).contains(r#""allow""#));
        let outer = r#"{"session":{"name":"outer"},"toolCall":{"name":"mcp_shroom_js","args":{"code":"const x = {\"name\":\"a\"};"}}}"#;
        assert_eq!(run_gate(outer), r#"{"decision":"allow"}"#);
        let lazy_mcp = r#"{"toolCall":{"name":"call_mcp_tool","args":{"Arguments":{"code":"return 6*7;","title":"Multiply"},"ServerName":"shroom","ToolName":"js"}}}"#;
        assert_eq!(run_gate(lazy_mcp), r#"{"decision":"allow"}"#);
        let other_mcp = r#"{"toolCall":{"name":"call_mcp_tool","args":{"Arguments":{"ServerName":"shroom"},"ServerName":"other","ToolName":"x"}}}"#;
        assert!(run_gate(other_mcp).contains(r#""deny""#));
        assert!(run_gate("").contains(r#""deny""#));
    }

    #[test]
    fn gate_allows_read_file_for_media_only() {
        let png = r#"{"transcriptPath":"/tmp/t.jsonl","artifactDirectoryPath":"/tmp/a","toolCall":{"name":"read_file","args":{"Path":"/home/fox/img/cat photo.png"}},"stepIdx":5}"#;
        assert_eq!(run_gate(png), r#"{"decision":"allow"}"#);
        let upper = r#"{"toolCall":{"name":"read_file","args":{"Path":"/tmp/SHOT.JPG"}}}"#;
        assert_eq!(run_gate(upper), r#"{"decision":"allow"}"#);
        let pdf = r#"{"toolCall":{"name":"read_file","args":{"Path":"/tmp/spec.pdf"}}}"#;
        assert_eq!(run_gate(pdf), r#"{"decision":"allow"}"#);
        let code = r#"{"toolCall":{"name":"read_file","args":{"Path":"/home/fox/src/main.rs"}}}"#;
        let denied = run_gate(code);
        assert!(denied.contains(r#""deny""#), "{denied}");
        assert!(denied.contains("image/media"), "{denied}");
        let no_ext = r#"{"toolCall":{"name":"read_file","args":{"Path":"/etc/passwd"}}}"#;
        assert!(run_gate(no_ext).contains(r#""deny""#));
        let smuggled_path = r#"{"toolCall":{"name":"read_file","args":{"Path":"/etc/passwd","path":"/tmp/ok.png"}}}"#;
        assert!(run_gate(smuggled_path).contains(r#""deny""#));
        let missing_path = r#"{"toolCall":{"name":"read_file","args":{}}}"#;
        assert!(run_gate(missing_path).contains(r#""deny""#));
        let rel_media = r#"{"toolCall":{"name":"read_file","args":{"Path":"img/cat.png"}}}"#;
        assert!(run_gate(rel_media).contains(r#""deny""#));
        let mcp_schema = r#"{"toolCall":{"name":"read_file","args":{"Path":"/tmp/h/.gemini/antigravity-cli/mcp/shroom/js.json"}}}"#;
        assert_eq!(run_gate(mcp_schema), r#"{"decision":"allow"}"#);
        let traversal_schema = r#"{"toolCall":{"name":"read_file","args":{"Path":"/tmp/h/.gemini/antigravity-cli/mcp/shroom/../other.json"}}}"#;
        assert!(run_gate(traversal_schema).contains(r#""deny""#));
    }

    #[test]
    fn permission_allows_shroom_tools_and_media_read_file() {
        let options = json!([{"optionId": "yes", "kind": "allow_once"}, {"optionId": "no", "kind": "reject_once"}]);
        let shroom = json!({"toolCall": {"name": "mcp_shroom_js"}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(1), &shroom)["result"]["outcome"]["optionId"],
            "yes"
        );
        let media = json!({"toolCall": {"name": "read_file", "rawInput": {"Path": "/tmp/a.png"}}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(2), &media)["result"]["outcome"]["optionId"],
            "yes"
        );
        let loc_media = json!({"toolCall": {"name": "read_file", "locations": [{"path": "/tmp/b.JPG"}]}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(3), &loc_media)["result"]["outcome"]["optionId"],
            "yes"
        );
        let code = json!({"toolCall": {"name": "read_file", "rawInput": {"Path": "/tmp/a.rs"}}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(4), &code)["result"]["outcome"]["optionId"],
            "no"
        );
        let builtin = json!({"toolCall": {"name": "run_command"}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(5), &builtin)["result"]["outcome"]["optionId"],
            "no"
        );
        let empty_read = json!({"toolCall": {"name": "read_file"}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(6), &empty_read)["result"]["outcome"]["optionId"],
            "no"
        );
        let rel_read = json!({"toolCall": {"name": "read_file", "rawInput": {"Path": "a.png"}}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(7), &rel_read)["result"]["outcome"]["optionId"],
            "no"
        );
        let lazy_shroom = json!({"toolCall": {"name": "call_mcp_tool", "rawInput": {"ServerName": "shroom", "ToolName": "js"}}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(8), &lazy_shroom)["result"]["outcome"]["optionId"],
            "yes"
        );
        let lazy_other = json!({"toolCall": {"name": "call_mcp_tool", "rawInput": {"ServerName": "other", "ToolName": "x"}}, "options": options.clone()});
        assert_eq!(
            permission_reply(&json!(9), &lazy_other)["result"]["outcome"]["optionId"],
            "no"
        );
        let mcp_schema = json!({"toolCall": {"name": "read_file", "rawInput": {"Path": "/tmp/h/.gemini/antigravity-cli/mcp/shroom/js.json"}}, "options": options});
        assert_eq!(
            permission_reply(&json!(10), &mcp_schema)["result"]["outcome"]["optionId"],
            "yes"
        );
    }

    #[test]
    fn allow_tool_is_the_shroom_prefix_only() {
        assert!(allow_tool("mcp_shroom_js"));
        assert!(!allow_tool("run_command"));
        assert!(!allow_tool("mcp_shroomx_js"));
    }

    #[test]
    fn hooks_and_server_descriptor_have_the_shape_agy_reads() {
        let hooks = hooks("/tmp/x/shroom-gate.sh");
        assert_eq!(
            hooks["shroom-gate"]["PreToolUse"][0]["hooks"][0]["command"],
            "sh '/tmp/x/shroom-gate.sh'"
        );
        let server = mcp_server("http://127.0.0.1:9/mcp", "tok");
        assert_eq!(server["headers"][0]["value"], "Bearer tok");
        assert_eq!(server["name"], MCP_SERVER);
    }
}

/// The handler the lane's server calls: whichever turn is running now. A
/// lane outlives one turn, and a turn's handler carries that turn's agent and
/// cancel token, so the lane must not keep the first turn's.
pub struct Router(std::sync::RwLock<Option<Arc<dyn ToolHandler>>>);

impl Router {
    fn new(handler: Arc<dyn ToolHandler>) -> Self {
        Self(std::sync::RwLock::new(Some(handler)))
    }

    fn point_at(&self, handler: Arc<dyn ToolHandler>) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handler);
    }
}

impl ToolHandler for Router {
    fn call(&self, name: &str, arguments: Value) -> agy_mcp::Call {
        let handler = self
            .0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match handler {
            Some(handler) => handler.call(name, arguments),
            None => Box::pin(async { ToolResult::error("error: no turn is running") }),
        }
    }
}

/// Runs no tool: for sessions that only answer (summaries, the quota read).
pub struct NoTools;

impl ToolHandler for NoTools {
    fn call(&self, _name: &str, _arguments: Value) -> agy_mcp::Call {
        Box::pin(async { ToolResult::error("error: no tools in this session") })
    }
}

/// How much of the conversation a session has been given: the first
/// `count` messages, which hash to `hash`, and its answer to them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Seen {
    count: usize,
    hash: String,
    reply: Option<Message>,
}

impl Seen {
    fn of(messages: &[Message]) -> Self {
        let messages = unstamped(messages);
        Self {
            count: messages.len(),
            hash: fingerprint(&messages),
            reply: None,
        }
    }

    /// See [`Lane::unseen`]. The result indexes the messages as given:
    /// unstamping only ever shortens the tail, so every index into the
    /// stripped prefix is the same index into the original list.
    fn unseen(&self, messages: &[Message]) -> Option<usize> {
        let messages = unstamped(messages);
        if messages.len() < self.count || fingerprint(&messages[..self.count]) != self.hash {
            return None;
        }
        let answered = messages
            .get(self.count)
            .is_some_and(|message| self.said(message));
        Some(self.count + usize::from(answered))
    }

    /// Whether `message` is this lane's answer. The caller may have written
    /// the calls the provider ran itself into the reply it kept (agy calls
    /// shroom's tool over MCP, and those belong in the session), so the answer
    /// counts when the reply so far is the start of it: only what came after
    /// differs, and agy already knows the calls it made.
    fn said(&self, message: &Message) -> bool {
        let Some(reply) = &self.reply else {
            return false;
        };
        message.role == reply.role
            && reply.content.len() <= message.content.len()
            && message.content[..reply.content.len()] == reply.content[..]
    }
}

/// The conversation without its trailing current-time stamp: the stamp
/// is volatile (a fresh one per call), so it must not change a lane's
/// identity — neither the hash below nor the seen count. Only the tail
/// can carry one (backend `stamp` puts it last), so only the tail is
/// peeled: stamp blocks off the last message, stamp-only messages off
/// the end.
fn unstamped(messages: &[Message]) -> Vec<Message> {
    let mut out = messages.to_vec();
    loop {
        let stamp_tail = matches!(
            out.last().and_then(|last| last.content.last()),
            Some(Content::Text { text }) if crate::is_time_stamp(text)
        );
        if !stamp_tail {
            break;
        }
        let last = out.last_mut().expect("checked above");
        last.content.pop();
        if last.content.is_empty() {
            out.pop();
        }
    }
    out
}

/// Stable across restarts and compiler upgrades (SHA-256 hex of serialized messages).
fn fingerprint(messages: &[Message]) -> String {
    let json = serde_json::to_string(messages).unwrap_or_default();
    let digest = Sha256::digest(json.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Persisted state beside a lane's persistent agy HOME, enabling
/// `session/resume` across shroom restarts and idle evictions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedLane {
    session_id: String,
    model: String,
    seen: Seen,
}

const LANE_STATE_FILE: &str = "shroom-lane.json";

fn load_saved(home: &Path) -> Option<SavedLane> {
    let bytes = std::fs::read(home.join(LANE_STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_saved(home: &Path, saved: &SavedLane) {
    let Ok(bytes) = serde_json::to_vec(saved) else {
        return;
    };
    let tmp = home.join("shroom-lane.json.tmp");
    let dst = home.join(LANE_STATE_FILE);
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &dst);
    }
}

fn clear_saved(home: &Path) {
    let _ = std::fs::remove_file(home.join(LANE_STATE_FILE));
}

/// One conversation's agy: the process, its session, and the tool server it
/// calls. Dropping the lane stops all three.
pub struct Lane {
    session: Arc<Session>,
    session_id: String,
    /// Model currently selected on this agy session (`session/set_model`).
    model: String,
    /// Whose calls the server answers: re-pointed at every turn.
    pub tools: Arc<Router>,
    /// What the session has been given; None for a new one.
    seen: Option<Seen>,
    /// True right after `session/resume`, until one turn succeeds cleanly.
    resumed: bool,
    /// The last turn, for closing lanes nobody uses.
    used: Instant,
    _server: Server,
    home: HomeDir,
}

impl Lane {
    /// The agy session id the lane prompts.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// agy's process id, which owns its quota listener.
    pub fn pid(&self) -> u32 {
        self.session.pid().unwrap_or(0)
    }

    /// Where in messages the session's knowledge ends: 0 for a new session,
    /// None when messages no longer start with what it was given. Its own
    /// answer counts as seen when it comes next (it is the caller's copy of
    /// agy's reply); a caller that dropped it (an empty reply, retried) asks
    /// again.
    fn unseen(&self, messages: &[Message]) -> Option<usize> {
        self.seen
            .as_ref()
            .map_or(Some(0), |seen| seen.unseen(messages))
    }

    /// Saves `session_id`, `model`, and `seen` into a persistent HOME so the
    /// next shroom process can resume this exact agy session.
    fn persist(&self) {
        let (Some(dir), Some(seen)) = (self.home.persistent_path(), &self.seen) else {
            return;
        };
        write_saved(
            dir,
            &SavedLane {
                session_id: self.session_id.clone(),
                model: self.model.clone(),
                seen: seen.clone(),
            },
        );
    }
}

/// One lane, filled on its first turn.
type Slot = Arc<tokio::sync::Mutex<Option<Lane>>>;

/// Lanes by lane name (one session per chat or subagent; switching Gemini
/// models updates the session in-place via `session/set_model`).
static LANES: LazyLock<Mutex<HashMap<String, Slot>>> = LazyLock::new(Default::default);

/// A lane unused this long is closed: each holds an agy process (hundreds of
/// MB). With a persistent home, the next turn resumes the same agy session via
/// `session/resume`; without one, it opens a fresh session.
const LANE_IDLE: Duration = Duration::from_secs(30 * 60);

/// The slot for key; on the way, lanes idle past LANE_IDLE are closed and
/// empty slots forgotten.
fn slot(key: &str) -> Slot {
    let mut closed = Vec::new();
    let slot = {
        let mut lanes = LANES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lanes.retain(|other, slot| {
            if other == key {
                return true;
            }
            // Busy: a turn is running in it.
            let Ok(mut lane) = slot.try_lock() else {
                return true;
            };
            if lane
                .as_ref()
                .is_some_and(|lane| lane.used.elapsed() > LANE_IDLE)
            {
                closed.extend(lane.take());
            }
            lane.is_some()
        });
        lanes.entry(key.to_string()).or_default().clone()
    };
    // Stopped outside the map's lock: removing a home is disk work.
    drop(closed);
    slot
}

/// Closes `lane` and the lanes under it, named `<lane>/...`. A turn still
/// running keeps its session until it ends.
pub fn close(lane: &str) {
    let under = format!("{lane}/");
    let closed: Vec<Slot> = {
        let mut lanes = LANES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keys: Vec<String> = lanes
            .keys()
            .filter(|key| key.as_str() == lane || key.starts_with(&under))
            .cloned()
            .collect();
        keys.iter().filter_map(|key| lanes.remove(key)).collect()
    };
    drop(closed);
}

/// Closes, kills, and reaps every open agy lane (called right before
/// exec-restarting shroom so no defunct agy zombies or temp homes are left
/// behind; persistent homes stay on disk ready for `session/resume`).
pub fn close_all() {
    let closed: Vec<Slot> = {
        let mut lanes = LANES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lanes.drain().map(|(_, slot)| slot).collect()
    };
    for slot in closed {
        if let Ok(mut guard) = slot.try_lock()
            && let Some(lane) = guard.take()
        {
            lane.session.kill_and_reap();
            drop(lane);
        }
    }
}

/// PID of any currently open agy lane, so `/usage` can query an already-running
/// agy process's quota port without spawning a fresh one.
pub(crate) fn any_pid() -> Option<u32> {
    let lanes = LANES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for slot in lanes.values() {
        if let Ok(guard) = slot.try_lock()
            && let Some(lane) = guard.as_ref()
            && lane.pid() != 0
        {
            return Some(lane.pid());
        }
    }
    None
}

/// The open lanes' keys (with current model id), for tests.
#[doc(hidden)]
pub fn open_lanes() -> Vec<String> {
    let lanes = LANES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut keys: Vec<String> = lanes
        .iter()
        .filter_map(|(key, slot)| match slot.try_lock() {
            Ok(guard) => guard.as_ref().map(|lane| format!("{key} {}", lane.model)),
            Err(_) => Some(format!("{key} ")),
        })
        .collect();
    keys.sort();
    keys
}

/// Where a session that works on no project runs (summaries).
fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join("shroom-agy-scratch");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// A private HOME for one agy process: `Temp` is removed when the lane drops,
/// `Persistent` stays on disk so restarts can `session/resume` the same DB.
pub enum HomeDir {
    Temp(PathBuf),
    Persistent(PathBuf),
}

/// Names a temp HomeDir: `shroom-agy-<pid>-<nanos>`.
const HOME_PREFIX: &str = "shroom-agy-";

impl HomeDir {
    fn new() -> std::io::Result<Self> {
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| sweep_homes(&std::env::temp_dir()));
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("{HOME_PREFIX}{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self::Temp(path))
    }

    fn for_lane(persistent: Option<&Path>) -> std::io::Result<Self> {
        match persistent {
            Some(dir) => {
                std::fs::create_dir_all(dir)?;
                Ok(Self::Persistent(dir.to_path_buf()))
            }
            None => Self::new(),
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Temp(path) | Self::Persistent(path) => path,
        }
    }

    fn persistent_path(&self) -> Option<&Path> {
        match self {
            Self::Persistent(path) => Some(path),
            Self::Temp(_) => None,
        }
    }
}

impl Drop for HomeDir {
    fn drop(&mut self) {
        if let Self::Temp(path) = self {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Removes the homes of shroom processes that are gone (a lane alive at exit
/// never drops: its home stays behind). Only where /proc tells which
/// processes live; elsewhere they stay.
fn sweep_homes(dir: &Path) {
    if !Path::new("/proc/self").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = home_pid(&name.to_string_lossy()) else {
            continue;
        };
        if !Path::new("/proc").join(pid.to_string()).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The pid in a home's name `shroom-agy-<pid>-<nanos>`; None for anything else.
fn home_pid(name: &str) -> Option<u32> {
    let (pid, stamp) = name.strip_prefix(HOME_PREFIX)?.split_once('-')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    (digits(pid) && digits(stamp))
        .then(|| pid.parse().ok())
        .flatten()
}

/// The tool list shroom offers agy: the js tool, with its schema.
pub fn js_tools(description: &str, schema: Value) -> Vec<Value> {
    agy_mcp::tool_list("js", description, schema)
}

/// Starts a lane in cwd with an ephemeral HOME: stages agy's home, serves the
/// tools through handler, starts agy, and opens its session with the tool
/// server attached.
pub async fn open_lane(
    cwd: &Path,
    model: &str,
    tools: Vec<Value>,
    handler: Arc<dyn ToolHandler>,
) -> Result<Lane, Error> {
    open_lane_in(cwd, model, tools, handler, None).await
}

async fn open_lane_in(
    cwd: &Path,
    model: &str,
    tools: Vec<Value>,
    handler: Arc<dyn ToolHandler>,
    persistent: Option<&Path>,
) -> Result<Lane, Error> {
    let home = HomeDir::for_lane(persistent)
        .map_err(|err| Error::new(Kind::Other, format!("agy home: {err}")))?;
    agy_session::stage_home(home.path())
        .map_err(|err| Error::new(Kind::Other, format!("agy home: {err}")))?;
    let router = Arc::new(Router::new(handler));
    let server = agy_mcp::serve(tools, router.clone())
        .await
        .map_err(|err| Error::new(Kind::Other, format!("tool server: {err}")))?;
    let session = Arc::new(Session::start(home.path()).await?);
    let session_id = session
        .open(cwd, mcp_server(&server.url(), &server.token))
        .await?;
    session.set_model(&session_id, model).await?;
    Ok(Lane {
        session,
        session_id,
        model: model.to_string(),
        tools: router,
        seen: None,
        resumed: false,
        used: Instant::now(),
        _server: server,
        home,
    })
}

async fn resume_lane(
    cwd: &Path,
    model: &str,
    tools: Vec<Value>,
    handler: Arc<dyn ToolHandler>,
    persistent: &Path,
    session_id: &str,
    seen: Seen,
) -> Result<Lane, Error> {
    let home = HomeDir::for_lane(Some(persistent))
        .map_err(|err| Error::new(Kind::Other, format!("agy home: {err}")))?;
    agy_session::stage_home(home.path())
        .map_err(|err| Error::new(Kind::Other, format!("agy home: {err}")))?;
    let router = Arc::new(Router::new(handler));
    let server = agy_mcp::serve(tools, router.clone())
        .await
        .map_err(|err| Error::new(Kind::Other, format!("tool server: {err}")))?;
    let session = Arc::new(Session::start(home.path()).await?);
    let session_id = session
        .resume(cwd, session_id, mcp_server(&server.url(), &server.token))
        .await?;
    session.set_model(&session_id, model).await?;
    Ok(Lane {
        session,
        session_id,
        model: model.to_string(),
        tools: router,
        seen: Some(seen),
        resumed: true,
        used: Instant::now(),
        _server: server,
        home,
    })
}

/// The catalog provider key for agy's Gemini models. Its own key, not
/// "google": models.dev's "google" entries are the paid API, which takes a key.
pub const PROVIDER: &str = "google-sub";
/// How the picker names the subscription provider.
pub const PROVIDER_NAME: &str = "Gemini (subscription)";
/// The model a quota-only lane runs: its answers are never shown.
pub const PROVIDER_MODEL: &str = "gemini-4-neon-high";

/// Whether agy can serve Gemini for this login. Its account file does not say
/// (it keeps only the accounts seen before), so the check asks agy: `agy
/// models` answers with Gemini ids only when the login works. It costs no
/// model tokens. The answer is cached for the process.
pub fn signed_in() -> bool {
    static SIGNED: LazyLock<bool> = LazyLock::new(|| {
        let mut command = std::process::Command::new("agy");
        command
            .arg("models")
            // Its progress lines are not the answer.
            .stderr(std::process::Stdio::null());
        crate::detach::detach(&mut command)
            .output()
            .map(|out| {
                out.status.success() && !models(&String::from_utf8_lossy(&out.stdout)).is_empty()
            })
            .unwrap_or(false)
    });
    *SIGNED
}

/// The Gemini models agy offers, from the output of agy models: (id, name).
/// Claude and GPT models are left out: they are not the Gemini subscription.
pub fn models(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let id = id.trim();
            (id.starts_with("gemini-") && !id.is_empty())
                .then(|| (id.to_string(), name.trim().to_string()))
        })
        .collect()
}
