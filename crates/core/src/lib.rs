//! Shared domain: state machine, actions, effects, view model.
//!
//! No I/O, no rendering, no async. Clients render [`View`] and turn input into
//! [`Action`]; the backend executes [`Effect`] and reports [`Event`]. Everything
//! that is not pixels lives here, so the gpui and terminal clients are thin
//! renderers over the same state.

use serde::{Deserialize, Serialize};

pub type DocId = u64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub id: DocId,
    pub title: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    New,
    Select(DocId),
    Next,
    Prev,
    Rename(String),
    /// The same on a named document: a session renamed in another app, while
    /// this one reads a different session.
    RenameTo(DocId, String),
    /// Appends text to the selected document's body (chat transcript).
    Append(String),
    /// The same on a named document, selected or not: a session open in
    /// another app, whose turns arrive while the user reads this one.
    AppendTo(DocId, String),
    /// Cuts the selected document's body back to its first `len` bytes
    /// (rewinding the chat to before a prompt).
    Truncate(usize),
    /// The same on a named document.
    TruncateTo(DocId, usize),
    Close(DocId),
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    Load,
    Save(Doc),
    Drop(DocId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Loaded(Vec<Doc>),
    Saved(DocId),
    Dropped(DocId),
    Failed(String),
}

/// A command a plugin adds to the one menu: typing `/name` runs it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommand {
    /// Without the slash.
    pub name: String,
    /// One line, right of the name.
    pub about: String,
}

/// What a plugin's command put on screen: a card over everything, closed with
/// esc (or enter). Plain strings, so every client draws it its own way.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    pub title: String,
    pub lines: Vec<String>,
    /// A run to start with this message (a command that starts work, like
    /// `/goal <objective>`), shown as its note. With no lines, no card opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<Continue>,
}

/// Functions a plugin adds to the model's `js` tool (`tasks.create(...)`),
/// with the text that teaches the model to use them (system prompt).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFunctions {
    #[serde(default)]
    pub docs: String,
    #[serde(default)]
    pub names: Vec<String>,
}

/// What a plugin wants after a run settled: another run, with `prompt` as
/// the user's message and `note` as the line the transcript shows for it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continue {
    pub prompt: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tone {
    #[default]
    Normal,
    Muted,
    Accent,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub id: DocId,
    pub text: String,
    pub tone: Tone,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub title: String,
    pub rows: Vec<Row>,
    pub status: String,
    pub prompt: Option<String>,
    /// Body of the selected document, one entry per line. Shared: a frame
    /// asks for the view every tick, and cloning a whole session's lines
    /// per frame was a visible tax on long sessions.
    pub transcript: std::sync::Arc<Vec<String>>,
}

/// Extension seam: the client runtime passes every action and every view
/// through this, so a wasm plugin can add commands or decorate the UI without
/// either client knowing it exists.
pub trait Hooks {
    fn action(&mut self, action: Action) -> Option<Action> {
        Some(action)
    }
    fn view(&mut self, _view: &mut View) {}
    /// Commands to add to the one menu, in the order they should be offered.
    fn commands(&mut self) -> Vec<PluginCommand> {
        Vec::new()
    }
    /// Runs a command this hook offered: what it puts on screen, if anything.
    fn command(&mut self, _name: &str, _args: &str) -> Option<Dialog> {
        None
    }
    /// Every event the runtime applies, in order.
    fn event(&mut self, _event: &Event) {}
    /// The process is about to go (a quit, or an exec into a new binary,
    /// which runs no destructors): write down whatever must outlive it.
    fn flush(&mut self) {}
}

impl Hooks for () {}

/// Two hooks run in order: the first may rewrite or drop, the second sees the result.
impl<A: Hooks, B: Hooks> Hooks for (A, B) {
    fn action(&mut self, action: Action) -> Option<Action> {
        let action = self.0.action(action)?;
        self.1.action(action)
    }

    fn commands(&mut self) -> Vec<PluginCommand> {
        let mut commands = self.0.commands();
        commands.extend(self.1.commands());
        commands
    }

    /// The first hook that knows the name runs it.
    fn command(&mut self, name: &str, args: &str) -> Option<Dialog> {
        self.0
            .command(name, args)
            .or_else(|| self.1.command(name, args))
    }

    fn view(&mut self, view: &mut View) {
        self.0.view(view);
        self.1.view(view);
    }

    fn event(&mut self, event: &Event) {
        self.0.event(event);
        self.1.event(event);
    }

    fn flush(&mut self) {
        self.0.flush();
        self.1.flush();
    }
}

#[derive(Clone, Debug, Default)]
pub struct App {
    docs: Vec<Doc>,
    next_id: DocId,
    selected: Option<DocId>,
    status: String,
    /// The selected body split into lines, as last asked for: keyed by
    /// the document and its body's length + address, so steady frames
    /// clone the cached lines instead of re-splitting a whole session
    /// every frame. A grown body extends the cached lines when its
    /// head still fingerprints the same; anything else re-splits.
    split: std::cell::RefCell<Option<SplitLines>>,
}

