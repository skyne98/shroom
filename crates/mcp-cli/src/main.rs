//! shm-mcp: speak MCP (Model Context Protocol) to a server process over
//! stdio, from the shell.
//!
//! Shroom has no native MCP client; it does not need one for this. A shroom
//! (or any) agent runs this binary through its ordinary bash tooling:
//!
//!   shm-mcp browsermcp tools --names
//!   shm-mcp browsermcp call browser_snapshot '{"tabId": 1}'
//!
//! The server stdout is the JSON-RPC stream (line-delimited JSON); its
//! stderr is inherited, so this tool stdout stays machine-readable.

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "shm-mcp",
    version,
    about = "Speak MCP to a server process over stdio, from the shell",
    long_about = "shm-mcp: drive any stdio MCP server with plain CLI calls:\n  shm-mcp browsermcp tools --names\n  shm-mcp browsermcp call <tool> '<json-args>'\nServer aliases: builtins (browsermcp) plus servers.json in $XDG_CONFIG_HOME/shm-mcp/ or ~/.config/shm-mcp/."
)]
struct Cli {
    /// Server command (shell string), e.g. 'npx -y @browsermcp/mcp@latest'
    #[arg(long, value_name = "CMD", global = true)]
    server: Option<String>,
    /// Seconds to wait for each response
    #[arg(long, default_value_t = 120, global = true)]
    timeout: u64,
    /// With tools: print tool names only, one per line
    #[arg(long, global = true)]
    names: bool,
    /// List known server aliases and exit
    #[arg(long)]
    list_servers: bool,
    /// Server alias (browsermcp, or a servers.json name) or a command string
    #[arg(value_name = "SERVER")]
    server_name: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// List the server tools (tools/list)
    Tools,
    /// Call one tool (tools/call)
    Call {
        tool: String,
        /// Tool arguments as a JSON object (default {})
        #[arg(value_name = "JSON")]
        args_json: Option<String>,
        /// Tool arguments as JSON (alternative to the positional)
        #[arg(long = "args", value_name = "JSON")]
        args_flag: Option<String>,
    },
}

fn builtin_alias(name: &str) -> Option<&'static str> {
    match name {
        // Browser MCP server (https://browsermcp.io/docs): official launch.
        "browsermcp" => Some("npx -y @browsermcp/mcp@latest"),
        _ => None,
    }
}

fn config_path() -> Option<std::path::PathBuf> {
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME") {
        if !x.is_empty() {
            return Some(std::path::PathBuf::from(x).join("shm-mcp/servers.json"));
        }
    }
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".config/shm-mcp/servers.json"))
}

fn parse_config(value: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            }
        }
    }
    map
}

fn load_config() -> HashMap<String, String> {
    let Some(path) = config_path() else {
        return HashMap::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => parse_config(&v),
        Err(e) => {
            eprintln!("shm-mcp: ignoring bad config {}: {e}", path.display());
            HashMap::new()
        }
    }
}

fn resolve_server(cli: &Cli, config: &HashMap<String, String>) -> Result<String, String> {
    if let Some(cmd) = &cli.server {
        return Ok(cmd.clone());
    }
    let Some(name) = &cli.server_name else {
        return Err("no server: pass --server CMD or a SERVER alias (see --list-servers)".into());
    };
    if let Some(cmd) = config.get(name) {
        return Ok(cmd.clone());
    }
    if let Some(cmd) = builtin_alias(name) {
        return Ok(cmd.to_string());
    }
    if name.contains(' ') || name.contains('/') {
        return Ok(name.clone());
    }
    Err(format!(
        "unknown server {name:?}: not in servers.json, not a builtin, not a command"
    ))
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    next_id: i64,
}

impl Server {
    fn start(command: &str) -> Result<Server, String> {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawning {command:?}: {e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Server {
            child,
            stdin: Some(stdin),
            lines,
            next_id: 1,
        })
    }

    fn send(&mut self, msg: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("server stdin closed")?;
        writeln!(stdin, "{msg}").map_err(|e| format!("writing to server: {e}"))?;
        stdin.flush().map_err(|e| format!("writing to server: {e}"))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        loop {
            let line = self.lines.recv_timeout(timeout).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => {
                    format!("timed out waiting for {method} response")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    format!("server closed stdout during {method}")
                }
            })?;
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => {
                    eprintln!("shm-mcp: ignoring non-JSON server line: {line}");
                    continue;
                }
            };
            if msg.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(format!("{method} failed: {err}"));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn shutdown(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run() -> Result<i32, String> {
    let cli = Cli::parse();
    let config = load_config();
    if cli.list_servers {
        println!("browsermcp\t{}", builtin_alias("browsermcp").unwrap());
        let mut names: Vec<_> = config.keys().collect();
        names.sort();
        for n in names {
            println!("{n}\t{}", config[n]);
        }
        return Ok(0);
    }
    let Some(cmd) = &cli.cmd else {
        return Err("no subcommand: use tools or call <tool> [json] (see --help)".into());
    };
    let command = resolve_server(&cli, &config)?;
    let timeout = Duration::from_secs(cli.timeout);
    let mut server = Server::start(&command)?;
    let result = (|| -> Result<i32, String> {
        let _init = server.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "shm-mcp", "version": env!("CARGO_PKG_VERSION") }
            }),
            timeout,
        )?;
        server.notify("notifications/initialized", json!({}))?;
        match cmd {
            Cmd::Tools => {
                let res = server.request("tools/list", json!({}), timeout)?;
                if cli.names {
                    if let Some(tools) = res.get("tools").and_then(Value::as_array) {
                        for t in tools {
                            if let Some(n) = t.get("name").and_then(Value::as_str) {
                                println!("{n}");
                            }
                        }
                    }
                } else {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                }
                Ok(0)
            }
            Cmd::Call {
                tool,
                args_json,
                args_flag,
            } => {
                let raw = args_flag
                    .as_deref()
                    .or(args_json.as_deref())
                    .unwrap_or("{}");
                let arguments: Value = serde_json::from_str(raw)
                    .map_err(|e| format!("arguments are not valid JSON: {e}"))?;
                let res = server.request(
                    "tools/call",
                    json!({ "name": tool, "arguments": arguments }),
                    timeout,
                )?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
                Ok(
                    if res.get("isError").and_then(Value::as_bool) == Some(true) {
                        1
                    } else {
                        0
                    },
                )
            }
        }
    })();
    server.shutdown();
    result
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("shm-mcp: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_browsermcp() {
        assert_eq!(
            builtin_alias("browsermcp"),
            Some("npx -y @browsermcp/mcp@latest")
        );
        assert_eq!(builtin_alias("nope"), None);
    }

    #[test]
    fn config_parsing() {
        let v: Value = serde_json::from_str("{\"a\": \"b c\", \"n\": 3}").unwrap();
        let m = parse_config(&v);
        assert_eq!(m.get("a").map(String::as_str), Some("b c"));
        assert!(!m.contains_key("n"));
    }
}
