//! The last line of agent Terminals (capability `agent.last-line`): one worker thread reads
//! it from the agent's session file, off every connection and PTY thread, and publishes it in
//! the `terminals` list when it changed.
//!
//! A request reads now and once more after [`Config::last_line_retry`](super::Config), which
//! covers a transcript written after the hook that triggered the read. Requests for a
//! Terminal coalesce while one is pending. Each read first checks and links a session a Codex
//! hook reported (`session_link`), so that check runs here too, off the connection threads.

use super::registry::{Daemon, SaveError};
use super::terminal::Terminal;
use super::TestPoint;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::msg::{ChatItem, LastLineSender};
use xshell_protocol::LaunchSpec;

#[derive(Default)]
struct Job {
    /// Read as soon as the worker is free.
    now: bool,
    /// Read again at this time.
    retry_at: Option<Instant>,
}

#[derive(Default)]
struct Queue {
    jobs: HashMap<Uuid, Job>,
    stop: bool,
}

struct Inner {
    /// Set when the worker's loop has ended.
    done: Mutex<bool>,
    done_cv: Condvar,
    retry: Duration,
    queue: Mutex<Queue>,
    cv: Condvar,
    daemon: OnceLock<Weak<Daemon>>,
    /// Terminals whose automatic title could not be saved, and until when no new attempt is
    /// made (only this worker uses it).
    title_backoff: Mutex<HashMap<Uuid, Instant>>,
}

/// How long a Terminal's automatic title is not tried again after its save failed, so one
/// Terminal cannot keep the shared worker busy.
const TITLE_BACKOFF: Duration = Duration::from_secs(300);

/// How long [`LastLines::stop`] waits for the worker.
const STOP_WAIT: Duration = Duration::from_secs(3);