/// The cached line split of a body (see App::split).
#[derive(Clone, Debug)]
struct SplitLines {
    doc: DocId,
    body_len: usize,
    ptr: usize,
    mark: u64,
    lines: std::sync::Arc<Vec<String>>,
}

/// One pass, two fingerprints: the whole body's and its first upto
/// bytes'. The prefix shares the body's opening words, so snapshot
/// the hash after those words and fold the prefix's last partial
/// word into the snapshot, instead of re-reading the head.
fn body_marks(body: &str, upto: usize) -> (u64, u64) {
    const PRIME: u64 = 0x100000001b3;
    const TAIL: u64 = 0x9e3779b97f4a7c15;
    let bytes = body.as_bytes();
    let upto = upto.min(bytes.len());
    let words = upto / 8;
    let mut hash = 0xcbf29ce484222325u64;
    let mut prefix_hash = hash;
    let mut chunks = bytes.chunks_exact(8);
    for (index, chunk) in (&mut chunks).enumerate() {
        if index == words {
            prefix_hash = hash;
        }
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        hash = (hash ^ word).wrapping_mul(PRIME);
    }
    if words >= bytes.len() / 8 {
        prefix_hash = hash;
    }
    let mut full = hash;
    for &b in chunks.remainder() {
        full = (full ^ u64::from(b)).wrapping_mul(PRIME);
    }
    let full = full ^ (bytes.len() as u64).wrapping_mul(TAIL);
    let mut prefix = prefix_hash;
    for &b in &bytes[words * 8..upto] {
        prefix = (prefix ^ u64::from(b)).wrapping_mul(PRIME);
    }
    let prefix = prefix ^ (upto as u64).wrapping_mul(TAIL);
    (full, prefix)
}

