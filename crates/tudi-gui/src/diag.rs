//! What each window is doing, for hang reports and `kill -USR1` dumps
//! (see [`crate::watchdog`]).
//!
//! Every browser window gets a probe that records, on the main thread:
//! frames painted (the frame clock's `after-paint`), the last input event,
//! and the last changes of its surface (mapped, unmapped, toplevel state
//! such as `SUSPENDED` while the screen is locked). Each key press, button
//! press, touch or scroll asks the frame clock for a frame and tells the
//! watchdog; a frame that never comes is a window frozen on screen while
//! the main loop still turns. [`remap_frozen`] then hides such a window
//! and shows it again, which ends GTK's wait for the compositor (ADR-041).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::Instant;

use adw::prelude::*;
use gtk::{gdk, glib};

use crate::browser::Browser;
use crate::watchdog;

/// Surface events kept per window.
const EVENTS: usize = 24;

struct Probe {
    browser: Weak<Browser>,
    opened: Instant,
    paints: Cell<u64>,
    last_paint: Cell<Option<Instant>>,
    last_input: Cell<Option<(Instant, &'static str)>>,
    /// Recent surface events, oldest first: local time and what happened.
    events: RefCell<VecDeque<(String, String)>>,
}

impl Probe {
    fn event(&self, what: String) {
        let mut e = self.events.borrow_mut();
        if e.len() == EVENTS {
            e.pop_front();
        }
        let t = glib::DateTime::now_local()
            .and_then(|t| t.format("%m-%d %H:%M:%S"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        e.push_back((t, what));
    }
}

thread_local! {
    static PROBES: RefCell<Vec<Rc<Probe>>> = const { RefCell::new(Vec::new()) };
}

/// Starts watching a browser window. Call before it is shown.
pub fn attach(b: &Rc<Browser>) {
    let probe = Rc::new(Probe {
        browser: Rc::downgrade(b),
        opened: Instant::now(),
        paints: Cell::new(0),
        last_paint: Cell::new(None),
        last_input: Cell::new(None),
        events: RefCell::default(),
    });
    PROBES.with(|p| {
        let mut p = p.borrow_mut();
        p.retain(|x| x.browser.strong_count() > 0);
        p.push(probe.clone());
    });
    let window = &b.window;

    // Input asks for a frame; the watchdog reports one that never comes.
    let input = gtk::EventControllerLegacy::new();
    input.set_propagation_phase(gtk::PropagationPhase::Capture);
    let p = Rc::downgrade(&probe);
    input.connect_event(move |c, ev| {
        let kind = match ev.event_type() {
            gdk::EventType::KeyPress => "key",
            gdk::EventType::ButtonPress => "button",
            gdk::EventType::TouchBegin => "touch",
            gdk::EventType::Scroll => "scroll",
            _ => return glib::Propagation::Proceed,
        };
        if let Some(p) = p.upgrade() {
            p.last_input.set(Some((Instant::now(), kind)));
        }
        if let Some(clock) = c.widget().and_then(|w| w.frame_clock()) {
            watchdog::input_seen();
            clock.request_phase(gdk::FrameClockPhase::PAINT);
        }
        glib::Propagation::Proceed
    });
    window.add_controller(input);

    let p = Rc::downgrade(&probe);
    window.connect_realize(move |w| {
        if let Some(p) = p.upgrade() {
            watch_surface(&p, w);
        }
    });
    if window.is_realized() {
        watch_surface(&probe, window);
    }
    let p = Rc::downgrade(&probe);
    window.connect_map(move |_| {
        if let Some(p) = p.upgrade() {
            p.event("mapped".into());
        }
    });
    let p = Rc::downgrade(&probe);
    window.connect_unmap(move |_| {
        // A hidden window paints nothing: no frame is due.
        watchdog::frame_painted();
        if let Some(p) = p.upgrade() {
            p.event("unmapped".into());
        }
    });
}

/// Hooks the frame clock and the toplevel state of a realized window.
fn watch_surface(probe: &Rc<Probe>, window: &adw::ApplicationWindow) {
    probe.event("realized".into());
    if let Some(clock) = window.frame_clock() {
        let p = Rc::downgrade(probe);
        clock.connect_after_paint(move |_| {
            watchdog::frame_painted();
            if let Some(p) = p.upgrade() {
                p.paints.set(p.paints.get() + 1);
                p.last_paint.set(Some(Instant::now()));
            }
        });
    }
    if let Some(top) = window
        .surface()
        .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
    {
        probe.event(format!("state {:?}", top.state()));
        let p = Rc::downgrade(probe);
        top.connect_notify_local(Some("state"), move |top, _| {
            let state = top.state();
            if state.contains(gdk::ToplevelState::SUSPENDED) {
                // Locked screen or hidden workspace: no frames now.
                watchdog::frame_painted();
            }
            if let Some(p) = p.upgrade() {
                p.event(format!("state {state:?}"));
            }
        });
    }
}

/// Whether a window waits for a frame the compositor never asked for:
/// input came after its last painted frame, and it is on screen (mapped,
/// not suspended or minimized, which legitimately paint nothing).
fn frozen(
    last_input: Option<Instant>,
    last_paint: Option<Instant>,
    mapped: bool,
    state: gdk::ToplevelState,
) -> bool {
    let Some(input) = last_input else {
        return false;
    };
    mapped
        && !state.intersects(gdk::ToplevelState::SUSPENDED | gdk::ToplevelState::MINIMIZED)
        && last_paint.is_none_or(|p| p < input)
}

/// Hides and shows again every browser window that is frozen on screen,
/// and returns how many. On Wayland GTK paints a frame only after the
/// compositor's frame callback for the previous one; when that never
/// arrives (seen with mutter on puti, ADR-038/041) the window stays frozen
/// for good, and hiding the surface is the one public way to end the wait.
/// The window comes back with its size, maximized state, tabs and focus;
/// the compositor may put it on another monitor. Main thread only.
pub fn remap_frozen() -> usize {
    let probes: Vec<Rc<Probe>> = PROBES.with(|p| p.borrow().clone());
    let mut n = 0;
    for p in probes {
        let Some(b) = p.browser.upgrade() else {
            continue;
        };
        let w = &b.window;
        let state = w
            .surface()
            .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
            .map(|t| t.state())
            .unwrap_or(gdk::ToplevelState::empty());
        let input = p.last_input.get().map(|(t, _)| t);
        if !frozen(input, p.last_paint.get(), w.is_mapped(), state) {
            continue;
        }
        remap(&p, w);
        n += 1;
    }
    n
}

fn remap(p: &Probe, w: &adw::ApplicationWindow) {
    tracing::warn!("window frozen on screen (no frame after input): hiding and showing it again");
    p.event("remapped: no frame after input".into());
    w.set_visible(false);
    w.present();
}

fn probe_of(b: &Rc<Browser>) -> Option<Rc<Probe>> {
    PROBES.with(|p| {
        p.borrow()
            .iter()
            .find(|p| p.browser.upgrade().is_some_and(|x| Rc::ptr_eq(&x, b)))
            .cloned()
    })
}

/// Dev only: hides and shows the window again whatever its state.
pub fn remap_now(b: &Rc<Browser>) {
    if let Some(p) = probe_of(b) {
        remap(&p, &b.window);
    }
}

/// Dev only: records input without asking for a frame, as if the
/// compositor withheld it.
pub fn dev_input(b: &Rc<Browser>) {
    if let Some(p) = probe_of(b) {
        p.last_input.set(Some((Instant::now(), "fake")));
    }
    watchdog::input_seen();
}

fn ago(t: Option<Instant>, now: Instant) -> String {
    match t {
        Some(t) => format!("{:.1}s ago", now.duration_since(t).as_secs_f64()),
        None => "never".into(),
    }
}

fn describe_window(w: &gtk::Window) -> String {
    let mut s = format!(
        "{} {:?}: visible {} mapped {} active {} modal {} {}x{}",
        w.type_().name(),
        w.title().map(|t| t.to_string()).unwrap_or_default(),
        w.is_visible(),
        w.is_mapped(),
        w.is_active(),
        w.is_modal(),
        w.width(),
        w.height(),
    );
    if let Some(parent) = w.transient_for() {
        s.push_str(&format!(
            " transient-for {:?}",
            parent.title().map(|t| t.to_string()).unwrap_or_default()
        ));
    }
    if let Some(surface) = w.surface() {
        s.push_str(&format!(
            "; surface {}x{} scale {}",
            surface.width(),
            surface.height(),
            surface.scale()
        ));
        if let Ok(top) = surface.downcast::<gdk::Toplevel>() {
            s.push_str(&format!(" state {:?}", top.state()));
        }
    }
    if let Some(r) = gtk::prelude::NativeExt::renderer(w) {
        s.push_str(&format!("; renderer {}", r.type_().name()));
    }
    if let Some(clock) = w.frame_clock() {
        s.push_str(&format!(
            "; frame clock: frame {} fps {:.1}",
            clock.frame_counter(),
            clock.fps()
        ));
    }
    if let Some(focus) = gtk::prelude::GtkWindowExt::focus(w) {
        s.push_str(&format!("; focus {}", focus.type_().name()));
    }
    s
}

/// The state of every window, tab and listing thread, as text. Main
/// thread only.
pub fn app_state() -> String {
    let now = Instant::now();
    let mut s = String::new();
    s.push_str(&format!(
        "GSK_RENDERER={}\n",
        std::env::var("GSK_RENDERER").unwrap_or_default()
    ));
    s.push_str("toplevels:\n");
    for w in gtk::Window::list_toplevels() {
        if let Ok(w) = w.downcast::<gtk::Window>() {
            s.push_str(&format!("  {}\n", describe_window(&w)));
        }
    }
    let probes: Vec<Rc<Probe>> = PROBES.with(|p| p.borrow().clone());
    for (i, p) in probes.iter().enumerate() {
        let Some(b) = p.browser.upgrade() else {
            continue;
        };
        s.push_str(&format!(
            "browser window {i} (opened {:.0} min ago): {} frames painted, last {}; last input {}\n",
            now.duration_since(p.opened).as_secs_f64() / 60.0,
            p.paints.get(),
            ago(p.last_paint.get(), now),
            match p.last_input.get() {
                Some((t, kind)) => format!("{kind} {}", ago(Some(t), now)),
                None => "never".into(),
            },
        ));
        if let Some(d) = b.window.visible_dialog() {
            s.push_str(&format!(
                "  dialog open: {} {:?}\n",
                d.type_().name(),
                d.title().to_string()
            ));
        }
        for t in b.tabs.borrow().iter() {
            let mark = if b.is_active(t) { "*" } else { " " };
            s.push_str(&format!(
                "  tab{mark} {} gen {}{}\n",
                t.current.borrow().display(),
                t.generation.get(),
                t.pane_error
                    .borrow()
                    .as_ref()
                    .map(|e| format!(" error: {e}"))
                    .unwrap_or_default(),
            ));
        }
        s.push_str(&format!("  tasks: {}\n", b.activity.describe(now)));
        s.push_str(&format!("  worker: {}\n", b.worker.describe()));
        s.push_str("  surface events:\n");
        for (t, what) in p.events.borrow().iter() {
            s.push_str(&format!("    {t} {what}\n"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frozen_needs_unpainted_input_on_screen() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let on = gdk::ToplevelState::MAXIMIZED | gdk::ToplevelState::FOCUSED;
        // Input after the last frame, on screen: frozen.
        assert!(frozen(Some(t1), Some(t0), true, on));
        assert!(frozen(Some(t1), None, true, on));
        // A frame after the input: fine.
        assert!(!frozen(Some(t0), Some(t1), true, on));
        // No input: nothing to judge by.
        assert!(!frozen(None, Some(t0), true, on));
        // Hidden, suspended or minimized windows paint nothing on purpose.
        assert!(!frozen(Some(t1), Some(t0), false, on));
        assert!(!frozen(
            Some(t1),
            Some(t0),
            true,
            gdk::ToplevelState::SUSPENDED
        ));
        assert!(!frozen(
            Some(t1),
            Some(t0),
            true,
            gdk::ToplevelState::MINIMIZED
        ));
    }
}
