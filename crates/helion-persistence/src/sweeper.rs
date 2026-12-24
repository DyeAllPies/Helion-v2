//! A timer thread for expiry sweeps. Expired entries are hidden at read time
//! but stay on disk until something calls [`crate::Store::run_gc`].

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Runs a sweep on its own thread until dropped. A plain thread because a
/// sweep is blocking disk work and this crate has no async runtime.
pub struct Sweeper {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Sweeper {
    /// Calls `sweep` at once, so what expired while the process was down goes
    /// without waiting, then again after every `interval`.
    pub fn spawn(interval: Duration, mut sweep: impl FnMut() + Send + 'static) -> Sweeper {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::spawn(move || loop {
            sweep();
            match stopped.recv_timeout(interval) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            }
        });
        Sweeper {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Sweeper {
    /// Waits for an in-flight sweep, so no write is cut off by process exit.
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // A sweep that panicked has already been reported by the panic hook.
            let _ = thread.join();
        }
    }
}
