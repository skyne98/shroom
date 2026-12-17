//! Wasm extension host.
//!
//! A plugin is any wasm module (extism PDK, any language) exporting any of
//! these, all JSON in / JSON out:
//!
//! * `shroom_action`: receives an [`Action`], returns an [`Action`]. Empty reply
//!   keeps the previous value; `null` drops the action.
//! * `shroom_view`: receives the [`View`], returns a [`View`]. Add rows, change
//!   the status line, replace the title.
//! * `shroom_init`: called once when the plugin starts, with its old state:
//!   whatever its previous instance last returned from `shroom_state`, or
//!   `null` on the very first start. It migrates that into its own shape; an
//!   error reply means it cannot start, and it is skipped (the old state is
//!   kept for the next build).
//! * `shroom_state`: no input, returns the state to hand on, as JSON.
//! * `shroom_commands`: no input, returns the commands it adds to the one
//!   menu, `[{"name": "demo", "about": "Open the demo card"}]`. Asked once,
//!   when the plugin starts.
//! * `shroom_command`: receives `{"name": "demo", "args": "...", "ctx": {...}}`
//!   and returns what to put on screen, `{"title": "demo", "lines": ["..."]}`,
//!   or nothing. `"send": "..."` also sends the model that message, as if the
//!   user typed it; with no lines no card opens.
//!
//! The agent side, for plugins that work with the model:
//!
//! * `shroom_functions`: no input, returns `{"docs": "...", "names":
//!   ["tasks.create", ...]}`: functions the model can call from its `js`
//!   tool, and the text (system prompt) that says how. Asked once, at start.
//! * `shroom_call`: receives `{"name", "args": [...], "ctx"}` when the model
//!   calls one, returns `{"ok": <value>, "text": "<one line for the log>"}`
//!   or `{"error": "..."}`.
//! * `shroom_remind`: receives the ctx as a run starts, returns `{"text":
//!   "..."}` to put in front of the model with the user's message (a
//!   `<system-reminder>`), or nothing.
//! * `shroom_settled`: receives the ctx (with `outcome`, `turns`, `tokens`,
//!   `auto`) when a run ended, returns `{"prompt", "note"}` to start another
//!   run, or nothing.
//! * `shroom_panel`: receives the ctx, returns `{"lines": [...]}` to show
//!   above the message box for that session.
//!
//! The ctx says where: `{"session": "<project>#<id>", "now": <unix ms>}`.
//!
//! That is the whole "extend anything" surface: every action and every frame
//! passes through here, and neither client knows plugins exist.
//!
//! The directory is watched: a rebuilt, added or removed plugin takes effect
//! on the next action or frame, with no restart and no session lost. Before an
//! instance is replaced its `shroom_state` is asked for, and the new build gets
//! it in `shroom_init`: that is where a plugin migrates its old state. The
//! state is also kept in `extensions/state/<name>.json` (written when it
//! changes, at most every two seconds, and whenever an instance goes), so it
//! survives a restart too. Rebuilding one plugin never touches another.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use std::sync::{Arc, Mutex};

use extism::{CurrentPlugin, Function, Manifest, Plugin, UserData, Val, ValType, Wasm};
use shroom_core::{Action, Continue, Dialog, Hooks, PluginCommand, PluginFunctions, View};

pub mod skills;

pub const ACTION_HOOK: &str = "shroom_action";
pub const VIEW_HOOK: &str = "shroom_view";
pub const INIT_HOOK: &str = "shroom_init";
pub const STATE_HOOK: &str = "shroom_state";
pub const COMMANDS_HOOK: &str = "shroom_commands";
pub const COMMAND_HOOK: &str = "shroom_command";
pub const FUNCTIONS_HOOK: &str = "shroom_functions";
pub const CALL_HOOK: &str = "shroom_call";
pub const REMIND_HOOK: &str = "shroom_remind";
pub const SETTLED_HOOK: &str = "shroom_settled";
pub const PANEL_HOOK: &str = "shroom_panel";

/// How long one hook may run: a plugin stuck in a loop must not freeze the
/// window (or a run) for good.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// The one host function plugins get: read a text file out of a skill
/// directory (gated in skills::read_gated), handed back as an extism
/// memory block (its offset; the guest asks the kernel length function
/// for the size). Empty means refused, missing, or not text.
fn read_file_host() -> Function {
    let root = std::sync::Arc::new(skills::default_user_skills());
    Function::new(
        "read_file",
        [ValType::I64],
        [ValType::I64],
        UserData::new(()),
        move |plugin: &mut CurrentPlugin, inputs: &[Val], outputs: &mut [Val], _data| {
            let path: String = plugin.memory_get_val(&inputs[0])?;
            let text = match skills::read_gated(&path, &root) {
                Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
                Err(_) => String::new(),
            };
            let handle = plugin.memory_new(text)?;
            outputs[0] = plugin.memory_to_val(handle);
            Ok(())
        },
    )
    .with_namespace("shroom")
}

/// How often the directory is looked at, at most: a rebuilt plugin should
/// take effect on the next frame, not once per frame's worth of stats.
const RELOAD_EVERY: Duration = Duration::from_millis(250);

/// How often running plugins' state is written to disk, at most (only when
/// it changed): a crash or a kill loses this much, never more.
const SAVE_EVERY: Duration = Duration::from_secs(2);

/// A plugin file and what it looked like when it was loaded: any difference
/// means a reload.
type Stamp = (PathBuf, Option<SystemTime>, u64);

#[derive(Default)]
pub struct Ext {
    plugins: Vec<Loaded>,
    /// Where they came from, and when the directory was last looked at
    /// (None: never).
    dir: PathBuf,
    checked: Option<Instant>,
    /// When the running plugins' state was last written.
    saved: Option<Instant>,
    /// A plugin was asked something that can change its state since the last
    /// save. Periodic saves skip the plugin calls while this is false.
    dirty: bool,
    /// The state of plugins that are not running (a build that did not load,
    /// or whose init failed), by file: the next build of it starts from it.
    stash: HashMap<PathBuf, Vec<u8>>,
    /// Mycelium-backed plugins (id -> wasm bytes); None means a directory.
    memory: Option<HashMap<String, Vec<u8>>>,
    /// Mycelium-backed saved states (id -> JSON bytes).
    memory_states: HashMap<String, Vec<u8>>,
    /// The skill catalog last handed to plugins, by the cwd it was
    /// scanned for and the roots' stamp: see Ext::catalog_for.
    skills_cache: Option<(
        String,
        Vec<(PathBuf, u128, u64)>,
        std::sync::Arc<Vec<skills::Skill>>,
    )>,
    skills_checked: Option<Instant>,
    /// Where Mycelium-backed plugin state is written.
    state_sink: Option<Arc<dyn Fn(&str, &[u8]) + Send + Sync>>,
}

