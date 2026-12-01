//! A disk that holds one write, so that tests can act while it is in progress.

use std::{
    fs, io,
    path::Path,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::Duration,
};

use crate::owner_only_file::{Disk, OsDisk};

/// Where in a write a [`Gate`] stops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The file still holds the old state.
    BeforeRename,
    /// The file holds the new state; the write has not returned.
    AfterRename,
}

/// A disk that stops the first write until told to go on. Every later write
/// goes straight through.
struct Gate {
    stop: Stop,
    reached: Mutex<Option<std_mpsc::Sender<()>>>,
    release: Mutex<std_mpsc::Receiver<()>>,
}

pub(crate) struct Held {
    reached: std_mpsc::Receiver<()>,
    release: std_mpsc::Sender<()>,
}

impl Held {
    /// Waits until the first write is stopped.
    pub(crate) async fn reached(&self) {
        while self.reached.try_recv().is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    pub(crate) fn release(&self) {
        self.release.send(()).unwrap();
    }
}

/// Stops the first write just before its rename.
pub(crate) fn gate() -> (Arc<dyn Disk>, Held) {
    stopping(Stop::BeforeRename)
}

/// Stops the first write once the file has been replaced.
pub(crate) fn gate_after_rename() -> (Arc<dyn Disk>, Held) {
    stopping(Stop::AfterRename)
}

fn stopping(stop: Stop) -> (Arc<dyn Disk>, Held) {
    let (reached, on_reached) = std_mpsc::channel();
    let (release, on_release) = std_mpsc::channel();
    let gate = Arc::new(Gate {
        stop,
        reached: Mutex::new(Some(reached)),
        release: Mutex::new(on_release),
    });
    (
        gate,
        Held {
            reached: on_reached,
            release,
        },
    )
}

impl Gate {
    fn hold_at(&self, stop: Stop) {
        if self.stop != stop {
            return;
        }
        let first = self.reached.lock().unwrap().take();
        if let Some(reached) = first {
            reached.send(()).unwrap();
            // A test that fails drops its end; do not hang the runtime.
            let _ = self.release.lock().unwrap().recv();
        }
    }
}

impl Disk for Gate {
    fn sync_file(&self, file: &fs::File) -> io::Result<()> {
        OsDisk.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.hold_at(Stop::BeforeRename);
        OsDisk.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        // The directory is flushed after the rename.
        self.hold_at(Stop::AfterRename);
        OsDisk.sync_dir(dir)
    }
}
