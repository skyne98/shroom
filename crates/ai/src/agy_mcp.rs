//! Shroom's own tools for agy, served as a loopback MCP server over HTTP. agy
//! calls the js tool here and gets the program's output back. Every request
//! carries one bearer token, so only the agy process started with it can reach
//! the server.
//!
//! The server knows nothing about programs: the caller supplies a ToolHandler
//! that runs a call and returns its result.

use std::future::Future;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// Largest request head and body accepted. A program is a few KB.
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;

/// What one tool call gives agy: text, whether the call failed, and the
/// images it showed (mime type and base64 data).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
    pub images: Vec<(String, String)>,
}

impl ToolResult {
    /// A call that worked and returned text.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// A call that failed, with why.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            images: Vec::new(),
        }
    }

    /// The MCP `tools/call` result: the text, then one block per image.
    fn to_mcp(&self) -> Value {
        let mut content = vec![json!({"type": "text", "text": self.text})];
        content.extend(
            self.images
                .iter()
                .map(|(mime, data)| json!({"type": "image", "data": data, "mimeType": mime})),
        );
        json!({"content": content, "isError": self.is_error})
    }
}

/// The boxed future a [`ToolHandler`] returns.
pub type Call = Pin<Box<dyn Future<Output = ToolResult> + Send>>;

/// Runs one tool call and returns what agy shows the model.
pub trait ToolHandler: Send + Sync {
    /// name is the bare tool name (js); arguments is the object agy sent.
    fn call(&self, name: &str, arguments: Value) -> Call;
}

/// The JSON-RPC answer to one MCP message. None for a notification, which
/// gets an empty 202.
pub async fn answer(
    message: &Value,
    tools: &[Value],
    handler: &Arc<dyn ToolHandler>,
) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-03-26")),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "shroom", "version": env!("CARGO_PKG_VERSION")},
        }),
        "server/discover" | "ping" => json!({}),
        "tools/list" => json!({"tools": tools}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let offered = tools
                .iter()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some(name));
            if !offered {
                return Some(error(&id, -32602, "unknown tool"));
            }
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            handler.call(name, arguments).await.to_mcp()
        }
        _ => return Some(error(&id, -32601, "method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The tool list shroom offers agy.
pub fn tool_list(name: &str, description: &str, schema: Value) -> Vec<Value> {
    vec![json!({"name": name, "description": description, "inputSchema": schema})]
}

/// A running tool server. Dropping it stops it and aborts active calls.
pub struct Server {
    port: u16,
    /// The bearer token agy must send.
    pub token: String,
    stop: tokio::sync::watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Server {
    /// Where agy posts its MCP requests.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

/// Starts the server on a free loopback port.
pub async fn serve(tools: Vec<Value>, handler: Arc<dyn ToolHandler>) -> io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = token()?;
    let expect = format!("Bearer {token}");
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (tools, handler, expect, stop) =
                (tools.clone(), handler.clone(), expect.clone(), rx.clone());
            tokio::spawn(async move {
                let _ = connection(stream, &expect, &tools, &handler, stop).await;
            });
        }
    });
    Ok(Server {
        port,
        token,
        stop,
        task,
    })
}

/// 32 random bytes from the OS, as URL-safe base64.
fn token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

async fn wait_stop(stop: &mut tokio::sync::watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn connection(
    mut stream: TcpStream,
    expect: &str,
    tools: &[Value],
    handler: &Arc<dyn ToolHandler>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    let mut raw = Vec::new();
    let head_end = loop {
        if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        if raw.len() > MAX_HEAD {
            return respond(&mut stream, 431, None).await;
        }
        if !fill(&mut stream, &mut raw).await? {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let method = lines
        .next()
        .unwrap_or("")
        .split(' ')
        .next()
        .unwrap_or("")
        .to_string();
    let mut length = 0usize;
    let mut auth = String::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap_or(usize::MAX),
                "authorization" => auth = value.to_string(),
                _ => {}
            }
        }
    }
    if length > MAX_BODY {
        return respond(&mut stream, 413, None).await;
    }
    // Read the whole body before answering, so the reply is not cut off by a reset.
    while raw.len() < head_end + length {
        if !fill(&mut stream, &mut raw).await? {
            return Ok(());
        }
    }
    if auth != expect {
        return respond(&mut stream, 401, None).await;
    }
    if method != "POST" {
        return respond(&mut stream, 405, None).await;
    }
    let message: Value = match serde_json::from_slice::<Value>(&raw[head_end..head_end + length]) {
        Ok(message) if !message.is_array() => message,
        _ => return respond(&mut stream, 400, None).await,
    };
    let reply = tokio::select! {
        _ = wait_stop(&mut stop) => return Ok(()),
        reply = answer(&message, tools, handler) => reply,
    };
    match reply {
        None => respond(&mut stream, 202, None).await,
        Some(reply) => respond(&mut stream, 200, Some(reply)).await,
    }
}

async fn fill(stream: &mut TcpStream, raw: &mut Vec<u8>) -> io::Result<bool> {
    let mut chunk = [0u8; 8192];
    let read = stream.read(&mut chunk).await?;
    raw.extend_from_slice(&chunk[..read]);
    Ok(read > 0)
}

