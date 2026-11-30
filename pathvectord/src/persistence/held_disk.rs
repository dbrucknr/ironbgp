//! A disk that holds one write half way, so that tests can act while it is in
//! progress.

use std::{
    fs, io,
    path::Path,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::Duration,
};

use crate::owner_only_file::{Disk, OsDisk};

/// A disk that stops the first write just before its rename until told to go
/// on. Every later write goes straight through.
struct Gate {
    reached: Mutex<Option<std_mpsc::Sender<()>>>,
    release: Mutex<std_mpsc::Receiver<()>>,
}

pub(crate) struct Held {
    reached: std_mpsc::Receiver<()>,
    release: std_mpsc::Sender<()>,
}

impl Held {
    /// Waits until the first write is stopped at its rename.
    pub(crate) async fn reached(&self) {
        while self.reached.try_recv().is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    pub(crate) fn release(&self) {
        self.release.send(()).unwrap();
    }
}

pub(crate) fn gate() -> (Arc<dyn Disk>, Held) {
    let (reached, on_reached) = std_mpsc::channel();
    let (release, on_release) = std_mpsc::channel();
    let gate = Arc::new(Gate {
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

impl Disk for Gate {
    fn sync_file(&self, file: &fs::File) -> io::Result<()> {
        OsDisk.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let first = self.reached.lock().unwrap().take();
        if let Some(reached) = first {
            reached.send(()).unwrap();
            // A test that fails drops its end; do not hang the runtime.
            let _ = self.release.lock().unwrap().recv();
        }
        OsDisk.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        OsDisk.sync_dir(dir)
    }
}