/// A loaded plugin with the file it came from: its state is its wasm memory
/// and globals, so one is only ever thrown away when *its* file changes,
/// never because a neighbour was rebuilt.
struct Loaded {
    stamp: Stamp,
    plugin: Plugin,
    /// The state last written to disk for it (so an unchanged one is not
    /// written again).
    saved: Option<Vec<u8>>,
    /// What it added to the menu when it started.
    commands: Vec<PluginCommand>,
    /// What it added to the model's `js` tool when it started.
    functions: PluginFunctions,
    /// Whether it exports the action and view hooks: most plugins do not, and
    /// a frame must not serialize the view or call a missing export for them.
    action: bool,
    view: bool,
}

impl Loaded {
    /// Instantiates `path`'s module and starts it from `old` (None: from
    /// nothing). None when it does not load, or its init refuses.
    fn build(path: PathBuf, old: Option<&[u8]>) -> Option<Self> {
        let bytes = std::fs::read(&path).ok()?;
        let stamp = file_stamp(&path);
        Self::instantiate(
            Manifest::new([Wasm::data(bytes)]).with_timeout(CALL_TIMEOUT),
            stamp,
            old,
        )
    }

    /// Same from wasm bytes held in Mycelium state, keyed by plugin id.
    fn build_bytes(id: &str, bytes: &[u8], old: Option<&[u8]>) -> Option<Self> {
        let stamp = bytes_stamp(id, bytes);
        Self::instantiate(
            Manifest::new([Wasm::data(bytes.to_vec())]).with_timeout(CALL_TIMEOUT),
            stamp,
            old,
        )
    }

    fn instantiate(manifest: Manifest, stamp: Stamp, old: Option<&[u8]>) -> Option<Self> {
        let mut plugin = Plugin::new(manifest, vec![read_file_host()], true).ok()?;
        if plugin.function_exists(INIT_HOOK) {
            let old: &[u8] = old.unwrap_or(b"null");
            plugin.call::<&[u8], &[u8]>(INIT_HOOK, old).ok()?;
        }
        // Asked once: a command is part of what the plugin is, like its
        // hooks, and a rebuild asks again.
        let commands = plugin
            .call::<&[u8], Vec<u8>>(COMMANDS_HOOK, b"")
            .ok()
            .and_then(|reply| sonic_rs::from_slice::<Vec<PluginCommand>>(&reply).ok())
            .unwrap_or_default();
        let functions = if plugin.function_exists(FUNCTIONS_HOOK) {
            plugin
                .call::<&[u8], Vec<u8>>(FUNCTIONS_HOOK, b"")
                .ok()
                .and_then(|reply| sonic_rs::from_slice::<PluginFunctions>(&reply).ok())
                .unwrap_or_default()
        } else {
            PluginFunctions::default()
        };
        let action = plugin.function_exists(ACTION_HOOK);
        let view = plugin.function_exists(VIEW_HOOK);
        #[cfg(test)]
        BUILT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Self {
            stamp,
            plugin,
            saved: None,
            commands,
            functions,
            action,
            view,
        })
    }

    /// What it would hand its next instance: its `shroom_state` reply, when
    /// it has one and it is JSON (anything else is not passed on).
    fn state(&mut self) -> Option<Vec<u8>> {
        if !self.plugin.function_exists(STATE_HOOK) {
            return None;
        }
        let state = self.plugin.call::<&[u8], Vec<u8>>(STATE_HOOK, b"").ok()?;
        sonic_rs::from_slice::<sonic_rs::Value>(&state).ok()?;
        Some(state)
    }
}

/// The input of `shroom_command`: `{"name": "demo", "args": "...", "ctx":
/// {...}}`, the two strings escaped. `ctx` is JSON already.
fn command_payload(name: &str, args: &str, ctx: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + args.len() + ctx.len() + 32);
    out.extend_from_slice(b"{\"name\":");
    string(&mut out, name);
    out.extend_from_slice(b",\"args\":");
    string(&mut out, args);
    out.extend_from_slice(b",\"ctx\":");
    out.extend_from_slice(if ctx.is_empty() {
        b"null"
    } else {
        ctx.as_bytes()
    });
    out.push(b'}');
    out
}

/// The input of `shroom_call`: `{"name", "args", "ctx"}`; `args` and `ctx`
/// are JSON already.
fn call_payload(name: &str, args: &str, ctx: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + args.len() + ctx.len() + 32);
    out.extend_from_slice(b"{\"name\":");
    string(&mut out, name);
    out.extend_from_slice(b",\"args\":");
    out.extend_from_slice(if args.is_empty() {
        b"[]"
    } else {
        args.as_bytes()
    });
    out.extend_from_slice(b",\"ctx\":");
    out.extend_from_slice(if ctx.is_empty() {
        b"null"
    } else {
        ctx.as_bytes()
    });
    out.push(b'}');
    out
}

