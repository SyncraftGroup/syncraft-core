//! Progress reporting for long operations.
//!
//! Core code used to depend on [`indicatif`] directly, which meant a GUI had no
//! way to show what was happening. Operations now talk to this trait; the
//! terminal implementation lives in [`crate::download::UiProgress`], and the
//! desktop app provides its own sink that forwards into the UI thread.
//!
//! Frontends should prefer [`ChannelProgress`], which turns the trait into a
//! coalesced stream of [`ProgressEvent`] values.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// A sink for install/download progress.
///
/// Every method has a no-op default so a caller only has to implement what it
/// cares about. Implementations must be cheap and non-blocking: they are called
/// from async download tasks.
pub trait Progress: Send + Sync {
    /// Total number of files for the current phase.
    fn set_total(&self, _total: u64) {}

    /// Grow the total (used when more files are discovered mid-flight).
    fn add_total(&self, _n: u64) {}

    /// One file finished.
    fn overall_inc(&self) {}

    /// The phase finished.
    fn overall_finish(&self, _msg: &str) {}

    /// Start an indeterminate step ("Fetching version manifest...").
    fn spinner(&self, _msg: &str) {}

    /// The current indeterminate step finished.
    fn spinner_done(&self, _msg: &str) {}

    /// A file download started. `size` may be 0 when unknown.
    fn file_start(&self, _name: &str, _size: u64) {}

    /// The exact size became known (HTTP `Content-Length`).
    fn file_total(&self, _name: &str, _total: u64) {}

    /// Bytes arrived for a file. Additive.
    fn file_inc(&self, _name: &str, _bytes: u64) {}

    /// A file download finished (successfully or not).
    fn file_done(&self, _name: &str) {}

    /// A file download failed after all retries. The default treats it as
    /// finished so simple sinks do not leave a stale row behind.
    fn file_failed(&self, name: &str, _error: &str) {
        self.file_done(name);
    }
}

/// A structured progress event for UI frontends.
///
/// `FileProgress` is coalesced per file (see [`ChannelProgress`]), so a UI can
/// repaint at ~10 Hz without receiving one event per network chunk. Lifecycle
/// events (`FileStarted`, `FileFinished`, ...) are emitted immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressEvent {
    /// The batch's file count is known or grew.
    FilesTotal { total: u64 },
    /// A file started downloading.
    FileStarted { id: String, size: u64 },
    /// The exact file size is known.
    FileTotal { id: String, total: u64 },
    /// Coalesced byte update. `downloaded` and `total` are cumulative.
    FileProgress {
        id: String,
        delta: u64,
        downloaded: u64,
        total: u64,
    },
    /// A file finished successfully.
    FileFinished { id: String },
    /// A file failed after all retries.
    FileFailed { id: String, error: String },
    /// Overall file counter changed.
    FilesDone { done: u64, total: u64 },
    /// An indeterminate step started.
    Spinner { message: String },
    /// The indeterminate step finished.
    SpinnerDone,
    /// The whole phase finished.
    BatchFinished { message: String },
}

struct FileState {
    total: u64,
    downloaded: u64,
    pending: u64,
    last_emit: Instant,
}

struct ChannelState {
    files_total: u64,
    files_done: u64,
    files: HashMap<String, FileState>,
}

/// A [`Progress`] implementation that forwards events to a channel.
///
/// ```no_run
/// use syncraft_core::progress::{ChannelProgress, ProgressEvent};
///
/// # async fn run() {
/// let (progress, mut events) = ChannelProgress::new();
/// // pass `progress` to the installer / downloader
/// while let Some(event) = events.recv().await {
///     match event {
///         ProgressEvent::FileProgress { id, downloaded, total, .. } => {
///             // update a UI row
///         }
///         _ => {}
///     }
/// }
/// # }
/// ```
pub struct ChannelProgress {
    tx: UnboundedSender<ProgressEvent>,
    interval: Duration,
    state: Mutex<ChannelState>,
}

impl ChannelProgress {
    /// Creates a sink that coalesces byte updates to roughly 10 Hz.
    pub fn new() -> (Self, UnboundedReceiver<ProgressEvent>) {
        Self::with_interval(Duration::from_millis(100))
    }

    /// Creates a sink with a custom coalescing interval.
    ///
    /// `Duration::ZERO` emits every byte update, which is useful in tests.
    pub fn with_interval(interval: Duration) -> (Self, UnboundedReceiver<ProgressEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                interval,
                state: Mutex::new(ChannelState {
                    files_total: 0,
                    files_done: 0,
                    files: HashMap::new(),
                }),
            },
            rx,
        )
    }

    fn flush(&self, id: &str, file: &mut FileState) {
        if file.pending == 0 {
            return;
        }
        let delta = std::mem::take(&mut file.pending);
        let _ = self.tx.send(ProgressEvent::FileProgress {
            id: id.to_string(),
            delta,
            downloaded: file.downloaded,
            total: file.total,
        });
    }
}

impl Progress for ChannelProgress {
    fn set_total(&self, total: u64) {
        let mut state = self.state.lock().unwrap();
        state.files_total = total;
        drop(state);
        let _ = self.tx.send(ProgressEvent::FilesTotal { total });
    }

