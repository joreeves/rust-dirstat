//! Looking for a newer release and installing it from the window.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use super::App;
use super::actions::Action;
use super::toolbar::short_label;
use crate::update::{self, Installed};
use crate::util::format_size;

pub(super) struct UpdateJob {
    received: Arc<AtomicU64>,
    total: u64,
    /// `Ok` once the installer has started (the app then closes).
    rx: Receiver<Result<(), String>>,
}

impl App {
    /// Asks GitHub for the latest release in the background. Only a newer release is reported;
    /// failures (offline, proxy, rate limit) are silent.
    pub(super) fn check_for_updates(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            if let Ok(update::Outcome::Available(release)) = update::check() {
                let _ = tx.send(release);
                ctx.request_repaint();
            }
        });
        if spawned.is_ok() {
            self.update_rx = Some(rx);
        }
    }

    /// Takes in the result of the check and of the download.
    pub(super) fn poll_updates(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(release) => {
                    self.update = Some(release);
                    self.update_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.update_rx = None,
            }
        }
        if let Some(job) = &self.updating {
            match job.rx.try_recv() {
                Ok(Ok(())) => {
                    // The installer is running: get out of its way.
                    self.updating = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Ok(Err(e)) => {
                    self.updating = None;
                    self.update_error = Some(e);
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => {
                    self.updating = None;
                    self.update_error = Some("the update stopped unexpectedly".into());
                }
            }
        }
    }

    /// Downloads the new release's installer in the background, then starts it. The installer
    /// upgrades this copy and opens it again; [`Self::poll`] closes the window once it has started.
    pub(super) fn start_update(&mut self, ctx: &egui::Context) {
        let Some(asset) = self.update.as_ref().and_then(|r| r.installer.clone()) else { return };
        if self.updating.is_some() {
            return;
        }
        let received = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (thread_received, ctx2) = (received.clone(), ctx.clone());
        let total = asset.size;
        let spawned = std::thread::Builder::new().name("update".into()).spawn(move || {
            let result = update::download(&asset, &thread_received).and_then(|path| update::run_installer(&path, true));
            let _ = tx.send(result.map_err(|e| format!("{e:#}")));
            ctx2.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.update_error = None;
                self.updating = Some(UpdateJob { received, total, rx });
            }
            Err(e) => self.update_error = Some(e.to_string()),
        }
    }

    /// The newer release in the status bar (laid out right to left). An installed copy can
    /// update itself; a portable one links to the release page.
    pub(super) fn update_notice(&self, ui: &mut egui::Ui, release: &update::Release, actions: &mut Vec<Action>) {
        let current = env!("CARGO_PKG_VERSION");
        if let Some(job) = &self.updating {
            let done = job.received.load(Ordering::Relaxed);
            let percent = (done * 100).checked_div(job.total).unwrap_or(0);
            ui.label(format!("⬇ Downloading {}… {percent}%", release.tag));
            return;
        }
        match &release.installer {
            Some(installer) if self.installed == Installed::Yes => {
                ui.hyperlink_to("What's new", &release.url);
                let label = if self.update_error.is_some() { "Try again" } else { "⬆ Update" };
                let button = ui.button(RichText::new(format!("{label} to {}", release.tag)).strong()).on_hover_text(format!(
                    "You have {current}. Downloads the installer ({}), closes {}, installs {} and opens it again.",
                    format_size(installer.size),
                    crate::APP_NAME,
                    release.tag
                ));
                if button.clicked() {
                    actions.push(Action::InstallUpdate);
                }
                if let Some(e) = &self.update_error {
                    let text = RichText::new(format!("Update failed: {e}")).color(Color32::from_rgb(235, 90, 70));
                    short_label(ui, text, ui.available_width() * 0.5);
                }
            }
            _ => {
                let what_to_do = match self.installed {
                    Installed::Yes => "This release has no installer, so download the new version from the release page.",
                    Installed::ForAnotherAccount => {
                        "Another account installed this copy. To update it, open it from there without administrator rights."
                    }
                    Installed::No if cfg!(windows) => {
                        "This copy wasn't installed with the installer, so download the new version from the release page."
                    }
                    Installed::No => "Download the new version from the release page.",
                };
                ui.hyperlink_to(RichText::new(format!("⬆ Update available: {}", release.tag)).strong(), &release.url)
                    .on_hover_text(format!("You have {current}. {what_to_do}"));
            }
        }
    }
}
