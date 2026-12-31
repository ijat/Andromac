//! The background thread that finds the phone, mounts it and follows it. The window only sends
//! [`Command`]s and draws the latest [`View`].

use std::path::PathBuf;
use std::process::Child;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mtp_rs::MtpDevice;
use mtp_rs::mtp::Error as MtpError;

use crate::engine::{Engine, Transfer};
use crate::fs::{self, Mounted};

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    NoPhone,
    /// The phone is there but shows no storage.
    Locked,
    /// It cannot be opened; the text says why.
    Blocked(String),
    /// Unmounted at the user's request.
    Ready,
    Mounted(PathBuf),
    /// Waiting for uploads before unmounting.
    Finishing(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub phase: Phase,
    pub phone: String,
    pub capacity: u64,
    pub free: u64,
    pub transfers: Vec<Transfer>,
    pub notice: Option<String>,
    /// The worker is done; the app may exit.
    pub quit: bool,
}

impl Default for View {
    fn default() -> Self {
        Self {
            phase: Phase::NoPhone,
            phone: String::new(),
            capacity: 0,
            free: 0,
            transfers: Vec::new(),
            notice: None,
            quit: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Mount,
    Unmount,
    Open,
    Retry(u64),
    Save(u64),
    /// Finish uploads, unmount and exit; a second one does not wait for uploads.
    Quit,
}

pub type Shared = Arc<Mutex<View>>;

pub fn spawn(redraw: impl Fn() + Send + 'static) -> std::io::Result<(Sender<Command>, Shared)> {
    let (tx, rx) = channel();
    let shared = Shared::default();
    let view = shared.clone();
    std::thread::Builder::new()
        .name("worker".into())
        .spawn(move || {
            Worker {
                rx,
                shared: view,
                redraw,
                view: View::default(),
                live: None,
                auto: true,
                quitting: false,
            }
            .run()
        })?;
    Ok((tx, shared))
}

struct Live {
    engine: Arc<Engine>,
    mounted: Mounted,
    location: u64,
    /// `open`, showing the volume in Finder. macOS holds it while it asks the user whether this
    /// app may use the volume, and an unmount in that time would freeze Finder until the answer.
    opening: Option<(Child, Instant)>,
}

impl Live {
    fn is_opening(&mut self) -> bool {
        if let Some((c, _)) = &mut self.opening
            && !matches!(c.try_wait(), Ok(None))
        {
            self.opening = None;
        }
        self.opening.is_some()
    }
}

const ASKING: &str =
    "macOS is asking whether Andromac may use this volume. Click Allow in its window.";

struct Worker<R> {
    rx: Receiver<Command>,
    shared: Shared,
    redraw: R,
    view: View,
    live: Option<Live>,
    /// Mount as soon as the phone is ready; off once the user unmounts, until it is plugged in anew.
    auto: bool,
    quitting: bool,
}

/// Where unsent files of one phone wait. The serial number itself is not written to disk.
fn staging_dir(serial: &str) -> Option<PathBuf> {
    // FNV-1a: the name must stay the same across Rust versions, or unsent files are stranded.
    let h = serial.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let base = std::env::home_dir()?.join("Library/Application Support/Andromac");
    Some(base.join(format!("{h:016x}")))
}

fn blocked_text() -> String {
    let held = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-r", "-c", "IOUSBHostInterface", "-l", "-w0"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("ptpcamerad"));
    if held {
        "macOS's camera service (ptpcamerad) is using the phone. Close Photos and Image Capture, then replug the cable.".into()
    } else {
        "Another app is using the phone. Close Smart Switch, OpenMTP or Android File Transfer, then replug the cable.".into()
    }
}

impl<R: Fn()> Worker<R> {
    fn publish(&mut self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if *shared != self.view {
            *shared = self.view.clone();
            drop(shared);
            (self.redraw)();
        }
    }

    fn run(mut self) {
        loop {
            self.tick();
            if self.quitting && self.live.is_none() {
                self.view.quit = true;
                self.publish();
                return;
            }
            self.publish();
            let wait = Duration::from_millis(if self.live.is_some() { 250 } else { 1500 });
            match self.rx.recv_timeout(wait) {
                Ok(c) => self.command(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.end(true);
                    return;
                }
            }
        }
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::Mount => {
                self.auto = true;
                self.view.notice = None;
            }
            Command::Unmount => {
                if let Phase::Mounted(p) = &self.view.phase {
                    self.view.phase = Phase::Finishing(p.clone());
                    self.view.notice = None;
                }
            }
            Command::Open => {
                if let Some(l) = &mut self.live
                    && !l.is_opening()
                {
                    l.opening = std::process::Command::new("/usr/bin/open")
                        .arg(&l.mounted.path)
                        .spawn()
                        .ok()
                        .map(|c| (c, Instant::now()));
                }
            }
            Command::Retry(ino) => {
                if let Some(l) = &self.live {
                    l.engine.retry(ino);
                }
            }
            Command::Save(ino) => {
                if let (Some(l), Some(home)) = (&self.live, std::env::home_dir()) {
                    self.view.notice =
                        Some(match l.engine.save_copy(ino, &home.join("Downloads")) {
                            Ok(_) => "Saved a copy in Downloads.".into(),
                            Err(e) => format!("Could not save a copy: {e}"),
                        });
                }
            }
            Command::Quit => {
                if self.quitting {
                    self.end(true);
                }
                self.quitting = true;
                if let Phase::Mounted(p) = &self.view.phase {
                    self.view.phase = Phase::Finishing(p.clone());
                }
            }
        }
    }

    /// Unmounts. Without `force` it can fail because a file is open.
    fn end(&mut self, force: bool) {
        let Some(mut l) = self.live.take() else {
            return;
        };
        if force {
            if let Some((mut c, _)) = l.opening.take() {
                let _ = c.kill();
            }
            l.engine.stop();
            l.mounted.force();
        } else if l.mounted.unmount().is_err() {
            self.view.notice =
                Some("A file on the phone is still open. Close it, then try again.".into());
            self.view.phase = Phase::Mounted(l.mounted.path.clone());
            self.quitting = false;
            self.live = Some(l);
            return;
        }
        l.engine.close();
        self.view.transfers.clear();
        self.view.phase = Phase::Ready;
        self.auto = false;
    }

    fn tick(&mut self) {
        let devices = MtpDevice::list_devices().unwrap_or_default();
        let Some(l) = &mut self.live else {
            if !self.quitting {
                self.look(
                    devices
                        .first()
                        .map(|d| (d.location_id, d.serial_number.clone())),
                );
            }
            return;
        };
        self.view.transfers = l.engine.transfers();
        let opening = l.is_opening();
        let asking = l
            .opening
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(2));
        if asking {
            self.view.notice = Some(ASKING.into());
        } else if self.view.notice.as_deref() == Some(ASKING) {
            self.view.notice = None;
        }
        if l.engine.is_gone() || !devices.iter().any(|d| d.location_id == l.location) {
            let waiting = self.view.transfers.len();
            l.engine.disconnect();
            self.end(true);
            self.view.phase = Phase::NoPhone;
            self.auto = true;
            self.view.notice = Some(match waiting {
                0 => "The phone was disconnected.".into(),
                n => format!(
                    "The phone was disconnected. {n} unsent file(s) are safe on this Mac and go out when it is back."
                ),
            });
        } else if l.mounted.ended() {
            let waiting = self.view.transfers.len();
            self.end(true);
            if waiting > 0 {
                self.view.notice = Some(format!(
                    "Ejected with {waiting} unsent file(s). Mount again to send them."
                ));
            }
        } else if matches!(self.view.phase, Phase::Finishing(_)) {
            if self.view.transfers.is_empty() {
                if !opening {
                    self.end(false);
                }
            } else if self.view.transfers.iter().all(|t| t.error.is_some()) {
                self.view.phase = Phase::Mounted(l.mounted.path.clone());
                self.view.notice =
                    Some("Some files could not be sent. Retry them or save a copy first.".into());
                self.quitting = false;
            }
        }
    }

