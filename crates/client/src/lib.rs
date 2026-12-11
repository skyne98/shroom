//! Client runtime shared by every frontend.

use std::sync::mpsc;

use shroom_core::{Action, App, Dialog, Doc, Effect, Event, Hooks, PluginCommand, View};

/// Where effects go. In-process today; a socket/daemon transport slots in here
/// without touching either client or the core.
pub trait Backend: Send {
    fn exec(&mut self, effect: Effect) -> Vec<Event>;
}

/// Work for the writer thread, which owns the backend: saves are
/// fire-and-forget (the newest per document wins, older ones never reach
/// disk), everything else waits for its events so Load and Drop keep
/// their synchronous meaning.
enum Job {
    Save(Doc),
    Effect(Effect, mpsc::Sender<Vec<Event>>),
    Swap(Box<dyn Backend + Send>),
    Flush(mpsc::Sender<()>),
}

fn flush_saves(
    saves: &mut Vec<Doc>,
    backend: &mut Box<dyn Backend + Send>,
    events: &mpsc::Sender<Event>,
) {
    for doc in saves.drain(..) {
        for event in backend.exec(Effect::Save(doc)) {
            let _ = events.send(event);
        }
    }
}

fn writer_loop(
    rx: mpsc::Receiver<Job>,
    events: mpsc::Sender<Event>,
    mut backend: Box<dyn Backend + Send>,
) {
    // Saves waiting out the burst, newest per document, in the order
    // each document was last saved: a streamed answer's chunks coalesce
    // into one write, and no other document's save is ever dropped.
    let mut saves: Vec<Doc> = Vec::new();
    loop {
        let first = match rx.recv() {
            Ok(job) => job,
            Err(_) => break,
        };
        // A burst taken whole: saves landing back to back (a streamed
        // answer's every chunk) coalesce into the last one.
        let mut burst = vec![first];
        while let Ok(job) = rx.try_recv() {
            burst.push(job);
        }
        for job in burst {
            match job {
                Job::Save(doc) => {
                    saves.retain(|pending| pending.id != doc.id);
                    saves.push(doc);
                }
                Job::Effect(effect, reply) => {
                    flush_saves(&mut saves, &mut backend, &events);
                    let _ = reply.send(backend.exec(effect));
                }
                Job::Swap(new) => {
                    flush_saves(&mut saves, &mut backend, &events);
                    backend = new;
                }
                Job::Flush(ack) => {
                    flush_saves(&mut saves, &mut backend, &events);
                    let _ = ack.send(());
                }
            }
        }
        flush_saves(&mut saves, &mut backend, &events);
    }
}

/// Owns the [`App`], routes actions through extension hooks, runs effects on
/// the backend, folds events back into state. A UI only calls
/// [`Client::dispatch`] and [`Client::view`].
pub struct Client {
    app: App,
    jobs: mpsc::Sender<Job>,
    events: mpsc::Receiver<Event>,
    hooks: Box<dyn Hooks>,
}

impl Client {
    pub fn new(backend: impl Backend + 'static) -> Self {
        Self::with_hooks(backend, Box::new(()))
    }

    pub fn with_hooks(backend: impl Backend + 'static, hooks: Box<dyn Hooks>) -> Self {
        let (jobs, rx) = mpsc::channel();
        let (events, from_writer) = mpsc::channel();
        std::thread::Builder::new()
            .name("shroom-writer".into())
            .spawn(move || writer_loop(rx, events, Box::new(backend) as Box<dyn Backend + Send>))
            .expect("spawn the save writer");
        Self {
            app: App::new(),
            jobs,
            events: from_writer,
            hooks,
        }
    }

    /// Point the client at another backend (the same app, another directory)
    /// and load what is there: a session that moved to another working
    /// directory finds the sessions that live in it. Queued saves land on
    /// the old backend first: the writer sees every job in order.
    pub fn rebind(&mut self, backend: impl Backend + 'static) {
        let _ = self.jobs.send(Job::Swap(Box::new(backend)));
        self.start();
    }

    /// Pull initial state from the backend.
    pub fn start(&mut self) {
        self.run(vec![Effect::Load]);
    }

    pub fn dispatch(&mut self, action: Action) {
        self.drain();
        let Some(action) = self.hooks.action(action) else {
            return;
        };
        let effects = self.app.dispatch(action);
        self.run(effects);
    }

    pub fn view(&mut self) -> View {
        self.drain();
        let mut view = self.app.view();
        self.hooks.view(&mut view);
        view
    }

    /// The commands plugins add to the one menu.
    pub fn commands(&mut self) -> Vec<PluginCommand> {
        self.hooks.commands()
    }

    /// Runs one of them: what it wants on screen, if anything.
    pub fn command(&mut self, name: &str, args: &str) -> Option<Dialog> {
        self.hooks.command(name, args)
    }

    pub fn app(&self) -> &App {
        &self.app
    }

    /// Lets the hooks write down what must outlive the process (see
    /// [`Hooks::flush`]).
    pub fn flush(&mut self) {
        let (ack, done) = mpsc::channel();
        if self.jobs.send(Job::Flush(ack)).is_ok() {
            let _ = done.recv();
        }
        self.drain();
        self.hooks.flush();
    }

    fn run(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                // A save never blocks the caller: the writer coalesces
                // back-to-back saves and its Saved events arrive with
                // the next drain.
                Effect::Save(doc) => {
                    let _ = self.jobs.send(Job::Save(doc));
                }
                effect => {
                    let (reply, answer) = mpsc::channel();
                    let _ = self.jobs.send(Job::Effect(effect, reply));
                    if let Ok(events) = answer.recv() {
                        for event in events {
                            self.apply(event);
                        }
                    }
                }
            }
        }
    }

    /// Fold events the writer finished since the last call into state.
    fn drain(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.apply(event);
        }
    }

    fn apply(&mut self, event: Event) {
        self.hooks.event(&event);
        self.app.apply(event);
    }
}

impl Drop for Client {
    /// Dropping lands every queued save, as it did when saves ran on the
    /// calling thread: a dropped client (a replaced session, a simulated
    /// crash) leaves the same files a synchronous save would have. Only
    /// a process death mid-write can still race the writer.
    fn drop(&mut self) {
        self.flush();
    }
}
