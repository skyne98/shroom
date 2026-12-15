//! shroom-bridge: the Vibro-facing side of the mesh.
//!
//! A tiny HTTP/1.1 server (hand-rolled on tokio, no new deps) over the
//! same Local node the UI uses, so the phone reads and continues the
//! PC's own sessions. See docs/VIBRO-BRIDGE.md for the protocol.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use shroom_ai::{Content, Effort, Message};
use shroom_backend::store::{Slot, Store};
use shroom_backend::transcript::{self, Block, Record};
use shroom_backend::{Agent, CancellationToken, Files, Summarizer, Update};
use shroom_core::DocId;
use shroom_mesh::{Heard, Link, Local, Where};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

struct State {
    token: String,
    projects: Mutex<Vec<PathBuf>>,
    local: Local,
    catalog: shroom_ai::catalog::Catalog,
    device: String,
    runs: Mutex<HashMap<String, CancellationToken>>,
    seen: Mutex<HashSet<String>>,
    events: broadcast::Sender<String>,
    link: Mutex<Option<Link>>,
    keymap: Mutex<HashMap<String, (PathBuf, DocId)>>,
}

fn main() {
    let addr = std::env::var("SHROOM_BRIDGE_ADDR").unwrap_or_else(|_| "0.0.0.0:8787".into());
    let token = std::env::var("SHROOM_BRIDGE_TOKEN").unwrap_or_else(|_| {
        let t = random_hex();
        eprintln!("shroom-bridge: generated token {t} (set SHROOM_BRIDGE_TOKEN to pin it)");
        t
    });
    let dir = Files::default_dir();
    let local = Local::open(dir.join("mycelium")).unwrap_or_else(|err| {
        eprintln!("shroom-bridge: could not open the local mycelium store: {err}");
        eprintln!(
            "shroom-bridge: is the shroom UI running? It owns the node; run the bridge instead."
        );
        std::process::exit(1);
    });
    let app = local.app();
    load_keys(&app);
    let device = app.device();
    let projects = projects();
    let catalog = shroom_ai::catalog::Catalog::load(&dir.join("models.json"))
        .unwrap_or_default()
        .with_local(&dir.join("providers.json"));
    let (events, _) = broadcast::channel::<String>(256);
    let state = Arc::new(State {
        token,
        projects: Mutex::new(projects),
        local,
        catalog,
        device: device.to_string(),
        runs: Mutex::new(HashMap::new()),
        seen: Mutex::new(HashSet::new()),
        events,
        link: Mutex::new(None),
        keymap: Mutex::new(HashMap::new()),
    });
    open_link(&state, &dir);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let listener = TcpListener::bind(&addr).await.unwrap_or_else(|err| {
            eprintln!("shroom-bridge: bind {addr}: {err}");
            std::process::exit(1);
        });
        eprintln!("shroom-bridge: listening on {addr} (bearer token required except /v1/health)");
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let state = state.clone();
                    tokio::spawn(async move {
                        handle(stream, state).await;
                    });
                }
                Err(_) => continue,
            }
        }
    });
}

fn projects() -> Vec<PathBuf> {
    match std::env::var("SHROOM_BRIDGE_PROJECTS") {
        Ok(list) if !list.is_empty() => list
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        _ => vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))],
    }
}

/// Mirror of the UI boot: provider keys live in app state as an
/// env-name -> value map; catalogue usability is env-based.
fn load_keys(app: &shroom_mesh::AppStore) {
    let Some(text) = app.get("keys") else { return };
    let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) else {
        return;
    };
    for (name, value) in map {
        let Some(value) = value.as_str() else {
            continue;
        };
        if !name.is_empty() && !value.is_empty() && std::env::var_os(&name).is_none() {
            unsafe { std::env::set_var(&name, value) };
        }
    }
}