impl App {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Default::default()
        }
    }

    pub fn docs(&self) -> &[Doc] {
        &self.docs
    }

    pub fn selected(&self) -> Option<&Doc> {
        let id = self.selected?;
        self.docs.iter().find(|d| d.id == id)
    }

    pub fn dispatch(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::New => {
                let doc = Doc {
                    id: self.next_id,
                    title: format!("untitled-{}", self.next_id),
                    body: String::new(),
                };
                self.next_id += 1;
                self.selected = Some(doc.id);
                self.docs.push(doc.clone());
                vec![Effect::Save(doc)]
            }
            Action::Select(id) => {
                if self.docs.iter().any(|d| d.id == id) {
                    self.selected = Some(id);
                }
                Vec::new()
            }
            Action::Next => self.step(1),
            Action::Prev => self.step(-1),
            Action::Rename(title) => match self.selected {
                Some(id) => self.rename(id, title),
                None => Vec::new(),
            },
            Action::RenameTo(id, title) => self.rename(id, title),
            Action::Append(text) => match self.selected {
                Some(id) => self.append(id, text),
                None => Vec::new(),
            },
            Action::AppendTo(id, text) => self.append(id, text),
            Action::Truncate(len) => match self.selected {
                Some(id) => self.truncate(id, len),
                None => Vec::new(),
            },
            Action::TruncateTo(id, len) => self.truncate(id, len),
            Action::Close(id) => {
                self.docs.retain(|d| d.id != id);
                if self.selected == Some(id) {
                    self.selected = self.docs.first().map(|d| d.id);
                }
                vec![Effect::Drop(id)]
            }
            Action::Quit => Vec::new(),
        }
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Loaded(docs) => {
                self.next_id = docs.iter().map(|d| d.id).max().unwrap_or(0) + 1;
                self.selected = docs.first().map(|d| d.id);
                self.status = format!("{} docs", docs.len());
                self.docs = docs;
            }
            Event::Saved(id) => self.status = format!("saved {id}"),
            Event::Dropped(id) => self.status = format!("dropped {id}"),
            Event::Failed(err) => self.status = err,
        }
    }

    /// Names one document, and saves it.
    fn rename(&mut self, id: DocId, title: String) -> Vec<Effect> {
        let Some(doc) = self.docs.iter_mut().find(|doc| doc.id == id) else {
            return Vec::new();
        };
        doc.title = title;
        vec![Effect::Save(doc.clone())]
    }

    /// Appends to one document, and saves it: a session's transcript grows
    /// a turn at a time, whether the turn was typed here or arrived over the
    /// mesh.
    fn append(&mut self, id: DocId, text: String) -> Vec<Effect> {
        let Some(doc) = self.docs.iter_mut().find(|doc| doc.id == id) else {
            return Vec::new();
        };
        doc.body.push_str(&text);
        let saved = doc.clone();
        vec![Effect::Save(saved)]
    }

    /// Cuts one document back to its first `len` bytes (a rewind).
    fn truncate(&mut self, id: DocId, len: usize) -> Vec<Effect> {
        let Some(doc) = self.docs.iter_mut().find(|doc| doc.id == id) else {
            return Vec::new();
        };
        if len >= doc.body.len() || !doc.body.is_char_boundary(len) {
            return Vec::new();
        }
        doc.body.truncate(len);
        vec![Effect::Save(doc.clone())]
    }

    /// Selection moves in list order, the same for both clients.
    fn step(&mut self, delta: isize) -> Vec<Effect> {
        if self.docs.is_empty() {
            return Vec::new();
        }
        let current = self
            .selected
            .and_then(|id| self.docs.iter().position(|d| d.id == id))
            .unwrap_or(0);
        let len = self.docs.len() as isize;
        let next = (current as isize + delta).rem_euclid(len) as usize;
        self.selected = Some(self.docs[next].id);
        Vec::new()
    }

    /// The selected document's body, one entry per line (cached; see
    /// [`App::split`]). Shared behind an Arc: steady frames clone the
    /// pointer, not the session.
    fn split_lines(&self) -> std::sync::Arc<Vec<String>> {
        let Some(doc) = self.selected() else {
            return std::sync::Arc::new(Vec::new());
        };
        let body = &doc.body;
        let key = (doc.id, body.len(), body.as_ptr() as usize);
        let mut split = self.split.borrow_mut();
        let fresh = matches!(&*split, Some(c) if (c.doc, c.body_len, c.ptr) == key);
        if !fresh {
            // A grown body extends the cached lines: they are a true
            // prefix when the head fingerprints the same, so only the
            // lines after the last whole one split anew. Anything else
            // (another document, a shrink, a rewrite, lines a caller
            // still holds) splits whole.
            let mut extended = false;
            if matches!(&*split, Some(c) if c.doc == doc.id && body.len() >= c.body_len && body.is_char_boundary(c.body_len))
            {
                let (full_mark, prefix_mark) =
                    body_marks(body, split.as_ref().expect("checked").body_len);
                if prefix_mark == split.as_ref().expect("checked").mark {
                    if let Some(c) = split.as_mut() {
                        if let Some(lines) = std::sync::Arc::get_mut(&mut c.lines) {
                            let start = body[..c.body_len].rfind('\n').map_or(0, |at| at + 1);
                            let keep = body[..start].match_indices('\n').count();
                            lines.truncate(keep);
                            lines.extend(body[start..].lines().map(str::to_string));
                            c.body_len = body.len();
                            c.ptr = key.2;
                            c.mark = full_mark;
                            extended = true;
                        }
                    }
                }
            }
            if !extended {
                *split = Some(SplitLines {
                    doc: key.0,
                    body_len: key.1,
                    ptr: key.2,
                    mark: body_marks(body, 0).0,
                    lines: std::sync::Arc::new(body.lines().map(str::to_string).collect()),
                });
            }
        }
        split.as_ref().expect("just filled").lines.clone()
    }

    pub fn view(&self) -> View {
        View {
            title: "shroom".into(),
            rows: self
                .docs
                .iter()
                .map(|d| Row {
                    id: d.id,
                    text: d.title.clone(),
                    tone: if d.body.is_empty() {
                        Tone::Muted
                    } else {
                        Tone::Normal
                    },
                    selected: self.selected == Some(d.id),
                })
                .collect(),
            status: self.status.clone(),
            prompt: None,
            transcript: self.split_lines(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grown_body_extends_the_cached_lines() {
        let mut app = App::new();
        app.dispatch(Action::New);
        app.dispatch(Action::Append("one\ntwo\npar".into()));
        let view = app.view();
        let lines: Vec<&str> = view.transcript.iter().map(String::as_str).collect();
        assert_eq!(lines, ["one", "two", "par"]);
        // Growing the partial last line keeps the whole lines.
        app.dispatch(Action::Append("tial\nthree".into()));
        let view = app.view();
        let lines: Vec<&str> = view.transcript.iter().map(String::as_str).collect();
        assert_eq!(lines, ["one", "two", "partial", "three"]);
        // A shrink re-splits.
        app.dispatch(Action::Truncate(4));
        let view = app.view();
        let lines: Vec<&str> = view.transcript.iter().map(String::as_str).collect();
        assert_eq!(lines, ["one"]);
    }

    #[test]
    fn new_doc_is_selected_saved_and_rendered() {
        let mut app = App::new();
        assert!(matches!(app.dispatch(Action::New).as_slice(), [Effect::Save(d)] if d.id == 1));
        let view = app.view();
        assert_eq!(view.rows.len(), 1);
        assert!(view.rows[0].selected);

        app.apply(Event::Loaded(vec![Doc {
            id: 7,
            title: "a".into(),
            body: String::new(),
        }]));
        let effects = app.dispatch(Action::New);
        assert!(matches!(effects.as_slice(), [Effect::Save(d)] if d.id == 8));
        assert_eq!(app.view().rows.len(), 2);

        app.dispatch(Action::Append("hello\nworld\n".into()));
        assert_eq!(app.view().transcript.as_slice(), ["hello", "world"]);
        assert!(
            matches!(app.dispatch(Action::Truncate(6)).as_slice(), [Effect::Save(d)] if d.body == "hello\n")
        );
        assert!(
            app.dispatch(Action::Truncate(99)).is_empty(),
            "nothing to cut"
        );

        app.dispatch(Action::Close(8));
        assert_eq!(app.view().rows.len(), 1);
        assert_eq!(app.selected().unwrap().id, 7);
    }
}
