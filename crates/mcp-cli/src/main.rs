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
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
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
    /// Use a persistent daemon session for this server (auto-started):
    /// state opened in it (e.g. browser tabs) stays owned by it across calls
    #[arg(long, global = true)]
    session: bool,
    /// Internal: run the persistent-session daemon loop for KEY
    #[arg(long, hide = true, value_name = "KEY")]
    serve: Option<String>,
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
    /// Manage the persistent-session daemon for this server
    Daemon {
        #[command(subcommand)]
        action: DaemonCmd,
    },
}

#[derive(Subcommand, Debug)]
enum DaemonCmd {
    /// Start the daemon (no-op if already running)
    Start,
    /// Stop the daemon
    Stop,
    /// Print daemon status; exit 1 if not running
    Status,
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

// ---------- persistent daemon session ----------
//
// Some servers scope state to one MCP session: e.g. Browser MCP only lets
// a session close tabs that same session opened. A one-shot CLI call is a
// fresh session every time, so --session keeps one daemon process holding
// the server connection alive across calls (Unix socket in
// $XDG_RUNTIME_DIR/shm-mcp, fallback ~/.local/state/shm-mcp).

fn sanitize_key(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

fn session_key(cli: &Cli, command: &str) -> String {
    if let Some(name) = &cli.server_name {
        return sanitize_key(name);
    }
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    command.hash(&mut h);
    format!("cmd-{:016x}", h.finish())
}

fn runtime_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        if !x.is_empty() {
            return PathBuf::from(x).join("shm-mcp");
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h).join(".local/state/shm-mcp");
        }
    }
    std::env::temp_dir().join("shm-mcp")
}

fn daemon_paths(key: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = runtime_dir();
    (
        dir.join(format!("{key}.sock")),
        dir.join(format!("{key}.log")),
        dir.join(format!("{key}.pid")),
    )
}

fn daemon_connect(key: &str, wait: Duration) -> Result<UnixStream, String> {
    let (sock, _, _) = daemon_paths(key);
    let stream = UnixStream::connect(&sock)
        .map_err(|e| format!("connecting to daemon socket {}: {e}", sock.display()))?;
    stream
        .set_read_timeout(Some(wait))
        .map_err(|e| format!("setting read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("setting write timeout: {e}"))?;
    Ok(stream)
}

fn daemon_rpc(key: &str, req: &Value, wait: Duration) -> Result<Value, String> {
    let mut stream = daemon_connect(key, wait)?;
    writeln!(stream, "{req}").map_err(|e| format!("writing to daemon: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("reading from daemon: {e}"))?;
    if line.trim().is_empty() {
        return Err("daemon closed connection without responding".into());
    }
    serde_json::from_str(&line).map_err(|e| format!("parsing daemon response: {e}"))
}

fn daemon_ping(key: &str, wait: Duration) -> Result<Value, String> {
    let res = daemon_rpc(key, &json!({ "ping": true }), wait)?;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(res)
    } else {
        Err(format!("daemon not ready: {res}"))
    }
}

fn daemon_spawn(key: &str, command: &str) -> Result<(), String> {
    let (_, log, _) = daemon_paths(key);
    std::fs::create_dir_all(runtime_dir())
        .map_err(|e| format!("creating {}: {e}", runtime_dir().display()))?;
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let open_log = || -> Result<std::fs::File, String> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("opening daemon log {}: {e}", log.display()))
    };
    let stdoutf = open_log()?;
    let stderrf = open_log()?;
    match Command::new("setsid")
        .arg(&exe)
        .args(["--serve", key])
        .env("SHM_MCP_SERVER_CMD", command)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdoutf))
        .stderr(Stdio::from(stderrf))
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!("shm-mcp: setsid spawn failed ({e}); spawning directly");
            let stdoutf = open_log()?;
            let stderrf = open_log()?;
            Command::new(&exe)
                .args(["--serve", key])
                .env("SHM_MCP_SERVER_CMD", command)
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdoutf))
                .stderr(Stdio::from(stderrf))
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("spawning daemon: {e}"))
        }
    }
}

fn ensure_daemon(key: &str, command: &str) -> Result<(), String> {
    if daemon_ping(key, Duration::from_secs(2)).is_ok() {
        return Ok(());
    }
    let (sock, log, _) = daemon_paths(key);
    let _ = std::fs::remove_file(&sock);
    daemon_spawn(key, command)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if daemon_ping(key, Duration::from_secs(2)).is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "daemon for {key:?} did not become ready in 30s; see log {}",
                log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn daemon_request(
    key: &str,
    command: &str,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    ensure_daemon(key, command)?;
    let res = daemon_rpc(
        key,
        &json!({ "method": method, "params": params, "timeout": timeout.as_secs() }),
        timeout + Duration::from_secs(10),
    )?;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(res.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(res
            .get("error")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("daemon request failed: {res}")))
    }
}

fn do_request(
    session: bool,
    server: &mut Option<Server>,
    key: &str,
    command: &str,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    if session {
        return daemon_request(key, command, method, params, timeout);
    }
    if server.is_none() {
        let mut s = Server::start(command)?;
        s.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "shm-mcp", "version": env!("CARGO_PKG_VERSION") }
            }),
            timeout,
        )?;
        s.notify("notifications/initialized", json!({}))?;
        *server = Some(s);
    }
    server
        .as_mut()
        .expect("server just started")
        .request(method, params, timeout)
}

