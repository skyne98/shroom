//! Wasm extension host.
//!
//! Two hooks, both optional, both JSON in / JSON out — a plugin is any wasm
//! module (extism PDK, any language) that exports either:
//!
//! * `shroom_action` — receives an [`Action`], returns an [`Action`]. Empty reply
//!   keeps the previous value; `null` drops the action.
//! * `shroom_view` — receives the [`View`], returns a [`View`]. Add rows, change
//!   the status line, replace the title.
//!
//! That is the whole "extend anything" surface: every action and every frame
//! passes through here, and neither client knows plugins exist.
//!
//! The directory is watched: a rebuilt, added or removed plugin takes effect
//! on the next action or frame, with no restart and no session lost. A plugin's
//! state is its instance's memory and globals: it is kept across frames and
//! across other plugins' rebuilds, and only that plugin's own file changing
//! starts it again from scratch. Nothing is persisted to disk (plugins have no
//! filesystem access), so a restart begins everything empty.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use extism::{Function, Manifest, Plugin, Wasm};
use shroom_core::{Action, Hooks, View};

pub const ACTION_HOOK: &str = "shroom_action";
pub const VIEW_HOOK: &str = "shroom_view";

/// How often the directory is looked at, at most: a rebuilt plugin should
/// take effect on the next frame, not once per frame's worth of stats.
const RELOAD_EVERY: Duration = Duration::from_millis(250);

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
}

/// A loaded plugin with the file it came from: a plugin's state is its wasm
/// memory and globals, so one is only ever thrown away when *its* file
/// changes, never because a neighbour was rebuilt.
struct Loaded {
    stamp: Stamp,
    plugin: Plugin,
}

impl Loaded {
    /// Instantiates `path`'s module, remembering what the file looked like.
    fn build(path: PathBuf) -> Option<Self> {
        let (_, changed, len) = file_stamp(&path);
        let manifest = Manifest::new([Wasm::file(&path)]);
        let plugin = Plugin::new(manifest, Vec::<Function>::new(), true).ok()?;
        #[cfg(test)]
        BUILT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Self {
            stamp: (path, changed, len),
            plugin,
        })
    }
}

/// How many plugins have been instantiated (tests check that a reload does
/// not rebuild the ones whose file did not change).
#[cfg(test)]
static BUILT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Ext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads every `*.wasm` in `dir`, in name order, and keeps watching it:
    /// a rebuilt or added plugin takes effect on the next action or frame,
    /// with no restart and no session lost. One that fails to load is skipped.
    pub fn load_dir(dir: impl AsRef<Path>) -> Self {
        let mut ext = Self {
            dir: dir.as_ref().to_path_buf(),
            ..Self::default()
        };
        ext.reload();
        ext
    }

    pub fn load(&mut self, wasm: impl AsRef<Path>) -> Result<(), extism::Error> {
        let path = wasm.as_ref().to_path_buf();
        let manifest = Manifest::new([Wasm::file(&path)]);
        let plugin = Plugin::new(manifest, Vec::<Function>::new(), true)?;
        self.plugins.push(Loaded {
            stamp: file_stamp(&path),
            plugin,
        });
        Ok(())
    }

    /// Loads the directory's plugins again, in name order, keeping the
    /// instances whose file did not change (their memory and globals are
    /// their state).
    fn reload(&mut self) {
        self.checked = Some(Instant::now());
        let mut old: std::collections::HashMap<PathBuf, Loaded> = std::mem::take(&mut self.plugins)
            .into_iter()
            .map(|loaded| (loaded.stamp.0.clone(), loaded))
            .collect();
        let mut plugins = Vec::new();
        for stamp in stamp(&self.dir) {
            match old.remove(&stamp.0) {
                // Untouched: keep the plugin that is already running.
                Some(loaded) if loaded.stamp == stamp => plugins.push(loaded),
                _ => plugins.extend(Loaded::build(stamp.0)),
            }
        }
        // Whatever is left was removed from the directory.
        self.plugins = plugins;
    }

    /// Reloads what changed, at most every 250 ms: editing a plugin is like
    /// the binary swapping itself in, it should not need a restart.
    fn refresh(&mut self) {
        if self.checked.is_some_and(|at| at.elapsed() < RELOAD_EVERY) {
            return;
        }
        if self.dir.as_os_str().is_empty() {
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

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Runs `hook` through every plugin in load order, threading the payload
    /// through the chain. Errors and empty replies leave the payload alone.
    fn call(&mut self, hook: &str, mut payload: Vec<u8>) -> Vec<u8> {
        for loaded in &mut self.plugins {
            if let Ok(reply) = loaded.plugin.call::<&[u8], Vec<u8>>(hook, &payload)
                && !reply.is_empty()
            {
                payload = reply;
            }
        }
        payload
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

impl Hooks for Ext {
    fn action(&mut self, action: Action) -> Option<Action> {
        // A rebuilt plugin is picked up here, before it is asked anything.
        self.refresh();
        // No plugin, no JSON - the common path costs nothing.
        if self.plugins.is_empty() {
            return Some(action);
        }
        let payload = self.call(ACTION_HOOK, sonic_rs::to_vec(&action).ok()?);
        sonic_rs::from_slice(&payload).ok()
    }

    fn view(&mut self, view: &mut View) {
        // Both hooks use sonic-rs: it wins from ~1 KB up (3.6 GB/s borrowed vs
        // 3.3 serde_json at 11 MB, see examples/json-bench.rs). Above ~10 MB the
        // win comes from borrowed `&str` fields, not from SIMD, so large
        // payloads should deserialize borrowed.
        self.refresh();
        if self.plugins.is_empty() {
            return;
        }
        let Ok(payload) = sonic_rs::to_vec(&*view) else {
            return;
        };
        if let Ok(decorated) = sonic_rs::from_slice(&self.call(VIEW_HOOK, payload)) {
            *view = decorated;
        }
    }

    fn event(&mut self, _event: &shroom_core::Event) {
        self.refresh();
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

    fn dir() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-ext-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
}