#[derive(serde::Deserialize)]
struct Lines {
    #[serde(default)]
    lines: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Text {
    #[serde(default)]
    text: String,
}

fn string(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    for ch in text.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            ch if (ch as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", ch as u32).as_bytes());
            }
            ch => {
                let mut bytes = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut bytes).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// How many plugins have been instantiated (tests check that a reload does
/// not rebuild the ones whose file did not change).
#[cfg(test)]
static BUILT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Ext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Plugins and their states held in Mycelium state: `entries` are
    /// (id, wasm bytes), `states` are (id, saved JSON).
    pub fn from_entries(entries: Vec<(String, Vec<u8>)>, states: Vec<(String, Vec<u8>)>) -> Self {
        let mut ext = Self::default();
        ext.memory = Some(entries.into_iter().collect());
        ext.memory_states = states.into_iter().collect();
        ext.reload_memory();
        ext.saved = Some(Instant::now());
        ext.dirty = true;
        ext
    }

    /// Where state changes go when plugins are Mycelium-backed.
    pub fn set_state_sink(&mut self, sink: Arc<dyn Fn(&str, &[u8]) + Send + Sync>) {
        self.state_sink = Some(sink);
    }

    /// Replace the Mycelium-held wasm and saved states, reloading changes.
    pub fn sync_entries(
        &mut self,
        entries: Vec<(String, Vec<u8>)>,
        states: Vec<(String, Vec<u8>)>,
    ) {
        self.memory = Some(entries.into_iter().collect());
        self.memory_states.extend(states);
        self.reload_memory();
    }

    fn reload_memory(&mut self) {
        self.checked = Some(Instant::now());
        let entries = self.memory.clone().unwrap_or_default();
        let mut names: Vec<String> = entries.keys().cloned().collect();
        names.sort();
        let mut old: HashMap<PathBuf, Loaded> = std::mem::take(&mut self.plugins)
            .into_iter()
            .map(|loaded| (loaded.stamp.0.clone(), loaded))
            .collect();
        let mut plugins = Vec::new();
        for name in names {
            let bytes = &entries[&name];
            let stamp = bytes_stamp(&name, bytes);
            let path = PathBuf::from(&name);
            let state = match old.remove(&path) {
                Some(loaded) if loaded.stamp == stamp => {
                    plugins.push(loaded);
                    continue;
                }
                Some(loaded) => self.retire(loaded),
                None => self.old_state(&path),
            };
            match Loaded::build_bytes(&name, bytes, state.as_deref()) {
                Some(mut loaded) => {
                    loaded.saved = state;
                    plugins.push(loaded);
                }
                None => {
                    if let Some(state) = state {
                        self.stash.insert(path, state);
                    }
                }
            }
        }
        for (_, loaded) in old {
            self.retire(loaded);
        }
        self.plugins = plugins;
        self.dirty = true;
    }

    /// Loads every `*.wasm` in `dir`, in name order, each from its saved state,
    /// and keeps watching it: a rebuilt or added plugin takes effect on the
    /// next action or frame, with no restart and no session lost. One that
    /// fails to load is skipped.
    pub fn load_dir(dir: impl AsRef<Path>) -> Self {
        let mut ext = Self::default();
        ext.dir = dir.as_ref().to_path_buf();
        ext.reload();
        ext.saved = Some(Instant::now());
        ext.dirty = true;
        ext
    }

    /// Loads one plugin from outside the watched directory: it starts from
    /// nothing, and its state is not kept.
    pub fn load(&mut self, wasm: impl AsRef<Path>) -> Result<(), extism::Error> {
        let path = wasm.as_ref().to_path_buf();
        let manifest = Manifest::new([Wasm::file(&path)]);
        let mut plugin = Plugin::new(manifest, vec![read_file_host()], true)?;
        if plugin.function_exists(INIT_HOOK) {
            plugin.call::<&[u8], &[u8]>(INIT_HOOK, b"null")?;
        }
        let action = plugin.function_exists(ACTION_HOOK);
        let view = plugin.function_exists(VIEW_HOOK);
        self.plugins.push(Loaded {
            stamp: file_stamp(&path),
            plugin,
            saved: None,
            commands: Vec::new(),
            functions: PluginFunctions::default(),
            action,
            view,
        });
        Ok(())
    }

    /// Loads the directory's plugins again, in name order: an unchanged one
    /// keeps running, a changed one hands its state to its new build, a new
    /// one starts from what was saved of it, a removed one has its state
    /// saved.
    fn reload(&mut self) {
        self.checked = Some(Instant::now());
        let mut old: HashMap<PathBuf, Loaded> = std::mem::take(&mut self.plugins)
            .into_iter()
            .map(|loaded| (loaded.stamp.0.clone(), loaded))
            .collect();
        let mut plugins = Vec::new();
        for stamp in stamp(&self.dir) {
            let path = stamp.0.clone();
            let state = match old.remove(&path) {
                // Untouched: keep the plugin that is already running.
                Some(loaded) if loaded.stamp == stamp => {
                    plugins.push(loaded);
                    continue;
                }
                Some(loaded) => self.retire(loaded),
                None => self.old_state(&path),
            };
            match Loaded::build(path.clone(), state.as_deref()) {
                Some(mut loaded) => {
                    loaded.saved = state;
                    plugins.push(loaded);
                }
                // It cannot start: its state waits for a build that can.
                None => {
                    if let Some(state) = state {
                        self.stash.insert(path, state);
                    }
                }
            }
        }
        // Whatever is left was removed from the directory.
        for (_, loaded) in old {
            self.retire(loaded);
        }
        self.plugins = plugins;
        // A rebuilt or new plugin may have migrated its state in init.
        self.dirty = true;
    }

    /// Takes an instance out of service: its state now (else the last one
    /// known), written to disk so nothing is lost.
    fn retire(&mut self, mut loaded: Loaded) -> Option<Vec<u8>> {
        let path = loaded.stamp.0.clone();
        let state = loaded.state().or_else(|| self.old_state(&path));
        if let Some(state) = &state
            && loaded.saved.as_ref() != Some(state)
        {
            self.write_plugin_state(&path, state);
        }
        state
    }

    fn write_plugin_state(&self, path: &Path, state: &[u8]) {
        if let Some(sink) = &self.state_sink {
            sink(&path.to_string_lossy(), state);
        } else if let Some(to) = self.state_path(path) {
            write_state(&to, state);
        }
    }

    /// The state a plugin left behind: kept from a build that could not
    /// start, else saved in Mycelium state or on disk.
    fn old_state(&mut self, path: &Path) -> Option<Vec<u8>> {
        if let Some(state) = self.stash.remove(path) {
            return Some(state);
        }
        let id = path.to_string_lossy().into_owned();
        if let Some(state) = self.memory_states.get(&id).cloned() {
            return sonic_rs::from_slice::<sonic_rs::Value>(&state)
                .ok()
                .map(|_| state);
        }
        if self.memory.is_some() {
            return None;
        }
        let state = std::fs::read(self.state_path(path)?).ok()?;
        sonic_rs::from_slice::<sonic_rs::Value>(&state).ok()?;
        Some(state)
    }

    /// Where `path`'s state is kept: `state/<name>.json` beside the plugins.
    fn state_path(&self, path: &Path) -> Option<PathBuf> {
        if self.dir.as_os_str().is_empty() {
            return None;
        }
        let name = path.file_stem()?;
        Some(self.dir.join("state").join(name).with_extension("json"))
    }

    /// The state files to write for state that moved since it was last
    /// written, updating the bookkeeping. The writing itself is the caller's,
    /// after the lock is dropped: a busy disk must not hold up the plugins
    /// for a frame, a command or an agent's call.
    fn save_states(&mut self) -> Vec<(PathBuf, Vec<u8>)> {
        self.saved = Some(Instant::now());
        self.dirty = false;
        let mut writes = Vec::new();
        for index in 0..self.plugins.len() {
            let Some(state) = self.plugins[index].state() else {
                continue;
            };
            if self.plugins[index].saved.as_ref() == Some(&state) {
                continue;
            }
            let path = self.plugins[index].stamp.0.clone();
            self.plugins[index].saved = Some(state.clone());
            if let Some(sink) = &self.state_sink {
                sink(&path.to_string_lossy(), &state);
            } else if let Some(to) = self.state_path(&path) {
                writes.push((to, state));
            }
        }
        writes
    }

    /// Writes every running plugin's state that changed since it was last
    /// written.
    pub fn save(&mut self) {
        for (to, state) in self.save_states() {
            write_state(&to, &state);
        }
    }

    /// State that moved, at most every two seconds, when anything was asked
    /// that could have changed it, as (path, bytes) to write. Runs on the
    /// saver thread (never a frame): asking a plugin for its state can be
    /// slow (the tasks plugin took ~200 ms with a full board).
    fn take_saves_if_due(&mut self) -> Vec<(PathBuf, Vec<u8>)> {
        if !self.dirty || self.saved.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
            return Vec::new();
        }
        self.save_states()
    }

