//! The GSK renderer tudi draws with (ADR-039).
//!
//! GTK 4.22 picks its Vulkan renderer by default. On the maintainer's
//! AMD machine (radv) the main thread hung for good inside
//! `gsk_renderer_render`, waiting on a GPU timeline semaphore
//! (`drmSyncobjTimelineWait`). tudi uses the OpenGL renderer (`ngl`)
//! unless `GSK_RENDERER` is set. GTK reads that variable when a window is
//! realized, so it is set in the process environment; programs tudi starts
//! get the environment the user had, without it.

use std::sync::atomic::{AtomicBool, Ordering};

use gtk::gio;
use gtk::prelude::*;

const VAR: &str = "GSK_RENDERER";
const DEFAULT: &str = "ngl";

/// tudi set `GSK_RENDERER` itself (the user had not).
static CHOSEN: AtomicBool = AtomicBool::new(false);

/// Sets the default renderer unless the user chose one. Call first in
/// `main`, before any thread starts.
pub fn choose() {
    if std::env::var_os(VAR).is_some() {
        return;
    }
    // SAFETY: called at the start of `main`, before any other thread
    // exists, so nothing reads the environment concurrently.
    unsafe { std::env::set_var(VAR, DEFAULT) };
    CHOSEN.store(true, Ordering::Relaxed);
}

/// Removes tudi's own renderer choice from a child's environment.
pub fn clean_command(cmd: &mut std::process::Command) -> &mut std::process::Command {
    if CHOSEN.load(Ordering::Relaxed) {
        cmd.env_remove(VAR);
    }
    cmd
}

/// Removes tudi's own renderer choice from apps launched through GIO.
pub fn clean_context(ctx: &impl IsA<gio::AppLaunchContext>) {
    if CHOSEN.load(Ordering::Relaxed) {
        ctx.unsetenv(VAR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_do_not_inherit_our_choice() {
        CHOSEN.store(true, Ordering::Relaxed);
        let mut cmd = std::process::Command::new("true");
        clean_command(&mut cmd);
        assert!(cmd.get_envs().any(|(k, v)| k == VAR && v.is_none()));
    }
}
