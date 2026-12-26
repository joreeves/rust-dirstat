//! Work on a thread of its own, whose result the window picks up in a later frame.

use std::io;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui;

/// Work that is running. Dropping this doesn't stop it, but its result then goes nowhere.
pub(super) struct Task<T> {
    rx: Receiver<T>,
}

/// The work ended without a result (it panicked).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Crashed;

/// Asks for a new frame when the thread ends, however it does.
struct Wake(egui::Context);

impl Drop for Wake {
    fn drop(&mut self) {
        self.0.request_repaint();
    }
}

impl<T: Send + 'static> Task<T> {
    /// Does `work` on a new thread called `name`, and asks for a new frame when it is done.
    pub(super) fn spawn(name: &str, ctx: &egui::Context, work: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let wake = Wake(ctx.clone());
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let _wake = wake;
            // Dropped before `_wake`, so by then the window can see that nothing more will come.
            let tx = tx;
            let _ = tx.send(work());
        })?;
        Ok(Self { rx })
    }

    /// The result, once there is one. (`None` while the work is running.)
    pub(super) fn poll(&self) -> Option<Result<T, Crashed>> {
        match self.rx.try_recv() {
            Ok(result) => Some(Ok(result)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Crashed)),
        }
    }

    /// A task that ends when the test sends its result.
    #[cfg(test)]
    pub(super) fn played() -> (mpsc::Sender<T>, Self) {
        let (tx, rx) = mpsc::channel();
        (tx, Self { rx })
    }
}