    /// Reloads what changed, at most every 250 ms (editing a plugin is like
    /// the binary swapping itself in: it should not need a restart). State is
    /// saved by [`Self::save_if_due`] on a thread of its own, never here: a
    /// frame must not wait on a plugin call.
    fn refresh(&mut self) {
        if self.dir.as_os_str().is_empty() || self.memory.is_some() {
            return;
        }
        if self.checked.is_some_and(|at| at.elapsed() < RELOAD_EVERY) {
            return;
        }
        let now = stamp(&self.dir);
        let same = now.len() == self.plugins.len()
            && now.iter().zip(&self.plugins).all(|(a, b)| *a == b.stamp);
        if !same {
            self.reload();
        }
        self.checked = Some(Instant::now());
    }

    /// The skill catalog for a session's working directory, cached by
    /// the roots' stamp so a folder added mid-session shows up on its
    /// own (and a stamp check is cheaper than a scan every panel tick).
    fn catalog_for(&mut self, cwd: &str) -> std::sync::Arc<Vec<skills::Skill>> {
        let cwd_path = Path::new(cwd);
        if let Some((cached_cwd, _, skills)) = &self.skills_cache {
            if cached_cwd == cwd
                && self
                    .skills_checked
                    .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(250))
            {
                return skills.clone();
            }
        }
        let stamp = skills::stamp(&skills::roots(cwd_path));
        if let Some((cached_cwd, cached_stamp, skills)) = &self.skills_cache {
            if cached_cwd == cwd && *cached_stamp == stamp {
                self.skills_checked = Some(Instant::now());
                return skills.clone();
            }
        }
        let skills = std::sync::Arc::new(skills::catalog(cwd_path));
        self.skills_cache = Some((cwd.to_string(), stamp, skills.clone()));
        self.skills_checked = Some(Instant::now());
        skills
    }

    /// The ctx a plugin sees, with the skills catalog folded in: a
    /// guest has no filesystem, so the host counts the skills for the
    /// session's directory and hands the list over with every hook
    /// that takes a ctx (call, command, remind, settled, panel).
    fn enrich_ctx(&mut self, ctx: &str) -> String {
        let cwd = skills::extract_string_field(ctx, "cwd")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let catalog = self.catalog_for(&cwd);
        let arr = skills::to_json(&catalog);
        let trimmed = ctx.trim_end();
        let Some(body) = trimmed.strip_suffix('}') else {
            return ctx.to_string();
        };
        if body.trim_end().ends_with('{') {
            format!("{{\"skills\":{arr}}}")
        } else {
            format!("{body},\"skills\":{arr}}}")
        }
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// What every plugin adds to the model's `js` tool, in load order.
    pub fn functions(&mut self) -> Vec<PluginFunctions> {
        self.refresh();
        self.functions_snapshot()
    }

    /// What the running plugins offer without refreshing: read and cached
    /// off the lock, so starting a run never waits for a plugin state save.
    fn functions_snapshot(&self) -> Vec<PluginFunctions> {
        self.plugins
            .iter()
            .filter(|loaded| !loaded.functions.names.is_empty())
            .map(|loaded| loaded.functions.clone())
            .collect()
    }

    /// A plugin's declared commands without refreshing (see [`Self::commands`]).
    fn commands_snapshot(&self) -> Vec<PluginCommand> {
        self.plugins
            .iter()
            .flat_map(|loaded| loaded.commands.iter().cloned())
            .collect()
    }

    /// The model called `name` (a plugin's function) with `args` (a JSON
    /// array): the plugin's reply, `{"ok", "text"}` or `{"error"}`.
    pub fn call_function(&mut self, name: &str, args: &str, ctx: &str) -> Result<Vec<u8>, String> {
        let enriched = self.enrich_ctx(ctx);
        let ctx = enriched.as_str();
        self.refresh();
        let loaded = self
            .plugins
            .iter_mut()
            .find(|loaded| loaded.functions.names.iter().any(|n| n == name))
            .ok_or_else(|| format!("{name}: no plugin offers it (removed?)"))?;
        let reply = loaded
            .plugin
            .call::<&[u8], Vec<u8>>(CALL_HOOK, &call_payload(name, args, ctx));
        self.dirty = true;
        reply.map_err(|err| format!("{name}: the plugin failed: {err}"))
    }

    /// Runs a plugin's command in a session (`ctx`).
    pub fn command_in(&mut self, name: &str, args: &str, ctx: &str) -> Option<Dialog> {
        let enriched = self.enrich_ctx(ctx);
        let ctx = enriched.as_str();
        self.refresh();
        let index = self
            .plugins
            .iter()
            .position(|loaded| loaded.commands.iter().any(|command| command.name == name))?;
        let payload = command_payload(name, args, ctx);
        let reply = self.plugins[index]
            .plugin
            .call::<&[u8], Vec<u8>>(COMMAND_HOOK, &payload)
            .ok()?;
        self.dirty = true;
        if reply.is_empty() {
            return None;
        }
        sonic_rs::from_slice(&reply).ok()
    }

    /// Asks every plugin that has `hook`; the non-empty replies, in load order.
    fn ask(&mut self, hook: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        self.refresh();
        let mut replies = Vec::new();
        let mut called = false;
        for loaded in &mut self.plugins {
            if !loaded.plugin.function_exists(hook) {
                continue;
            }
            called = true;
            if let Ok(reply) = loaded.plugin.call::<&[u8], Vec<u8>>(hook, payload)
                && !reply.is_empty()
                && reply != b"null"
            {
                replies.push(reply);
            }
        }
        // Hooks asked here (a run starting or ending) can move a plugin's state.
        if called {
            self.dirty = true;
        }
        replies
    }

    /// What the plugins want the model reminded of as a run starts.
    pub fn remind(&mut self, ctx: &str) -> Vec<String> {
        let enriched = self.enrich_ctx(ctx);
        let ctx = enriched.as_str();
        self.ask(REMIND_HOOK, ctx.as_bytes())
            .iter()
            .filter_map(|reply| sonic_rs::from_slice::<Text>(reply).ok())
            .map(|text| text.text)
            .filter(|text| !text.trim().is_empty())
            .collect()
    }

    /// A run ended (`ctx` says how); every plugin hears it, the first that
    /// wants another run gets it.
    pub fn settled(&mut self, ctx: &str) -> Option<Continue> {
        let enriched = self.enrich_ctx(ctx);
        let ctx = enriched.as_str();
        self.ask(SETTLED_HOOK, ctx.as_bytes())
            .iter()
            .filter_map(|reply| sonic_rs::from_slice::<Continue>(reply).ok())
            .find(|next| !next.prompt.trim().is_empty())
    }

    /// The lines the plugins show above the message box for a session, each
    /// with the command it opens on a click (the plugin's first command;
    /// None when it offers none, so the line is one a click only reads).
    /// Asked plugin by plugin, not through `ask`: a plugin with no line
    /// of its own replies nothing, and zipping the surviving replies
    /// against every plugin would hand its neighbour's lines the wrong
    /// command to open (the tasks tally opened the goal card).
    pub fn panel(&mut self, ctx: &str) -> Vec<(String, Option<String>)> {
        let enriched = self.enrich_ctx(ctx);
        let ctx = enriched.as_str();
        self.refresh();
        let mut lines = Vec::new();
        for loaded in &mut self.plugins {
            if !loaded.plugin.function_exists(PANEL_HOOK) {
                continue;
            }
            let Ok(reply) = loaded
                .plugin
                .call::<&[u8], Vec<u8>>(PANEL_HOOK, ctx.as_bytes())
            else {
                continue;
            };
            if reply.is_empty() || reply == b"null" {
                continue;
            }
            let Ok(panel) = sonic_rs::from_slice::<Lines>(&reply) else {
                continue;
            };
            let opens = loaded.commands.first().map(|command| command.name.clone());
            lines.extend(panel.lines.into_iter().map(|line| (line, opens.clone())));
        }
        lines
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Runs `hook` through every plugin in load order, threading the payload
    /// through the chain. Errors and empty replies leave the payload alone.
    fn call(&mut self, hook: &str, mut payload: Vec<u8>) -> Vec<u8> {
        for loaded in &mut self.plugins {
            let asked = match hook {
                ACTION_HOOK => loaded.action,
                VIEW_HOOK => loaded.view,
                _ => true,
            };
            if !asked {
                continue;
            }
            if let Ok(reply) = loaded.plugin.call::<&[u8], Vec<u8>>(hook, &payload)
                && !reply.is_empty()
            {
                payload = reply;
            }
        }
        payload
    }
}

/// Quitting keeps every plugin's last state for the next start.
impl Drop for Ext {
    fn drop(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            self.save();
        }
    }
}

