//! One background thread for file work, so the UI never waits on the disk.
//!
//! Work is queued from any thread and runs in order on the queue's thread.
//! `flush` waits for everything queued before it, which is what session
//! switches and quitting call.

use std::sync::mpsc::{self, Sender};
use std::thread;

type Work = Box<dyn FnOnce() + Send + 'static>;

enum Job {
    Work(Work),
    Flush(Sender<()>),
}

#[derive(Clone)]
enum Inner {
    Thread(Sender<Job>),
    Inline,
}

/// A FIFO of file work run on one background thread. Cheap to clone: every
/// clone feeds the same thread and flushes together.
#[derive(Clone)]
pub struct FileQueue {
    inner: Inner,
}

impl FileQueue {
    /// Starts the writer thread. If a thread cannot be started, work runs
    /// inline instead of being lost.
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = thread::Builder::new()
            .name("shroom-files".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        Job::Work(work) => work(),
                        // The channel is FIFO: everything queued ahead of this
                        // has already run.
                        Job::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => FileQueue {
                inner: Inner::Thread(tx),
            },
            Err(_) => FileQueue {
                inner: Inner::Inline,
            },
        }
    }

    /// Queues `work` to run in order on the writer thread.
    pub fn work(&self, work: impl FnOnce() + Send + 'static) {
        match &self.inner {
            Inner::Thread(tx) => {
                if let Err(err) = tx.send(Job::Work(Box::new(work))) {
                    // The thread is gone: do the work here rather than lose it.
                    if let Job::Work(work) = err.0 {
                        work();
                    }
                }
            }
            Inner::Inline => work(),
        }
    }

    /// Waits until everything queued before this call has finished. A thread
    /// that went away does not hang the caller: its ack is dropped with it.
    pub fn flush(&self) {
        if let Inner::Thread(tx) = &self.inner {
            let (ack, done) = mpsc::channel();
            if tx.send(Job::Flush(ack)).is_ok() {
                let _ = done.recv();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn work_runs_in_order_and_flush_waits_for_it() {
        let queue = FileQueue::spawn();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let first = seen.clone();
        queue.work(move || {
            let _ = gate_rx.recv();
            first.lock().unwrap().push(1);
        });
        let second = seen.clone();
        queue.work(move || second.lock().unwrap().push(2));
        // The caller returned while the first job is still gated: that is
        // the point of the queue.
        assert!(seen.lock().unwrap().is_empty());
        gate_tx.send(()).unwrap();
        queue.flush();
        assert_eq!(*seen.lock().unwrap(), vec![1, 2]);
    }

    #[test]
    fn a_slow_job_does_not_hold_up_the_caller() {
        let queue = FileQueue::spawn();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        queue.work(move || {
            let _ = gate_rx.recv();
        });
        let started = std::time::Instant::now();
        // Queueing and even flushing with nothing ahead? Flush would wait for
        // the gate; only queueing here must return at once.
        queue.work(|| {});
        assert!(started.elapsed() < Duration::from_millis(100));
        gate_tx.send(()).unwrap();
        queue.flush();
    }
}
