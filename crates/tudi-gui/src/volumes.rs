//! GIO's mounted volumes (USB disks, gvfs mounts), watched on a thread of
//! their own.
//!
//! `g_volume_monitor_get()` and the proxy monitors behind it make
//! synchronous D-Bus calls to the gvfs volume monitor daemons. When one of
//! them hangs (`gvfs-udisks2-volume-monitor` blocks in the kernel on a dead
//! `sshfs` mount) every call waits for the 25 s D-Bus timeout. So the
//! monitor lives on the `tudi-volumes` thread, with its own main context,
//! for the whole process; windows subscribe and receive [`Event`]s.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

#[derive(Clone, Debug)]
pub enum Event {
    Added { path: PathBuf, name: String },
    Removed(PathBuf),
}

#[derive(Default)]
struct Hub {
    /// Mounts seen so far, for late subscribers.
    mounts: Vec<(PathBuf, String)>,
    subscribers: Vec<async_channel::Sender<Event>>,
}

impl Hub {
    fn publish(&mut self, e: Event) {
        match &e {
            Event::Added { path, name } => {
                if self.mounts.iter().any(|(p, _)| p == path) {
                    return;
                }
                self.mounts.push((path.clone(), name.clone()));
            }
            Event::Removed(path) => self.mounts.retain(|(p, _)| p != path),
        }
        self.subscribers
            .retain(|s| s.send_blocking(e.clone()).is_ok());
    }
}

fn hub() -> &'static Mutex<Hub> {
    static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();
    HUB.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("tudi-volumes".into())
            .spawn(run);
        if let Err(e) = spawned {
            tracing::warn!("volume monitor not started: {e}");
        }
        Mutex::default()
    })
}

/// Mount events from now on, starting with the mounts already known.
pub fn subscribe() -> async_channel::Receiver<Event> {
    let (tx, rx) = async_channel::unbounded();
    let mut hub = hub().lock().unwrap();
    for (path, name) in &hub.mounts {
        let _ = tx.send_blocking(Event::Added {
            path: path.clone(),
            name: name.clone(),
        });
    }
    hub.subscribers.push(tx);
    rx
}

fn added(m: &gio::Mount) -> Option<Event> {
    if m.is_shadowed() {
        return None;
    }
    Some(Event::Added {
        path: m.root().path()?,
        name: m.name().to_string(),
    })
}

fn publish(e: Option<Event>) {
    if let Some(e) = e {
        hub().lock().unwrap().publish(e);
    }
}

fn run() {
    let ctx = glib::MainContext::new();
    let r = ctx.with_thread_default(|| {
        // Signals of the (process-wide) monitor are emitted in the context
        // that was the thread default when it was created: this one.
        let monitor = gio::VolumeMonitor::get();
        for m in monitor.mounts() {
            publish(added(&m));
        }
        monitor.connect_mount_added(|_, m| publish(added(m)));
        monitor.connect_mount_removed(|_, m| {
            publish(m.root().path().map(Event::Removed));
        });
        glib::MainLoop::new(Some(&ctx), false).run();
    });
    if let Err(e) = r {
        tracing::warn!("volume monitor: {e}");
    }
}