fn random_hex() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    } else {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        buf = seed.to_le_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------- mesh link ----------

fn session_key(state: &State, project: &PathBuf, doc: DocId) -> String {
    let store = state.local.store(project);
    if let Some(shared) = store.read(doc, Slot::Shared) {
        let shared = shared.trim().to_string();
        if !shared.is_empty() {
            return shared;
        }
    }
    shroom_mesh::key_in(&state.device, &project.display().to_string(), doc as u64)
}

fn open_link(state: &Arc<State>, dir: &std::path::Path) {
    let app = state.local.app();
    let mut keys: Vec<String> = Vec::new();
    let mut shares: Vec<(String, String, PathBuf)> = Vec::new();
    {
        let projects = state.projects.lock().unwrap().clone();
        for project in &projects {
            let store = state.local.store(project);
            for doc in store.docs(Slot::Document) {
                let key = session_key(state, project, doc);
                state
                    .keymap
                    .lock()
                    .unwrap()
                    .insert(key.clone(), (project.clone(), doc));
                let derived =
                    shroom_mesh::key_in(&state.device, &project.display().to_string(), doc as u64);
                state
                    .keymap
                    .lock()
                    .unwrap()
                    .insert(derived.clone(), (project.clone(), doc));
                keys.push(key.clone());
                if derived != key {
                    keys.push(derived);
                }
                let title = doc_title(&store, doc);
                shares.push((key, title, project.clone()));
            }
        }
    }
    let link = Link::open_shared(Where::Tailnet(dir.join("mycelium").join("mesh")), keys, app);
    for (key, title, project) in &shares {
        link.share(key, title, &project.display().to_string());
    }
    *state.link.lock().unwrap() = Some(link);
    // Fold what other participants publish back into the local store.
    let fold = state.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(150));
            loop {
                let heard = {
                    let link = fold.link.lock().unwrap();
                    link.as_ref().and_then(|l| l.poll())
                };
                let Some(heard) = heard else { break };
                fold_heard(&fold, heard);
            }
        }
    });
}

fn fold_heard(state: &State, heard: Heard) {
    match heard {
        Heard::Log { key, records } => {
            let Some((project, doc)) = state.keymap.lock().unwrap().get(&key).cloned() else {
                return;
            };
            let store = state.local.store(&project);
            write_log(&store, doc, &records);
            let messages = transcript::messages(&records);
            let _ = store.write_checked(
                doc,
                Slot::Conversation,
                &serde_json::to_string(&messages).unwrap_or_default(),
            );
            emit(state, serde_json::json!({"type": "sessions_changed"}));
            let mut mapped = Vec::new();
            push_records(&records, &mut mapped);
            if let Some(last) = mapped.last() {
                let mut m = last.clone();
                m["sessionId"] = serde_json::json!(session_id(&project, doc));
                emit(
                    state,
                    serde_json::json!({"type": "message_updated", "message": m}),
                );
            }
        }
        Heard::Body { key, text } => {
            let Some((project, doc)) = state.keymap.lock().unwrap().get(&key).cloned() else {
                return;
            };
            let store = state.local.store(&project);
            let mut doc_json: serde_json::Value = store
                .read(doc, Slot::Document)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| serde_json::json!({"title": "Untitled", "body": ""}));
            doc_json["body"] = serde_json::json!(text);
            let _ = store.write_checked(doc, Slot::Document, &doc_json.to_string());
            emit(state, serde_json::json!({"type": "sessions_changed"}));
        }
        Heard::Session {
            key,
            title,
            project,
        } => {
            let Some(num) = key.rsplit('.').next().and_then(|s| s.parse::<u64>().ok()) else {
                return;
            };
            let doc = num as DocId;
            let path = PathBuf::from(&project);
            state
                .keymap
                .lock()
                .unwrap()
                .insert(key, (path.clone(), doc));
            let mut projects = state.projects.lock().unwrap();
            if !projects.contains(&path) {
                projects.push(path.clone());
            }
            drop(projects);
            let store = state.local.store(&path);
            if store.read(doc, Slot::Document).is_none() {
                let v = serde_json::json!({"title": title, "body": ""});
                let _ = store.write_checked(doc, Slot::Document, &v.to_string());
            }
            emit(state, serde_json::json!({"type": "sessions_changed"}));
        }
        Heard::Live { .. } | Heard::State { .. } => {}
    }
}

fn emit(state: &State, value: serde_json::Value) {
    let _ = state.events.send(value.to_string());
}