    /// Looks at the phone that is plugged in, and mounts it when it is ready.
    fn look(&mut self, found: Option<(u64, Option<String>)>) {
        let Some((location, serial)) = found else {
            self.view.phase = Phase::NoPhone;
            self.auto = true;
            return;
        };
        if !self.auto {
            self.view.phase = Phase::Ready;
            return;
        }
        if let Err(phase) = self.connect(location, serial) {
            self.view.phase = phase;
        }
    }

    fn connect(&mut self, location: u64, serial: Option<String>) -> Result<(), Phase> {
        let blocked = |e: String| Phase::Blocked(e);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| blocked(e.to_string()))?;
        let open = MtpDevice::builder()
            .timeout(Duration::from_secs(30))
            .open_by_location(location);
        let device = rt.block_on(open).map_err(|e| match e {
            MtpError::ExclusiveAccess => blocked(blocked_text()),
            MtpError::NoDevice | MtpError::Disconnected => Phase::NoPhone,
            e => blocked(format!("Could not open the phone: {e}")),
        })?;
        let info = device.device_info();
        self.view.phone = match info.model.trim() {
            "" => "Android phone".into(),
            m => m.to_owned(),
        };
        let serial = serial.unwrap_or_else(|| info.serial_number.clone());
        let storages = rt.block_on(device.storages());
        if !matches!(&storages, Ok(s) if !s.is_empty()) {
            let _ = rt.block_on(device.close());
            return Err(match storages {
                Err(e) => blocked(format!("Could not read the phone's storage: {e}")),
                Ok(_) => Phase::Locked,
            });
        }
        drop(storages);
        let staging = staging_dir(&serial).ok_or_else(|| blocked("No home folder.".into()))?;
        let engine = Engine::new(rt, device, staging).map_err(blocked)?;
        (self.view.capacity, self.view.free) = engine.space();
        let mounted = match fs::mount(engine.clone(), &self.view.phone) {
            Ok(m) => m,
            Err(e) => {
                engine.close();
                return Err(blocked(format!(
                    "macFUSE could not mount the phone: {e}. Check System Settings > General > Login Items & Extensions > File System Extensions."
                )));
            }
        };
        self.view.notice = match engine.notices() {
            n if n.is_empty() => None,
            n => Some(n.join(" ")),
        };
        self.view.phase = Phase::Mounted(mounted.path.clone());
        self.live = Some(Live {
            engine,
            mounted,
            location,
            opening: None,
        });
        self.command(Command::Open);
        Ok(())
    }
}