async fn respond(stream: &mut TcpStream, status: u16, body: Option<Value>) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    };
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl ToolHandler for Echo {
        fn call(&self, name: &str, arguments: Value) -> Call {
            let code = arguments.get("code").and_then(Value::as_str).unwrap_or("");
            let result = match code {
                "throw" => ToolResult::error("Error: thrown"),
                "show" => ToolResult {
                    text: "[Image #1] dot.png".into(),
                    is_error: false,
                    images: vec![("image/png".into(), "iVBORw0KGgo=".into())],
                },
                code => ToolResult::text(format!("{name}:{code}")),
            };
            Box::pin(async move { result })
        }
    }

    fn handler() -> Arc<dyn ToolHandler> {
        Arc::new(Echo)
    }

    fn tools() -> Vec<Value> {
        tool_list("js", "Run a program.", json!({"type": "object"}))
    }

    #[tokio::test]
    async fn initialize_names_the_server() {
        let message =
            json!({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}});
        let reply = answer(&message, &[], &handler()).await.unwrap();
        assert_eq!(reply["result"]["serverInfo"]["name"], "shroom");
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
    }

    #[tokio::test]
    async fn tools_list_returns_the_js_tool() {
        let reply = answer(
            &json!({"id": 2, "method": "tools/list"}),
            &tools(),
            &handler(),
        )
        .await
        .unwrap();
        assert_eq!(reply["result"]["tools"][0]["name"], "js");
    }

    #[tokio::test]
    async fn tools_call_returns_the_handler_text() {
        let message = json!({"id": 3, "method": "tools/call", "params": {"name": "js", "arguments": {"code": "return 1"}}});
        let reply = answer(&message, &tools(), &handler()).await.unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "js:return 1");
        assert_eq!(reply["result"]["isError"], false);
    }

    #[tokio::test]
    async fn a_failed_call_is_an_error_result() {
        let message = json!({"id": 3, "method": "tools/call", "params": {"name": "js", "arguments": {"code": "throw"}}});
        let reply = answer(&message, &tools(), &handler()).await.unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "Error: thrown");
        assert_eq!(reply["result"]["isError"], true);
    }

    #[tokio::test]
    async fn shown_images_follow_the_text() {
        let message = json!({"id": 3, "method": "tools/call", "params": {"name": "js", "arguments": {"code": "show"}}});
        let reply = answer(&message, &tools(), &handler()).await.unwrap();
        let content = &reply["result"]["content"];
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        assert_eq!(content[1]["data"], "iVBORw0KGgo=");
    }

    #[tokio::test]
    async fn tools_call_refuses_a_tool_that_is_not_offered() {
        let message = json!({"id": 4, "method": "tools/call", "params": {"name": "run_command", "arguments": {}}});
        let reply = answer(&message, &tools(), &handler()).await.unwrap();
        assert_eq!(reply["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn notifications_get_no_answer_and_unknown_methods_error() {
        assert!(
            answer(
                &json!({"method": "notifications/initialized"}),
                &[],
                &handler()
            )
            .await
            .is_none()
        );
        let reply = answer(
            &json!({"id": 5, "method": "resources/list"}),
            &[],
            &handler(),
        )
        .await
        .unwrap();
        assert_eq!(reply["error"]["code"], -32601);
    }

    async fn post(port: u16, token: Option<&str>, body: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((reply.as_str(), ""));
        (
            head.lines().next().unwrap_or("").to_string(),
            body.to_string(),
        )
    }

    #[tokio::test]
    async fn serves_over_http_only_with_the_token() {
        let server = serve(tools(), handler()).await.unwrap();
        let body = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;
        let (status, reply) = post(server.port, Some(&server.token), body).await;
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(reply.contains("\"js\""), "{reply}");
        let (status, _) = post(server.port, Some("wrong"), body).await;
        assert_eq!(status, "HTTP/1.1 401 Unauthorized");
        let (status, _) = post(server.port, None, body).await;
        assert_eq!(status, "HTTP/1.1 401 Unauthorized");
        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, _) = post(server.port, Some(&server.token), note).await;
        assert_eq!(status, "HTTP/1.1 202 Accepted");
    }

    #[tokio::test]
    async fn dropping_server_aborts_in_flight_tool_calls() {
        struct Hang {
            started: tokio::sync::Notify,
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }
        impl ToolHandler for Hang {
            fn call(&self, _name: &str, _arguments: Value) -> Call {
                struct Guard(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                self.started.notify_one();
                let guard = Guard(self.dropped.clone());
                Box::pin(async move {
                    let _guard = guard;
                    std::future::pending::<ToolResult>().await
                })
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hang = Arc::new(Hang {
            started: tokio::sync::Notify::new(),
            dropped: dropped.clone(),
        });
        let server = serve(tools(), hang.clone()).await.unwrap();
        let port = server.port;
        let tok = server.token.clone();
        let req = tokio::spawn(async move {
            let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"js","arguments":{}}}"#;
            let _ = post(port, Some(&tok), body).await;
        });
        hang.started.notified().await;
        drop(server);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), req).await;
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