fn publish_log(state: &State, project: &PathBuf, doc: DocId, records: &[Record]) {
    let key = session_key(state, project, doc);
    if let Some(link) = state.link.lock().unwrap().as_ref() {
        link.share(
            &key,
            &doc_title(&state.local.store(project), doc),
            &project.display().to_string(),
        );
        link.log(&key, records);
    }
}

fn publish_body(state: &State, project: &PathBuf, doc: DocId, messages: &[Message]) {
    let key = session_key(state, project, doc);
    let body = render_body(messages);
    if let Some(link) = state.link.lock().unwrap().as_ref() {
        link.body(&key, &body);
    }
}

fn render_body(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        let who = match m.role {
            shroom_ai::Role::User => "user",
            shroom_ai::Role::Assistant => "assistant",
            _ => "tool",
        };
        out.push_str(&format!("## {who}\n\n"));
        for c in &m.content {
            if let Content::Text { text } = c {
                out.push_str(text);
                out.push('\n');
            }
        }
        out.push('\n');
    }
    out
}

// ---------- store helpers ----------

fn doc_title(store: &shroom_mesh::SessionStore, doc: DocId) -> String {
    store
        .read(doc, Slot::Document)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_string))
        .unwrap_or_else(|| "Untitled".into())
}

fn write_log(store: &shroom_mesh::SessionStore, doc: DocId, records: &[Record]) {
    let text = records
        .iter()
        .filter_map(|r| shroom_mesh::to_line(r).ok())
        .collect::<Vec<_>>()
        .join("\n");
    let body = if text.is_empty() {
        text
    } else {
        format!("{text}\n")
    };
    let _ = store.write_checked(doc, Slot::Log, &body);
}

fn read_records(store: &shroom_mesh::SessionStore, doc: DocId) -> Vec<Record> {
    store
        .read(doc, Slot::Log)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn session_id(project: &PathBuf, doc: DocId) -> String {
    format!("{}#{doc}", project.display())
}

fn session_info(state: &State, project: &PathBuf, doc: DocId) -> serde_json::Value {
    let store = state.local.store(project);
    let running = state
        .runs
        .lock()
        .unwrap()
        .contains_key(&session_id(project, doc));
    serde_json::json!({
        "id": session_id(project, doc),
        "directory": project.display().to_string(),
        "title": doc_title(&store, doc),
        "modelId": serde_json::Value::Null,
        "updatedAt": updated_at(&store, doc),
        "running": running,
    })
}

fn updated_at(store: &shroom_mesh::SessionStore, doc: DocId) -> serde_json::Value {
    match store.used(doc) {
        Some(at) => match at.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => serde_json::json!(d.as_secs()),
            Err(_) => serde_json::Value::Null,
        },
        None => serde_json::Value::Null,
    }
}

fn parse_session(id: &str) -> Option<(PathBuf, DocId)> {
    let (project, doc) = id.rsplit_once('#')?;
    Some((PathBuf::from(project), doc.parse().ok()?))
}

// ---------- http ----------

