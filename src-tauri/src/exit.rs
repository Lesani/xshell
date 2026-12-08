//! One orderly exit per process, bounded by one deadline (Lesani/xshell#160).
//!
//! A process can be asked to exit from more than one place at once: the event loop's
//! `RunEvent::Exit`, the Desktop update's restart, and on Windows the end of the session
//! (`WM_ENDSESSION`, on the session-end window's thread). The first caller starts the cleanup
//! on a thread of its own and fixes the deadline; every caller then waits until that one
//! cleanup has finished or the deadline has passed, never longer. So a second caller cannot
//! let the process end while the first one's Daemon still drains, and a cleanup step that
//! blocks (a lock held by a slow start, a stalled log write) cannot hold the exit past the
//! deadline.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub struct ExitGate {
    started: AtomicBool,
    deadline: OnceLock<Instant>,
    done: Mutex<bool>,
    finished: Condvar,
}

/// This process's exit.
pub static EXIT: ExitGate = ExitGate::new();

impl ExitGate {
    pub const fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            deadline: OnceLock::new(),
            done: Mutex::new(false),
            finished: Condvar::new(),
        }
    }

    /// Whether an exit has begun.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub fn started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// The first call fixes the deadline (`within` from now) and runs `cleanup(deadline)` on
    /// a thread of its own; later calls only wait (their `cleanup` is dropped). Returns
    /// whether the cleanup finished before the deadline.
    pub fn run(
        &'static self,
        within: Duration,
        cleanup: impl FnOnce(Instant) + Send + 'static,
    ) -> bool {
        let deadline = *self.deadline.get_or_init(|| Instant::now() + within);
        if !self.started.swap(true, Ordering::SeqCst) {
            let spawned = std::thread::Builder::new()
                .name("orderly-exit".into())
                .spawn(move || {
                    cleanup(deadline);
                    *self.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.finished.notify_all();
                });
            if spawned.is_err() {
                return false;
            }
        }
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            done = self
                .finished
                .wait_timeout(done, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn gate() -> &'static ExitGate {
        Box::leak(Box::new(ExitGate::new()))
    }

    /// Two exits at once: one cleanup, and both wait for it.
    #[test]
    fn competing_exits_share_one_cleanup_and_both_wait_for_it() {
        let g = gate();
        let runs = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let (r, f) = (runs.clone(), finished.clone());
        let first = std::thread::spawn(move || {
            g.run(Duration::from_secs(5), move |_| {
                r.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                f.store(true, Ordering::SeqCst);
            })
        });
        std::thread::sleep(Duration::from_millis(50));
        let r = runs.clone();
        assert!(g.run(Duration::from_secs(5), move |_| {
            r.fetch_add(1, Ordering::SeqCst);
        }));
        // The second caller returned only after the first one's cleanup finished.
        assert!(finished.load(Ordering::SeqCst));
        assert!(first.join().unwrap());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A cleanup that blocks does not hold any caller past the one deadline, which the
    /// first call fixed (a later call's longer bound does not extend it).
    #[test]
    fn a_blocked_cleanup_ends_at_the_first_deadline() {
        let g = gate();
        let t = Instant::now();
        assert!(!g.run(Duration::from_millis(300), |_| {
            std::thread::sleep(Duration::from_secs(30))
        }));
        assert!(!g.run(Duration::from_secs(30), |_| {}));
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(3),
            "{took:?}"
        );
    }

    #[test]
    fn the_cleanup_gets_the_deadline() {
        let g = gate();
        let t = Instant::now();
        let seen = Arc::new(Mutex::new(None));
        let s = seen.clone();
        assert!(g.run(Duration::from_secs(2), move |d| {
            *s.lock().unwrap() = Some(d)
        }));
        let d = seen.lock().unwrap().unwrap();
        assert!(d >= t + Duration::from_secs(2) && d < t + Duration::from_secs(3));
    }
}