    fn add_total(&self, n: u64) {
        let mut state = self.state.lock().unwrap();
        state.files_total = state.files_total.saturating_add(n);
        let total = state.files_total;
        drop(state);
        let _ = self.tx.send(ProgressEvent::FilesTotal { total });
    }

    fn overall_inc(&self) {
        let mut state = self.state.lock().unwrap();
        state.files_done = state.files_done.saturating_add(1);
        let done = state.files_done;
        let total = state.files_total;
        drop(state);
        let _ = self.tx.send(ProgressEvent::FilesDone { done, total });
    }

    fn overall_finish(&self, msg: &str) {
        let _ = self.tx.send(ProgressEvent::BatchFinished {
            message: msg.to_string(),
        });
    }

    fn spinner(&self, msg: &str) {
        let _ = self.tx.send(ProgressEvent::Spinner {
            message: msg.to_string(),
        });
    }

    fn spinner_done(&self, _msg: &str) {
        let _ = self.tx.send(ProgressEvent::SpinnerDone);
    }

    fn file_start(&self, name: &str, size: u64) {
        let mut state = self.state.lock().unwrap();
        state.files.insert(
            name.to_string(),
            FileState {
                total: size,
                downloaded: 0,
                pending: 0,
                last_emit: Instant::now(),
            },
        );
        drop(state);
        let _ = self.tx.send(ProgressEvent::FileStarted {
            id: name.to_string(),
            size,
        });
    }

    fn file_total(&self, name: &str, total: u64) {
        let mut state = self.state.lock().unwrap();
        let existed = state.files.contains_key(name);
        let file = state.files.entry(name.to_string()).or_insert(FileState {
            total,
            downloaded: 0,
            pending: 0,
            last_emit: Instant::now(),
        });
        file.total = total;
        drop(state);
        if !existed {
            let _ = self.tx.send(ProgressEvent::FileStarted {
                id: name.to_string(),
                size: total,
            });
        }
        let _ = self.tx.send(ProgressEvent::FileTotal {
            id: name.to_string(),
            total,
        });
    }

    fn file_inc(&self, name: &str, bytes: u64) {
        let mut state = self.state.lock().unwrap();
        let Some(file) = state.files.get_mut(name) else {
            return;
        };
        file.downloaded = file.downloaded.saturating_add(bytes);
        file.pending = file.pending.saturating_add(bytes);
        if self.interval.is_zero() || file.last_emit.elapsed() >= self.interval {
            file.last_emit = Instant::now();
            self.flush(name, file);
        }
    }

    fn file_done(&self, name: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(mut file) = state.files.remove(name) {
            self.flush(name, &mut file);
        }
        drop(state);
        let _ = self.tx.send(ProgressEvent::FileFinished {
            id: name.to_string(),
        });
    }

    fn file_failed(&self, name: &str, error: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(mut file) = state.files.remove(name) {
            self.flush(name, &mut file);
        }
        drop(state);
        let _ = self.tx.send(ProgressEvent::FileFailed {
            id: name.to_string(),
            error: error.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(rx: &mut UnboundedReceiver<ProgressEvent>) -> Vec<ProgressEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn coalesces_byte_updates_until_a_lifecycle_event() {
        let (progress, mut rx) = ChannelProgress::with_interval(Duration::from_secs(60));
        progress.set_total(1);
        progress.file_start("a.jar", 100);
        progress.file_inc("a.jar", 10);
        progress.file_inc("a.jar", 20);
        // No FileProgress yet: the interval has not elapsed.
        let events = drain(&mut rx);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ProgressEvent::FileProgress { .. }))
        );

        progress.file_done("a.jar");
        let events = drain(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::FileProgress {
                delta: 30,
                downloaded: 30,
                total: 100,
                ..
            }
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProgressEvent::FileFinished { .. }))
        );
    }

    #[test]
    fn zero_interval_emits_every_update() {
        let (progress, mut rx) = ChannelProgress::with_interval(Duration::ZERO);
        progress.file_start("a.jar", 100);
        progress.file_inc("a.jar", 10);
        progress.file_inc("a.jar", 20);
        let events = drain(&mut rx);
        let updates: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, ProgressEvent::FileProgress { .. }))
            .collect();
        assert_eq!(updates.len(), 2);
        assert!(matches!(
            updates[1],
            ProgressEvent::FileProgress {
                delta: 20,
                downloaded: 30,
                ..
            }
        ));
    }

    #[test]
    fn emits_lifecycle_and_overall_events() {
        let (progress, mut rx) = ChannelProgress::with_interval(Duration::ZERO);
        progress.add_total(2);
        progress.file_start("a.jar", 100);
        progress.file_total("a.jar", 100);
        progress.file_inc("a.jar", 100);
        progress.file_done("a.jar");
        progress.overall_inc();
        progress.file_start("b.jar", 0);
        progress.file_failed("b.jar", "boom");
        progress.overall_inc();
        progress.overall_finish("done");

        let events = drain(&mut rx);
        assert!(matches!(events[0], ProgressEvent::FilesTotal { total: 2 }));
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::FileStarted { id, .. } if id == "a.jar"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::FileFailed { id, error } if id == "b.jar" && error == "boom"
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProgressEvent::FilesDone { done: 2, total: 2 }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProgressEvent::BatchFinished { message } if message == "done"
        )));
    }
}