struct Request {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle(mut stream: TcpStream, state: Arc<State>) {
    let Some(req) = read_request(&mut stream).await else {
        return;
    };
    if req.path == "/v1/events" {
        if !authed(&req, &state) {
            let text = "{\"error\":\"unauthorized\"}";
            let _ = stream.write_all(format!("HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes()).await;
            return;
        }
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: keep-alive\r\n\r\n").await;
        let mut rx = state.events.subscribe();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv()).await {
                Ok(Ok(text)) => {
                    if stream
                        .write_all(format!("data: {text}\n\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    let _ = stream
                        .write_all(b"data: {\"type\":\"sessions_changed\"}\n\n")
                        .await;
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => {
                    if stream.write_all(b": ping\n\n").await.is_err() {
                        break;
                    }
                }
            }
        }
        return;
    }
    let (status, body) = route(&req, &state);
    let text = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

fn authed(req: &Request, state: &State) -> bool {
    req.headers
        .get("authorization")
        .map(|v| v == &format!("Bearer {}", state.token))
        .unwrap_or(false)
        || req
            .headers
            .get("x-shroom-token")
            .map(|v| v == &state.token)
            .unwrap_or(false)
}

async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut chunk))
            .await
        {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
        if buf.len() > 1_048_576 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let want: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < want {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    Some(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn route(req: &Request, state: &Arc<State>) -> (u16, serde_json::Value) {
    if req.path == "/v1/health" {
        return (
            200,
            serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
        );
    }
    if !authed(req, state) {
        return (401, serde_json::json!({"error": "unauthorized"}));
    }
    let seg: Vec<&str> = req.path.split('/').collect();
    match (req.method.as_str(), seg.as_slice()) {
        ("GET", ["", "v1", "models"]) => (200, models(state)),
        ("GET", ["", "v1", "sessions"]) => (200, sessions(state)),
        ("POST", ["", "v1", "sessions"]) => create_session(state, &req.body),
        ("GET", ["", "v1", "sessions", id, "messages"]) => {
            match messages(state, &percent_decode(id), req.query.contains("recent=1")) {
                Some(v) => (200, v),
                None => (404, err("no such session")),
            }
        }
        ("POST", ["", "v1", "sessions", id, "turns"]) => {
            start_turn(state, &percent_decode(id), &req.body)
        }
        ("POST", ["", "v1", "sessions", id, "abort"]) => {
            let id = percent_decode(id);
            match state.runs.lock().unwrap().remove(&id) {
                Some(token) => {
                    token.cancel();
                    (200, serde_json::json!({"aborted": true}))
                }
                None => (200, serde_json::json!({"aborted": false})),
            }
        }
        ("GET", ["", "v1", "sessions", id, "running"]) => {
            let id = percent_decode(id);
            (
                200,
                serde_json::json!({"running": state.runs.lock().unwrap().contains_key(&id)}),
            )
        }
        ("GET", ["", "v1", "sessions", id, "permissions"]) => {
            let _ = percent_decode(id);
            (200, serde_json::json!([]))
        }
        _ => (404, err("not found")),
    }
}

fn err(msg: &str) -> serde_json::Value {
    serde_json::json!({"error": msg})
}

fn body_json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null)
}

fn create_session(state: &State, body: &[u8]) -> (u16, serde_json::Value) {
    let v = body_json(body);
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let title = if title.is_empty() {
        "New chat".to_string()
    } else {
        title
    };
    let directory = v.get("directory").and_then(|d| d.as_str()).unwrap_or("");
    let project = if directory.is_empty() {
        state
            .projects
            .lock()
            .unwrap()
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        PathBuf::from(directory)
    };
    let store = state.local.store(&project);
    let mut docs = store.docs(Slot::Document);
    docs.extend(store.docs(Slot::Log));
    docs.sort_unstable();
    docs.dedup();
    let doc = docs.last().map(|d| (*d as u64) + 1).unwrap_or(1) as DocId;
    let doc_json = serde_json::json!({"title": title, "body": ""});
    let _ = store.write_checked(doc, Slot::Document, &doc_json.to_string());
    let _ = store.write_checked(doc, Slot::Conversation, "[]");
    let info = session_info(state, &project, doc);
    let key = session_key(state, &project, doc);
    state
        .keymap
        .lock()
        .unwrap()
        .insert(key.clone(), (project.clone(), doc));
    if let Some(link) = state.link.lock().unwrap().as_ref() {
        link.share(&key, &title, &project.display().to_string());
    }
    emit(state, serde_json::json!({"type": "sessions_changed"}));
    (201, info)
}

fn resolve_model(state: &State, model_id: Option<&str>) -> Option<(shroom_ai::Model, String)> {
    if let Some(id) = model_id {
        if let Some(entry) = state.catalog.find(id) {
            if let Some(model) = entry.model() {
                return Some((model, id.to_string()));
            }
        }
    }
    let first = state
        .catalog
        .available()
        .first()
        .and_then(|e| e.model().map(|m| (m, format!("{}/{}", e.provider, e.id))));
    first
}

fn start_turn(state: &Arc<State>, id: &str, body: &[u8]) -> (u16, serde_json::Value) {
    let Some((project, doc)) = parse_session(id) else {
        return (404, err("no such session"));
    };
    let v = body_json(body);
    let text = v
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return (400, err("empty text"));
    }
    let message_id = v
        .get("messageId")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let dedup = format!("{id}:{message_id}");
    {
        let seen = state.seen.lock().unwrap();
        if !message_id.is_empty() && seen.contains(&dedup) {
            return (
                202,
                serde_json::json!({"accepted": true, "duplicate": true}),
            );
        }
    }
    if state.runs.lock().unwrap().contains_key(id) {
        return (409, err("session already running"));
    }
    let model_id = v.get("modelId").and_then(|t| t.as_str());
    let Some((model, model_key)) = resolve_model(state, model_id) else {
        return (400, err("no model available; pass modelId from /v1/models"));
    };
    let effort = v
        .get("effort")
        .and_then(|t| t.as_str())
        .and_then(Effort::parse);
    let store = state.local.store(&project);
    let mut records = read_records(&store, doc);
    let mut messages = transcript::messages(&records);
    messages.push(Message::user(text.clone()));
    records.push(Record::UserMessage {
        author: "vibro".into(),
        device: "phone".into(),
        text: text.clone(),
        images: vec![],
    });
    write_log(&store, doc, &records);
    let _ = store.write_checked(
        doc,
        Slot::Conversation,
        &serde_json::to_string(&messages).unwrap_or_default(),
    );
    {
        let mut seen = state.seen.lock().unwrap();
        if !message_id.is_empty() {
            seen.insert(dedup);
        }
    }
    publish_log(state, &project, doc, &records);
    publish_body(state, &project, doc, &messages);
    let cancel = CancellationToken::new();
    state
        .runs
        .lock()
        .unwrap()
        .insert(id.to_string(), cancel.clone());
    emit(
        state,
        serde_json::json!({"type": "running_changed", "sessionId": id, "running": true}),
    );
    let mut mapped = Vec::new();
    push_records(&records, &mut mapped);
    if let Some(last) = mapped.last() {
        let mut m = last.clone();
        m["sessionId"] = serde_json::json!(id);
        emit(
            state,
            serde_json::json!({"type": "message_updated", "message": m}),
        );
    }
    let run_state = state.clone();
    let run_id = id.to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("run runtime");
        rt.block_on(async move {
        let summarizer = Summarizer { name: model_key.clone(), model: model.clone(), window: 200_000 };
        let agent = Agent::new(model)
            .effort(effort)
            .context(model_key, 0, vec![summarizer], Arc::default())
            .cwd(project.clone())
            .cache_key(format!("shroom-bridge-{doc}"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Update>();
        let fwd_state = run_state.clone();
        let fwd_id = run_id.clone();
        let fwd = async move {
            while let Some(update) = rx.recv().await {
                match update {
                    Update::Text(delta) => emit(&fwd_state, serde_json::json!({"type": "text_delta", "sessionId": fwd_id, "messageId": "live", "text": delta, "reasoning": false, "append": true})),
                    Update::Thinking(delta) => emit(&fwd_state, serde_json::json!({"type": "text_delta", "sessionId": fwd_id, "messageId": "live", "text": delta, "reasoning": true, "append": true})),
                    _ => {}
                }
            }
        };
        let mut msgs = messages;
        let _ = tokio::join!(agent.run(&mut msgs, &tx, &cancel), fwd);
        let final_records = transcript::records(&msgs);
        let store = run_state.local.store(&project);
        write_log(&store, doc, &final_records);
        let _ = store.write_checked(doc, Slot::Conversation, &serde_json::to_string(&msgs).unwrap_or_default());
        publish_log(&run_state, &project, doc, &final_records);
        publish_body(&run_state, &project, doc, &msgs);
        run_state.runs.lock().unwrap().remove(&run_id);
        let mut mapped = Vec::new();
        push_records(&final_records, &mut mapped);
        if let Some(last) = mapped.iter().rev().find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant")) {
            let mut m = last.clone();
            m["sessionId"] = serde_json::json!(run_id);
            emit(&run_state, serde_json::json!({"type": "message_updated", "message": m}));
        }
        emit(&run_state, serde_json::json!({"type": "running_changed", "sessionId": run_id, "running": false}));
        emit(&run_state, serde_json::json!({"type": "sessions_changed"}));
        });
    });
    (202, serde_json::json!({"accepted": true}))
}

fn models(state: &State) -> serde_json::Value {
    let list: Vec<serde_json::Value> = state
        .catalog
        .available()
        .iter()
        .map(|e| {
            serde_json::json!({
                "id": format!("{}/{}", e.provider, e.id),
                "name": if e.name.is_empty() { e.id.clone() } else { e.name.clone() },
                "providerId": e.provider,
            })
        })
        .collect();
    serde_json::Value::Array(list)
}

fn sessions(state: &State) -> serde_json::Value {
    let mut out = Vec::new();
    let projects = state.projects.lock().unwrap().clone();
    for project in &projects {
        let store = state.local.store(project);
        for doc in store.docs(Slot::Document) {
            out.push(session_info(state, project, doc));
        }
    }
    serde_json::Value::Array(out)
}

fn messages(state: &State, id: &str, recent: bool) -> Option<serde_json::Value> {
    let (project, doc) = parse_session(id)?;
    let store = state.local.store(&project);
    // A session exists if it has a document or a log.
    if store.read(doc, Slot::Document).is_none() && store.read(doc, Slot::Log).is_none() {
        return None;
    }
    let records = read_records(&store, doc);
    let mut out: Vec<serde_json::Value> = Vec::new();
    push_records(&records, &mut out);
    if recent && out.len() > 40 {
        out = out.split_off(out.len() - 40);
    }
    Some(serde_json::Value::Array(out))
}

fn push_records(records: &[Record], out: &mut Vec<serde_json::Value>) {
    for (i, record) in records.iter().enumerate() {
        match record {
            Record::UserMessage { text, .. } => out.push(msg(
                &format!("u{i}"),
                "user",
                text,
                "",
                vec![],
                serde_json::Value::Null,
            )),
            Record::MidSystemMessage { text, .. } => out.push(msg(
                &format!("s{i}"),
                "system",
                text,
                "",
                vec![],
                serde_json::Value::Null,
            )),
            Record::AssistantMessage {
                message_id,
                content,
                stop_reason,
                ..
            } => {
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut tools = Vec::new();
                for block in content {
                    match block {
                        Block::Text { text: t } => text.push_str(t),
                        Block::Thinking { thinking, .. } => reasoning.push_str(thinking),
                        Block::Compaction { content } => text.push_str(&format!("\n[{content}]\n")),
                        Block::ToolUse {
                            id, name, input, ..
                        } => tools.push(serde_json::json!({
                            "id": id, "name": name, "input": input.to_string(),
                            "status": "running", "output": serde_json::Value::Null,
                        })),
                        _ => {}
                    }
                }
                let id = if message_id.is_empty() {
                    format!("a{i}")
                } else {
                    message_id.clone()
                };
                out.push(msg(
                    &id,
                    "assistant",
                    &text,
                    &reasoning,
                    tools,
                    serde_json::json!({"stop": format!("{stop_reason:?}")}),
                ))
            }
            Record::ToolResults { results } => {
                for result in results {
                    let mut patched = false;
                    for m in out.iter_mut().rev() {
                        if let Some(tools) = m.get_mut("tools").and_then(|t| t.as_array_mut()) {
                            for tool in tools.iter_mut() {
                                if tool.get("id").and_then(|v| v.as_str())
                                    == Some(result.tool_use_id.as_str())
                                {
                                    tool["output"] = serde_json::json!(result.content);
                                    tool["status"] = serde_json::json!(if result.is_error {
                                        "error"
                                    } else {
                                        "done"
                                    });
                                    patched = true;
                                }
                            }
                        }
                        if patched {
                            break;
                        }
                    }
                    if !patched {
                        out.push(msg(
                            &format!("t{}", result.tool_use_id),
                            "tool",
                            &result.content,
                            "",
                            vec![],
                            serde_json::Value::Null,
                        ));
                    }
                }
            }
            Record::Rewrite { records } | Record::Seed { records } => {
                out.clear();
                push_records(records, out);
            }
        }
    }
}

fn msg(
    id: &str,
    role: &str,
    text: &str,
    reasoning: &str,
    tools: Vec<serde_json::Value>,
    error: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({"id": id, "role": role, "text": text, "reasoning": reasoning, "tools": tools, "media": [], "error": error})
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
