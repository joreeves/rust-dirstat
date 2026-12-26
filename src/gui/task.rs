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
    ///
    /// By the time its result is here, `work` has let go of everything it was given. That counts
    /// when it reads the tree on screen, which can only change while nobody else holds it.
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Waits for the end of `task`.
    fn result<T: Send + 'static>(task: &Task<T>) -> Result<T, Crashed> {
        loop {
            match task.poll() {
                Some(result) => return result,
                None => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
    }

    #[test]
    fn the_work_has_let_go_of_everything_when_its_result_is_here() {
        let ctx = egui::Context::default();
        let mut tree = Arc::new(vec![1, 2, 3]);
        for _ in 0..100 {
            let read = tree.clone();
            let task = Task::spawn("sum", &ctx, move || read.iter().sum::<i32>()).unwrap();
            assert_eq!(result(&task), Ok(6));
            assert!(Arc::get_mut(&mut tree).is_some());
        }
    }

    #[test]
    fn work_that_panics_has_crashed() {
        let task = Task::<()>::spawn("panics", &egui::Context::default(), || panic!("on purpose")).unwrap();
        assert_eq!(result(&task), Err(Crashed));
    }
}