/// Writes a plugin's state, whole or not at all (through a temp file).
fn write_state(to: &Path, state: &[u8]) {
    let Some(parent) = to.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    let tmp = to.with_extension("json.tmp");
    if std::fs::write(&tmp, state).is_ok() {
        let _ = std::fs::rename(&tmp, to);
    }
}

/// Every `*.wasm` in `dir`, with its modification time and length: a rebuild
/// changes one of them, a plugin added or removed changes the list.
fn stamp(dir: &Path) -> Vec<Stamp> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut stamps: Vec<Stamp> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wasm"))
        .map(|path| file_stamp(&path))
        .collect();
    stamps.sort();
    stamps
}

/// One plugin file, with when it last changed and how long it is.
fn file_stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok();
    let changed = meta.as_ref().and_then(|meta| meta.modified().ok());
    let len = meta.map_or(0, |meta| meta.len());
    (path.to_path_buf(), changed, len)
}

fn bytes_stamp(id: &str, bytes: &[u8]) -> Stamp {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (PathBuf::from(id), None, hash)
}

impl Hooks for Ext {
    fn action(&mut self, action: Action) -> Option<Action> {
        // A rebuilt plugin is picked up here, before it is asked anything.
        self.refresh();
        // No plugin with the hook, no JSON - the common path costs nothing.
        if !self.plugins.iter().any(|loaded| loaded.action) {
            return Some(action);
        }
        let payload = self.call(ACTION_HOOK, sonic_rs::to_vec(&action).ok()?);
        self.dirty = true;
        sonic_rs::from_slice(&payload).ok()
    }

    fn view(&mut self, view: &mut View) {
        // Both hooks use sonic-rs: it wins from ~1 KB up (3.6 GB/s borrowed vs
        // 3.3 serde_json at 11 MB, see examples/json-bench.rs). Above ~10 MB the
        // win comes from borrowed `&str` fields, not from SIMD, so large
        // payloads should deserialize borrowed.
        self.refresh();
        // No plugin with the hook: the view is not even serialized (it holds
        // the whole transcript, and this runs every frame).
        if !self.plugins.iter().any(|loaded| loaded.view) {
            return;
        }
        let Ok(payload) = sonic_rs::to_vec(&*view) else {
            return;
        };
        self.dirty = true;
        if let Ok(decorated) = sonic_rs::from_slice(&self.call(VIEW_HOOK, payload)) {
            *view = decorated;
        }
    }

    fn event(&mut self, _event: &shroom_core::Event) {
        self.refresh();
    }

    fn commands(&mut self) -> Vec<PluginCommand> {
        self.refresh();
        self.commands_snapshot()
    }

    /// The plugin that declared the name runs it; its reply is the card.
    fn command(&mut self, name: &str, args: &str) -> Option<Dialog> {
        self.command_in(name, args, "")
    }

    fn flush(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            self.save();
        }
    }
}