pub(crate) struct LastLines {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn lock(m: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl LastLines {
    pub fn new(retry: Duration) -> LastLines {
        LastLines {
            inner: Arc::new(Inner {
                done: Mutex::new(false),
                done_cv: Condvar::new(),
                retry,
                queue: Mutex::new(Queue::default()),
                cv: Condvar::new(),
                daemon: OnceLock::new(),
                title_backoff: Mutex::new(HashMap::new()),
            }),
            worker: Mutex::new(None),
        }
    }

    /// Serves `d` from now on: starts the worker. Requests made before are kept.
    pub fn bind(&self, d: Weak<Daemon>) {
        if self.inner.daemon.set(d).is_err() {
            return;
        }
        let inner = self.inner.clone();
        match std::thread::Builder::new()
            .name("last-line".into())
            .spawn(move || {
                inner.run();
                *inner.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
                inner.done_cv.notify_all();
            }) {
            Ok(h) => *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(h),
            Err(e) => crate::log!("ERROR", "cannot start the last-line worker: {e}"),
        }
    }

    /// Read `terminal`'s last line now and once more after the retry delay. Never blocks
    /// on I/O or on another lock: safe on any thread, also under the registry lock.
    pub fn request(&self, terminal: Uuid) {
        let mut q = lock(&self.inner.queue);
        if q.stop {
            return;
        }
        let job = q.jobs.entry(terminal).or_default();
        job.now = true;
        job.retry_at = Some(Instant::now() + self.inner.retry);
        drop(q);
        self.inner.cv.notify_all();
    }

    /// Stops the worker and waits for it, at most [`STOP_WAIT`]: a read in progress
    /// finishes first. A read stuck on the filesystem is left behind (it can change nothing
    /// once the registry is frozen).
    pub fn stop(&self) {
        {
            let mut q = lock(&self.inner.queue);
            q.stop = true;
            q.jobs.clear();
        }
        self.inner.cv.notify_all();
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(h) = worker else {
            return;
        };
        let until = Instant::now() + STOP_WAIT;
        let mut done = self.inner.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                crate::log!(
                    "WARN",
                    "the last-line worker did not stop in time; left behind"
                );
                return;
            }
            done = self
                .inner
                .done_cv
                .wait_timeout(done, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(done);
        let _ = h.join();
    }
}

impl Inner {
    fn run(&self) {
        let mut q = lock(&self.queue);
        loop {
            if q.stop {
                return;
            }
            let now = Instant::now();
            let due = q
                .jobs
                .iter()
                .find(|(_, j)| j.now)
                .or_else(|| {
                    q.jobs
                        .iter()
                        .find(|(_, j)| j.retry_at.is_some_and(|t| t <= now))
                })
                .map(|(id, _)| *id);
            if let Some(id) = due {
                if let Some(j) = q.jobs.get_mut(&id) {
                    if j.now {
                        j.now = false;
                    } else {
                        j.retry_at = None;
                    }
                    if !j.now && j.retry_at.is_none() {
                        q.jobs.remove(&id);
                    }
                }
                drop(q);
                self.read(id);
                q = lock(&self.queue);
                continue;
            }
            let next = q.jobs.values().filter_map(|j| j.retry_at).min();
            q = match next {
                Some(t) => {
                    self.cv
                        .wait_timeout(q, t.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.cv.wait(q).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// Read the listed Terminal's last line without any lock held, then store and publish it
    /// only if the same Terminal is still listed on the same session and agent: a line read
    /// for a session a `term.update` has since replaced is dropped.
    fn read(&self, id: Uuid) {
        let Some(d) = self.daemon.get().and_then(Weak::upgrade) else {
            return;
        };
        let Some(t) = d.reg.lock().unwrap().terminals.get(&id).cloned() else {
            return;
        };
        // A session the agent reported is linked first, so its line is the one read.
        super::session_link::resolve(&d, &t);
        let spec = t.spec();
        let want_title = fallback_titled(&t, &spec) && {
            let mut b = self.title_backoff.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            b.retain(|_, until| *until > now);
            !b.contains_key(&id)
        };
        let (at, title) =
            xshell_core::last_line::last_line_at_and_title(&d.ctx, &spec, want_title);
        // A user message the Daemon typed says who it came from (`super::attribution`).
        let line = at.map(|a| {
            let mut line = a.line;
            if let Some(e) = a.entry {
                let mut one = [e];
                let session = xshell_core::chat::stream_session(&spec);
                d.attribution.mark(id, session, &mut one);
                if let ChatItem::User { from: Some(f), .. } = &one[0].item {
                    line.sender = Some(LastLineSender {
                        skip: super::rights_mobile::skip_of(&line.text, f),
                        from: f.clone(),
                    });
                }
            }
            line
        });
        d.test_point(id, TestPoint::LastLineRead);
        let reg = d.reg.lock().unwrap();
        if !d.is_current(&reg, &t) {
            return;
        }
        let current = t.spec();
        if current.session_id != spec.session_id
            || current.direct_agent() != spec.direct_agent()
            || current.cwd != spec.cwd
        {
            return;
        }
        let changed = t.set_last_line(line);
        if let Some(title) = title.filter(|_| !reg.frozen && fallback_titled(&t, &current)) {
            let (spec, mut meta) = t.updated(None, None);
            meta.insert("title".into(), title.into());
            // Saved and published (with the last line) by the record update.
            match d.apply_record(&reg, &t, spec, meta) {
                Ok(()) | Err(SaveError::Uncertain(_)) => return,
                Err(e) => {
                    self.title_backoff
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id, Instant::now() + TITLE_BACKOFF);
                    crate::log!(
                        "WARN",
                        "terminal {id}: automatic title not updated: {}",
                        String::from(e)
                    )
                }
            }
        }
        if changed && !reg.frozen {
            d.broadcast_terminals(&reg);
        }
    }
}

/// Whether `t`'s automatic title is still the bare fallback for the session `spec` runs
/// (`Session <id>`), as listings gave it before the session had a prompt they could read
/// (Codex 0.174 rollouts before #154). Such a title is replaced by the session's real one;
/// any other automatic title is a Desktop's to keep, and a custom name is a separate key
/// that is never touched (Lesani/xshell#161).
fn fallback_titled(t: &Terminal, spec: &LaunchSpec) -> bool {
    let Some(sid) = xshell_core::chat::stream_session(spec) else {
        return false;
    };
    let (_, meta) = t.updated(None, None);
    meta.get("title").and_then(|v| v.as_str())
        == Some(xshell_core::last_line::fallback_title(sid).as_str())
}