fn run_daemon(key: &str, command: &str, timeout: Duration) -> Result<i32, String> {
    let (sock, _log, pidfile) = daemon_paths(key);
    std::fs::create_dir_all(runtime_dir())
        .map_err(|e| format!("creating {}: {e}", runtime_dir().display()))?;
    let _ = std::fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).map_err(|e| format!("binding {}: {e}", sock.display()))?;
    let _ = std::fs::write(&pidfile, format!("{}\n", std::process::id()));
    let cleanup = |s: &mut Server| {
        s.shutdown();
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pidfile);
    };
    let mut server = match Server::start(command) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(&pidfile);
            return Err(e);
        }
    };
    if let Err(e) = server.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "shm-mcp", "version": env!("CARGO_PKG_VERSION") }
        }),
        timeout,
    ) {
        cleanup(&mut server);
        return Err(format!("daemon initialize failed: {e}"));
    }
    if let Err(e) = server.notify("notifications/initialized", json!({})) {
        cleanup(&mut server);
        return Err(format!("daemon initialized-notify failed: {e}"));
    }
    let mut done = false;
    while !done {
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let mut writer = match stream.try_clone() {
            Ok(w) => w,
            Err(_) => continue,
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => continue,
            Ok(_) => {}
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(
                    writer,
                    "{}",
                    json!({"ok": false, "error": format!("bad request: {e}")})
                );
                continue;
            }
        };
        if req.get("ping").and_then(Value::as_bool) == Some(true) {
            let _ = writeln!(
                writer,
                "{}",
                json!({"ok": true, "status": "ready", "pid": std::process::id()})
            );
            continue;
        }
        if req.get("shutdown").and_then(Value::as_bool) == Some(true) {
            let _ = writeln!(writer, "{}", json!({"ok": true, "bye": true}));
            break;
        }
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("tools/call")
            .to_string();
        let params = req.get("params").cloned().unwrap_or(json!({}));
        let secs = req.get("timeout").and_then(Value::as_u64).unwrap_or(120);
        match server.request(&method, params, Duration::from_secs(secs)) {
            Ok(res) => {
                let _ = writeln!(writer, "{}", json!({"ok": true, "result": res}));
            }
            Err(e) => {
                let _ = writeln!(writer, "{}", json!({"ok": false, "error": e}));
                if let Ok(Some(_)) = server.child.try_wait() {
                    eprintln!("shm-mcp daemon: server exited; daemon exiting");
                    done = true;
                }
            }
        }
    }
    cleanup(&mut server);
    Ok(0)
}

fn handle_daemon_cmd(cli: &Cli, command: &str, action: &DaemonCmd) -> Result<i32, String> {
    let key = session_key(cli, command);
    let (sock, log, pidfile) = daemon_paths(&key);
    match action {
        DaemonCmd::Start => {
            ensure_daemon(&key, command)?;
            println!("shm-mcp: daemon for {key:?} running");
            println!("  socket: {}", sock.display());
            println!("  log:    {}", log.display());
            Ok(0)
        }
        DaemonCmd::Stop => {
            match daemon_rpc(&key, &json!({ "shutdown": true }), Duration::from_secs(5)) {
                Ok(_) => println!("shm-mcp: daemon for {key:?} stopped"),
                Err(e) => {
                    if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                        let pid = pid.trim();
                        if !pid.is_empty() {
                            let _ = Command::new("kill")
                                .arg(pid)
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                        }
                    }
                    let _ = std::fs::remove_file(&sock);
                    let _ = std::fs::remove_file(&pidfile);
                    println!("shm-mcp: daemon for {key:?} was not running ({e}); cleaned up");
                }
            }
            Ok(0)
        }
        DaemonCmd::Status => match daemon_ping(&key, Duration::from_secs(2)) {
            Ok(info) => {
                println!("running: {info}");
                println!("  socket: {}", sock.display());
                Ok(0)
            }
            Err(e) => {
                println!("not running ({e})");
                Ok(1)
            }
        },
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
    if let Some(key) = &cli.serve {
        let command = std::env::var("SHM_MCP_SERVER_CMD")
            .map_err(|_| "internal: SHM_MCP_SERVER_CMD not set".to_string())?;
        return run_daemon(key, &command, Duration::from_secs(cli.timeout));
    }
    let Some(cmd) = &cli.cmd else {
        return Err("no subcommand: use tools or call <tool> [json] (see --help)".into());
    };
    let command = resolve_server(&cli, &config)?;
    let timeout = Duration::from_secs(cli.timeout);
    if let Cmd::Daemon { action } = cmd {
        return handle_daemon_cmd(&cli, &command, action);
    }
    let key = session_key(&cli, &command);
    let mut server: Option<Server> = None;
    let result = (|| -> Result<i32, String> {
        match cmd {
            Cmd::Tools => {
                let res = do_request(
                    cli.session,
                    &mut server,
                    &key,
                    &command,
                    "tools/list",
                    json!({}),
                    timeout,
                )?;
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
                let res = do_request(
                    cli.session,
                    &mut server,
                    &key,
                    &command,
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
            Cmd::Daemon { .. } => unreachable!("handled above"),
        }
    })();
    if let Some(s) = server.as_mut() {
        s.shutdown();
    }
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

    #[test]
    fn session_keys() {
        assert_eq!(sanitize_key("browser/mcp test"), "browser_mcp_test");
        assert_eq!(sanitize_key(""), "default");
        let base = Cli {
            server: None,
            timeout: 120,
            names: false,
            session: true,
            list_servers: false,
            server_name: Some("browser/mcp test".into()),
            serve: None,
            cmd: None,
        };
        assert_eq!(session_key(&base, "ignored"), "browser_mcp_test");
        let cli2 = Cli {
            server_name: None,
            ..base
        };
        let k1 = session_key(&cli2, "npx -y @browsermcp/mcp@latest");
        let k2 = session_key(&cli2, "npx -y @browsermcp/mcp@latest");
        let k3 = session_key(&cli2, "python3 server.py");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.starts_with("cmd-"));
    }
}
