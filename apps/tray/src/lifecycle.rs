//! Starting and stopping the engine, one transition at a time.
//!
//! Sleep (stop) and wake or the retry timer (start) come from different
//! threads. Without ordering, a start could pass the "halted?" check, sleep
//! could then find no engine to stop, and the start would publish a running
//! engine during sleep. Here every start and stop holds one transition lock
//! from its check to its end, so a stop always sees (and stops) an engine
//! whose start began before it, and a start that comes after a stop sees the
//! halt. The engine slot itself has its own short lock, so the menu and the
//! window never wait for a transition.

use std::sync::{Mutex, MutexGuard};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// How a start ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Started<E> {
    /// Running now.
    Yes,
    /// Halted (asleep, quitting) or already running: nothing done.
    Skipped,
    /// The engine refused to start.
    Failed(E),
}

/// The engine slot and the halt flag, changed only through transitions.
pub struct Lifecycle<H> {
    transition: Mutex<()>,
    state: Mutex<Slot<H>>,
}

struct Slot<H> {
    halted: bool,
    engine: Option<H>,
}

impl<H: Clone> Lifecycle<H> {
    pub const fn new() -> Self {
        Self {
            transition: Mutex::new(()),
            state: Mutex::new(Slot {
                halted: false,
                engine: None,
            }),
        }
    }

    /// The running engine, if any (never waits for a transition).
    pub fn get(&self) -> Option<H> {
        lock(&self.state).engine.clone()
    }

    /// Starts with `start` unless halted or already running.
    pub fn start<E>(&self, start: impl FnOnce() -> Result<H, E>) -> Started<E> {
        let _t = lock(&self.transition);
        {
            let s = lock(&self.state);
            if s.halted || s.engine.is_some() {
                return Started::Skipped;
            }
        }
        match start() {
            Ok(h) => {
                lock(&self.state).engine = Some(h);
                Started::Yes
            }
            Err(e) => Started::Failed(e),
        }
    }

    /// Takes the engine out and stops it with `stop`; `halt`: stay stopped
    /// until [`Lifecycle::resume`].
    pub fn stop(&self, halt: bool, stop: impl FnOnce(H)) {
        let _t = lock(&self.transition);
        let engine = {
            let mut s = lock(&self.state);
            if halt {
                s.halted = true;
            }
            s.engine.take()
        };
        if let Some(h) = engine {
            stop(h);
        }
    }

    /// Runs `f` with the running engine (or `None`) while no start or stop
    /// can happen: a setting change applied to the engine and remembered for
    /// the next start in `f` is therefore never lost between an engine that
    /// is being replaced and its successor. `f` must not start, stop or call
    /// back into this lifecycle (the lock is not re-entrant).
    pub fn with_engine<R>(&self, f: impl FnOnce(Option<&H>) -> R) -> R {
        let _t = lock(&self.transition);
        let engine = lock(&self.state).engine.clone();
        f(engine.as_ref())
    }

    /// Ends a halt (wake from sleep); the caller starts the engine next.
    pub fn resume(&self) {
        let _t = lock(&self.transition);
        lock(&self.state).halted = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Astra, 2d.3 review: a start that is under way when sleep stops the
    /// engine must not leave a running engine behind.
    #[test]
    fn a_stop_during_a_start_leaves_nothing_running() {
        let life = Arc::new(Lifecycle::<u32>::new());
        let stopped = Arc::new(AtomicUsize::new(0));
        let (begun_tx, begun_rx) = std::sync::mpsc::channel();
        let starter = {
            let life = life.clone();
            std::thread::spawn(move || {
                life.start(|| {
                    begun_tx.send(()).unwrap();
                    // A slow start (taking the lock, spawning the thread).
                    std::thread::sleep(Duration::from_millis(300));
                    Ok::<_, ()>(7)
                })
            })
        };
        begun_rx.recv().unwrap();
        // Sleep arrives while the start is under way.
        let s = stopped.clone();
        life.stop(true, |h| {
            assert_eq!(h, 7);
            s.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(starter.join().unwrap(), Started::Yes);
        assert_eq!(life.get(), None, "nothing may run while halted");
        assert_eq!(
            stopped.load(Ordering::SeqCst),
            1,
            "the new engine was stopped"
        );
        // Halted: a later start (the retry timer) does nothing.
        assert_eq!(life.start(|| Ok::<_, ()>(8)), Started::Skipped);
        // Wake: starts again.
        life.resume();
        assert_eq!(life.start(|| Ok::<_, ()>(9)), Started::Yes);
        assert_eq!(life.get(), Some(9));
        assert_eq!(life.start(|| Ok::<_, ()>(10)), Started::Skipped);
        assert_eq!(life.start(|| Err::<u32, _>("x")), Started::Skipped);
        life.stop(false, |_| {});
        assert_eq!(
            life.start(|| Err::<u32, _>("busy")),
            Started::Failed("busy")
        );
    }

    /// Astra, review of 1b1eaf8: a setting change must not run while the
    /// engine is being replaced (it would reach the old engine, and the new
    /// one would start from a choice recorded too late). `with_engine` waits
    /// for a stop or start under way and then sees the engine as it is after.
    #[test]
    fn a_setting_change_waits_for_a_transition() {
        let life = Arc::new(Lifecycle::<u32>::new());
        assert_eq!(life.start(|| Ok::<_, ()>(1)), Started::Yes);
        for (stop, want) in [(true, None), (false, Some(2))] {
            let (begun_tx, begun_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            let mover = {
                let life = life.clone();
                std::thread::spawn(move || {
                    if stop {
                        life.stop(false, |_| {
                            begun_tx.send(()).unwrap();
                            go_rx.recv().unwrap();
                        });
                    } else {
                        life.start(|| {
                            begun_tx.send(()).unwrap();
                            go_rx.recv().unwrap();
                            Ok::<_, ()>(2)
                        });
                    }
                })
            };
            begun_rx.recv().unwrap();
            let done = Arc::new(AtomicUsize::new(0));
            let changer = {
                let (life, done) = (life.clone(), done.clone());
                std::thread::spawn(move || {
                    life.with_engine(|h| {
                        done.store(1, Ordering::SeqCst);
                        h.copied()
                    })
                })
            };
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(
                done.load(Ordering::SeqCst),
                0,
                "the change must wait for the transition"
            );
            go_tx.send(()).unwrap();
            mover.join().unwrap();
            assert_eq!(changer.join().unwrap(), want, "sees the engine after it");
        }
    }
}