/// One [`Ext`] for the window and the agent: the client's hooks hold a
/// clone, the agent thread calls the plugins' functions through another.
/// Each use holds the lock for one plugin call.
#[derive(Clone, Default)]
pub struct Shared {
    ext: Arc<Mutex<Ext>>,
    /// The last commands and model functions the plugins offered, kept
    /// outside the lock: opening the menu or starting a run uses them while
    /// the plugins are busy (a state save, an agent's plugin call).
    commands: Arc<Mutex<Vec<PluginCommand>>>,
    functions: Arc<Mutex<Vec<PluginFunctions>>>,
}

impl Shared {
    pub fn new(ext: Ext) -> Self {
        let shared = Self {
            commands: Arc::new(Mutex::new(ext.commands_snapshot())),
            functions: Arc::new(Mutex::new(ext.functions_snapshot())),
            ext: Arc::new(Mutex::new(ext)),
        };
        // State is saved here, off the UI and agent threads. try_lock keeps a
        // slow plugin state call from ever holding up a frame (the client
        // skips plugin decoration while the saver has the lock) or an agent
        // call longer than one state extraction; the state files are written
        // after the lock is dropped, so a busy disk holds nobody up either.
        let weak = Arc::downgrade(&shared.ext);
        let _ = std::thread::Builder::new()
            .name("shroom-ext-save".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(200));
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    let writes = match inner.try_lock() {
                        Ok(mut ext) => ext.take_saves_if_due(),
                        Err(_) => Vec::new(),
                    };
                    drop(inner);
                    for (to, state) in writes {
                        write_state(&to, &state);
                    }
                }
            });
        shared
    }

    /// The plugins, for one call (a poisoned lock still works: a panic in
    /// one call leaves the plugins as they were).
    /// Swap in a freshly loaded Ext (Mycelium plugins changed remotely).
    pub fn replace(&self, next: Ext) {
        let mut inner = self.ext.lock().unwrap_or_else(|err| err.into_inner());
        *inner = next;
        *self.commands.lock().unwrap_or_else(|err| err.into_inner()) = inner.commands_snapshot();
        *self.functions.lock().unwrap_or_else(|err| err.into_inner()) = inner.functions_snapshot();
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, Ext> {
        self.ext.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// The plugins if nobody is using them (a frame must not wait on a
    /// plugin call the agent thread is making).
    pub fn try_lock(&self) -> Option<std::sync::MutexGuard<'_, Ext>> {
        match self.ext.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The model's plugin functions: fresh if the plugins are free, else the
    /// last snapshot. Starting a run never waits for a state save.
    pub fn functions(&self) -> Vec<PluginFunctions> {
        match self.try_lock() {
            Some(mut ext) => {
                let functions = ext.functions();
                *self.functions.lock().unwrap_or_else(|err| err.into_inner()) = functions.clone();
                functions
            }
            None => self
                .functions
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone(),
        }
    }
}

impl Hooks for Shared {
    fn action(&mut self, action: Action) -> Option<Action> {
        // Never wait on a plugin call from the UI thread: if the plugins are
        // busy (a plugin call on the agent thread, the saver), this action
        // goes through untouched, as if no plugin had the hook.
        match self.try_lock() {
            Some(mut ext) => ext.action(action),
            None => Some(action),
        }
    }

    fn view(&mut self, view: &mut View) {
        if let Some(mut ext) = self.try_lock() {
            ext.view(view);
        }
    }

    fn event(&mut self, event: &shroom_core::Event) {
        if let Some(mut ext) = self.try_lock() {
            ext.event(event);
        }
    }

    fn commands(&mut self) -> Vec<PluginCommand> {
        // The menu opens now, with the last snapshot if the plugins are busy.
        match self.try_lock() {
            Some(mut ext) => {
                let commands = ext.commands();
                *self.commands.lock().unwrap_or_else(|err| err.into_inner()) = commands.clone();
                commands
            }
            None => self
                .commands
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone(),
        }
    }

    fn command(&mut self, name: &str, args: &str) -> Option<Dialog> {
        self.lock().command(name, args)
    }

    fn flush(&mut self) {
        self.lock().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wasm module that exports `shroom_view` and does nothing else: enough
    /// for the host to load a plugin.
    const PLUGIN: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
        0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type () -> ()
        0x03, 0x02, 0x01, 0x00, // one function of it
        0x07, 0x0f, 0x01, 0x0b, b's', b'h', b'r', b'o', b'o', b'm', b'_', b'v', b'i', b'e', b'w',
        0x00, 0x00, // exported as shroom_view
        0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b, // its empty body
    ];

    /// A plugin with one command: it declares `/demo` and answers it with a
    /// card. Its strings sit in its own memory, so it copies them out through
    /// the kernel, a byte at a time, as a PDK plugin would.
    const COMMANDS: &str = r#"

(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (data (i32.const 1024) "[{\"name\":\"demo\",\"about\":\"Open a card\"}]\00")
  (data (i32.const 2048) "{\"title\":\"demo\",\"lines\":[\"hello from a plugin\"]}\00")
  (func $say (param $from i32) (result i32)
    (local $out i64) (local $i i32) (local $len i32)
    (block $end
      (loop $scan
        (br_if $end (i32.eqz (i32.load8_u (i32.add (local.get $from) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.set $len (local.get $i))
    (local.set $out (call $alloc (i64.extend_i32_u (local.get $len))))
    (local.set $i (i32.const 0))
    (block $copied
      (loop $copy
        (br_if $copied (i32.ge_u (local.get $i) (local.get $len)))
        (call $store_u8
          (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
          (i32.load8_u (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (call $output_set (local.get $out) (i64.extend_i32_u (local.get $len)))
    (i32.const 0))
  (func (export "shroom_commands") (result i32) (call $say (i32.const 1024)))
  (func (export "shroom_command") (result i32) (call $say (i32.const 2048)))
)

"#;
    fn dir() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-ext-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_plugin_adds_a_command_and_answers_it() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        std::fs::write(dir.join("demo.wasm"), wat::parse_str(COMMANDS).unwrap()).unwrap();
        let mut ext = Ext::load_dir(&dir);

        let commands = ext.commands();
        assert_eq!(commands.len(), 1, "the menu has the plugin's command");
        assert_eq!(commands[0].name, "demo");
        assert_eq!(commands[0].about, "Open a card");

        let dialog = ext.command("demo", "").expect("a card came back");
        assert_eq!(dialog.title, "demo");
        assert_eq!(dialog.lines, vec!["hello from a plugin".to_string()]);
        assert!(ext.command("nope", "").is_none(), "nobody's command");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A plugin declaring one command and answering `shroom_panel` with
    /// `panel` (None: it exports the hook but replies nothing, the way
    /// the goal plugin does while it has no goal to show).
    fn panel_plugin(name: &str, panel: Option<&str>) -> Vec<u8> {
        let quoted = |text: &str| {
            let debug = format!("{:?}", text);
            format!("{}\\00\"", &debug[..debug.len() - 1])
        };
        let commands = format!("[{{\"name\":\"{name}\",\"about\":\"x\"}}]");
        let panel_fn = if panel.is_some() {
            "(func (export \"shroom_panel\") (result i32) (call $say (i32.const 3072)))"
        } else {
            "(func (export \"shroom_panel\") (result i32) (i32.const 0))"
        };
        let wat = format!(
            r#"(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (data (i32.const 1024) {})
  (data (i32.const 3072) {})
  (func $say (param $from i32) (result i32)
    (local $out i64) (local $i i32) (local $len i32)
    (block $end
      (loop $scan
        (br_if $end (i32.eqz (i32.load8_u (i32.add (local.get $from) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.set $len (local.get $i))
    (local.set $out (call $alloc (i64.extend_i32_u (local.get $len))))
    (local.set $i (i32.const 0))
    (block $copied
      (loop $copy
        (br_if $copied (i32.ge_u (local.get $i) (local.get $len)))
        (call $store_u8
          (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
          (i32.load8_u (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (call $output_set (local.get $out) (i64.extend_i32_u (local.get $len)))
    (i32.const 0))
  (func (export "shroom_commands") (result i32) (call $say (i32.const 1024)))
  {}
)"#,
            quoted(&commands),
            quoted(panel.unwrap_or("")),
            panel_fn
        );
        wat::parse_str(&wat).unwrap()
    }

    /// A panel line opens the command of the plugin that wrote it, even
    /// when an earlier plugin (goal before tasks, by file name) has no
    /// panel line of its own: the replies must stay paired with their
    /// plugins, or the tasks tally opens the goal card.
    #[test]
    fn a_panel_line_opens_its_own_plugins_command() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        std::fs::write(dir.join("a.wasm"), panel_plugin("goal", None)).unwrap();
        std::fs::write(
            dir.join("b.wasm"),
            panel_plugin("tasks", Some("{\"lines\":[\"doing thing\"]}")),
        )
        .unwrap();
        let mut ext = Ext::load_dir(&dir);
        assert_eq!(
            ext.panel("{}"),
            vec![("doing thing".to_string(), Some("tasks".to_string()))],
            "the line carries its own plugin's command"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rebuilt_plugin_takes_effect_without_a_restart() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        let mut ext = Ext::load_dir(&dir);
        assert!(ext.is_empty(), "nothing there yet");

        // A plugin dropped in is live on the next frame.
        std::fs::write(dir.join("a.wasm"), PLUGIN).unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 1, "the new plugin runs");

        // A second one joins it, in name order.
        std::fs::write(dir.join("b.wasm"), PLUGIN).unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 2);

        // A rebuild that does not load is dropped, never run stale.
        std::fs::write(dir.join("a.wasm"), b"not a wasm module").unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 1, "the broken one is gone");

        // And removing a plugin stops it running.
        std::fs::remove_file(dir.join("b.wasm")).unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert!(ext.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same module with an extra (ignored) custom section: a rebuild that
    /// still loads.
    const PLUGIN_V2: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version
        0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type () -> ()
        0x03, 0x02, 0x01, 0x00, // one function of it
        0x07, 0x0f, 0x01, 0x0b, b's', b'h', b'r', b'o', b'o', b'm', b'_', b'v', b'i', b'e', b'w',
        0x00, 0x00, // exported as shroom_view
        0x0a, 0x04, 0x01, 0x02, 0x00, 0x0b, // its empty body
        0x00, 0x02, 0x01, b'v', // custom section: v2
    ];

    /// The instantiation count is global: the tests that read it run one at a
    /// time.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn built() -> usize {
        BUILT.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[test]
    fn reloading_one_plugin_keeps_its_neighbours_state() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        std::fs::write(dir.join("a.wasm"), PLUGIN).unwrap();
        std::fs::write(dir.join("b.wasm"), PLUGIN).unwrap();
        let before = built();
        let mut ext = Ext::load_dir(&dir);
        assert_eq!(ext.len(), 2);
        assert_eq!(built() - before, 2, "one instance each");

        // Nothing changed: nothing is instantiated again.
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(built() - before, 2, "no change, no rebuild");

        // Rebuilding a leaves b's instance, and so its memory, alone.
        std::fs::write(dir.join("a.wasm"), PLUGIN_V2).unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 2);
        assert_eq!(built() - before, 3, "only the rebuilt plugin is new");

        // Removing b drops it alone.
        std::fs::remove_file(dir.join("b.wasm")).unwrap();
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 1);
        assert_eq!(built() - before, 3, "a kept running");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A plugin that remembers the last view it saw as its state, and on init
    /// takes its old state wrapped in `prefix` … `suffix` (a migration), returning
    /// `init` (non-zero: it refuses to start).
    fn keeper(prefix: &str, suffix: &str, init: i32) -> Vec<u8> {
        let quote = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        let wat = format!(
            r#"(module
  (import "extism:host/env" "input_length" (func $input_length (result i64)))
  (import "extism:host/env" "input_load_u8" (func $input_load_u8 (param i64) (result i32)))
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (global $len (mut i32) (i32.const 0))
  (data (i32.const 100000) "{prefix}")
  (data (i32.const 110000) "{suffix}")
  (func $take (param $at i32) (result i32)
    (local $i i64) (local $n i64)
    (local.set $n (call $input_length))
    (block $done (loop $next
      (br_if $done (i64.ge_u (local.get $i) (local.get $n)))
      (i32.store8 (i32.add (local.get $at) (i32.wrap_i64 (local.get $i)))
                  (call $input_load_u8 (local.get $i)))
      (local.set $i (i64.add (local.get $i) (i64.const 1)))
      (br $next)))
    (i32.add (local.get $at) (i32.wrap_i64 (local.get $n))))
  (func (export "shroom_init") (result i32)
    (local $end i32)
    (memory.copy (i32.const 0) (i32.const 100000) (i32.const {plen}))
    (local.set $end (call $take (i32.const {plen})))
    (memory.copy (local.get $end) (i32.const 110000) (i32.const {slen}))
    (global.set $len (i32.add (local.get $end) (i32.const {slen})))
    (i32.const {init}))
  (func (export "shroom_view") (result i32)
    (global.set $len (call $take (i32.const 0)))
    (i32.const 0))
  (func (export "shroom_state") (result i32)
    (local $out i64) (local $i i32)
    (local.set $out (call $alloc (i64.extend_i32_u (global.get $len))))
    (block $done (loop $next
      (br_if $done (i32.ge_u (local.get $i) (global.get $len)))
      (call $store_u8 (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
                      (i32.load8_u (local.get $i)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $next)))
    (call $output_set (local.get $out) (i64.extend_i32_u (global.get $len)))
    (i32.const 0)))"#,
            prefix = quote(prefix),
            suffix = quote(suffix),
            plen = prefix.len(),
            slen = suffix.len(),
        );
        wat::parse_str(wat).expect("the test plugin assembles")
    }

    /// What the running plugin would hand on, as text.
    fn state(ext: &mut Ext) -> String {
        let state = ext.plugins[0].state().expect("a state");
        String::from_utf8(state).unwrap()
    }

    fn titled(title: &str) -> View {
        View {
            title: title.into(),
            ..View::default()
        }
    }

    #[test]
    fn a_rebuild_migrates_the_old_state_and_a_restart_keeps_it() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        let plugin = dir.join("keeper.wasm");
        let saved = dir.join("state").join("keeper.json");
        std::fs::write(&plugin, keeper("", "", 0)).unwrap();

        // The very first start has nothing to migrate: init gets null.
        let mut ext = Ext::load_dir(&dir);
        assert_eq!(ext.len(), 1);
        assert_eq!(state(&mut ext), "null");
        ext.view(&mut titled("first"));
        assert!(state(&mut ext).contains(r#""title":"first""#));

        // A rebuild: the new build's init gets what the old one held, and
        // migrates it into its own shape.
        std::fs::write(&plugin, keeper(r#"{"v2":"#, "}", 0)).unwrap();
        ext.checked = None;
        ext.refresh();
        let migrated = state(&mut ext);
        assert!(
            migrated.starts_with(r#"{"v2":{"title":"first""#),
            "{migrated}"
        );
        assert!(
            std::fs::read_to_string(&saved).unwrap().contains("first"),
            "the state handed on is on disk too"
        );

        // Quitting writes it down; the next start begins from it.
        ext.view(&mut titled("second"));
        drop(ext);
        let mut ext = Ext::load_dir(&dir);
        let restarted = state(&mut ext);
        assert!(
            restarted.starts_with(r#"{"v2":{"title":"second""#),
            "{restarted}"
        );

        // A build whose init refuses does not run, and does not lose the
        // state: the next good build gets it.
        std::fs::write(&plugin, keeper("", "", 1)).unwrap();
        ext.checked = None;
        ext.refresh();
        assert!(ext.is_empty(), "a refused init is not run");
        std::fs::write(&plugin, keeper(r#"{"v3":"#, "}", 0)).unwrap();
        ext.checked = None;
        ext.refresh();
        let kept = state(&mut ext);
        assert!(
            kept.starts_with(r#"{"v3":{"v2":{"title":"second""#),
            "{kept}"
        );

        // Removed, its state is kept on disk for when it comes back.
        std::fs::remove_file(&plugin).unwrap();
        ext.checked = None;
        ext.refresh();
        assert!(ext.is_empty());
        let on_disk = std::fs::read_to_string(&saved).unwrap();
        assert!(on_disk.starts_with(r#"{"v3":"#), "{on_disk}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_state_that_is_not_json_is_not_handed_on() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        // A state file cut short (a crash mid-write before the temp file).
        std::fs::write(dir.join("keeper.wasm"), keeper("", "", 0)).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join("state").join("keeper.json"), "{broken").unwrap();
        let mut ext = Ext::load_dir(&dir);
        assert_eq!(state(&mut ext), "null", "a broken file reads as no state");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_directory_is_looked_at_at_most_every_quarter_second() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        let mut ext = Ext::load_dir(&dir);
        ext.view(&mut View::default());
        std::fs::write(dir.join("a.wasm"), PLUGIN).unwrap();
        ext.view(&mut View::default());
        assert!(ext.is_empty(), "no stat storm between frames");
        ext.checked = Some(Instant::now() - RELOAD_EVERY);
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 1, "a quarter second later it is in");
        // Every frame after that sees the same stamp: no reload.
        ext.view(&mut View::default());
        ext.checked = None;
        ext.view(&mut View::default());
        assert_eq!(ext.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commands_come_from_the_snapshot_while_the_plugins_are_busy() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        std::fs::write(dir.join("demo.wasm"), wat::parse_str(COMMANDS).unwrap()).unwrap();
        let shared = Shared::new(Ext::load_dir(&dir));
        let _busy = shared.lock();
        // Another thread (or a lock held by a state save) must not keep the
        // menu waiting: the last snapshot answers.
        let commands = Hooks::commands(&mut shared.clone());
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "demo");
        drop(_busy);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_saver_writes_state_the_frame_never_asks_for() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = dir();
        let saved = dir.join("state").join("keeper.json");
        std::fs::write(dir.join("keeper.wasm"), keeper("", "", 0)).unwrap();
        let mut ext = Ext::load_dir(&dir);

        ext.view(&mut titled("changed"));
        assert!(!saved.exists(), "a frame does not write state");
        // Even past the interval, refresh only looks at the directory.
        ext.saved = Some(Instant::now() - Duration::from_secs(10));
        ext.checked = None;
        ext.refresh();
        assert!(!saved.exists(), "refresh does not ask for state");
        for (to, state) in ext.take_saves_if_due() {
            super::write_state(&to, &state);
        }
        let on_disk = std::fs::read_to_string(&saved).expect("saved");
        assert!(on_disk.contains("changed"), "{on_disk}");

        // Nothing moved since: the next due check asks nothing.
        std::fs::remove_file(&saved).unwrap();
        ext.saved = Some(Instant::now() - Duration::from_secs(10));
        ext.plugins[0].saved = None;
        assert!(
            ext.take_saves_if_due().is_empty(),
            "clean plugins are left alone"
        );
        assert!(!saved.exists(), "clean plugins are left alone");

        // A view that changes state is saved again once due.
        ext.view(&mut titled("again"));
        for (to, state) in ext.take_saves_if_due() {
            super::write_state(&to, &state);
        }
        let on_disk = std::fs::read_to_string(&saved).expect("saved again");
        assert!(on_disk.contains("again"), "{on_disk}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
