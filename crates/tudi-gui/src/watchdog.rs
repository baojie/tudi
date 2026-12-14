//! Hang watchdog: notices when tudi stops responding and writes a report
//! of what every thread and window is doing.
//!
//! Two kinds of hang are detected, by a plain thread that never touches
//! GTK:
//!
//! - **The main loop stops turning.** It bumps a heartbeat every
//!   [`BEAT`]; when it has been silent for longer than the limit
//!   (`TUDI_HANG_SECS`, default 3 s) a report is written.
//! - **The main loop turns but no frame is painted.** Every key press,
//!   button press, touch or scroll on a window asks its frame clock for a
//!   frame ([`crate::diag`]); when no frame follows within the limit, the
//!   window is frozen on screen although tudi is idle (the frame clock
//!   waits for the compositor). The heartbeat alone cannot see this
//!   (ADR-038). Once the windows are described in the report, such a
//!   window is hidden and shown again, which ends the wait (ADR-041).
//!
//! A report is `$XDG_STATE_HOME/tudi/hang-YYYYMMDD-HHMMSS.log`: per
//! thread the name, state, kernel wait channel and current system call
//! (from `/proc/self/task`); the windows, tabs and listing threads (asked
//! from the main loop, when it answers); then the stacks of all threads
//! from `gdb` (a child process may attach under Yama `ptrace_scope=1`).
//! One report per stall; when it ends a line with its length is appended.
//!
//! `kill -USR1 <pid of tudi-gui>` writes the same report on demand, as
//! `dump-YYYYMMDD-HHMMSS.log`, whatever tudi is doing.
//! `TUDI_HANG_SECS=0` turns the detection off (the dump still works).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;

/// How often the main loop bumps the heartbeat.
const BEAT: Duration = Duration::from_millis(200);
/// Default stall length that counts as a hang.
const DEFAULT_LIMIT: Duration = Duration::from_secs(3);
/// Longest time `gdb` may take to print the stacks.
const GDB_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for the main loop to describe the windows.
const STATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Milliseconds since [`epoch`] at the last heartbeat.
static LAST_BEAT: AtomicU64 = AtomicU64::new(0);
/// Milliseconds since [`epoch`] of the oldest input that has not been
/// followed by a painted frame; 0 when none waits.
static INPUT_UNPAINTED: AtomicU64 = AtomicU64::new(0);
/// Set by the `SIGUSR1` handler.
static DUMP_REQUESTED: AtomicBool = AtomicBool::new(false);

fn epoch() -> Instant {
    static E: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *E.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

fn limit() -> Option<Duration> {
    match std::env::var("TUDI_HANG_SECS") {
        Ok(v) => match v.trim().parse::<f64>() {
            Ok(s) if s > 0.0 => Some(Duration::from_secs_f64(s)),
            Ok(_) => None,
            Err(_) => Some(DEFAULT_LIMIT),
        },
        Err(_) => Some(DEFAULT_LIMIT),
    }
}

/// A window received input and asked for a frame.
pub fn input_seen() {
    let _ = INPUT_UNPAINTED.compare_exchange(0, now_ms(), Ordering::Relaxed, Ordering::Relaxed);
}

/// A window painted a frame, or no frame is due (it was hidden).
pub fn frame_painted() {
    INPUT_UNPAINTED.store(0, Ordering::Relaxed);
}

/// Starts the heartbeat on the main loop, the `SIGUSR1` dump and the
/// watching thread. Call on the GTK main thread.
pub fn install() {
    let Some(dir) = tudi_core::config::state_dir() else {
        return;
    };
    let limit = limit();
    LAST_BEAT.store(now_ms(), Ordering::Relaxed);
    if limit.is_some() {
        glib::timeout_add_local(BEAT, || {
            LAST_BEAT.store(now_ms(), Ordering::Relaxed);
            glib::ControlFlow::Continue
        });
    }
    on_sigusr1();
    let main_tid = current_tid();
    let spawned = std::thread::Builder::new()
        .name("tudi-watchdog".into())
        .spawn(move || watch(limit, &dir, main_tid));
    if let Err(e) = spawned {
        tracing::warn!("hang watchdog not started: {e}");
    }
}

extern "C" fn sigusr1(_: libc::c_int) {
    // Only an atomic store: async-signal-safe.
    DUMP_REQUESTED.store(true, Ordering::Relaxed);
}

/// Installs the `SIGUSR1` handler (the watching thread writes the dump).
fn on_sigusr1() {
    // SAFETY: `sigaction` with a zeroed struct, an empty mask and a handler
    // that only stores to an atomic. SA_RESTART keeps other threads'
    // system calls from failing with EINTR.
    let r = unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = sigusr1 as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut())
    };
    if r != 0 {
        tracing::warn!("no SIGUSR1 dump: {}", std::io::Error::last_os_error());
    }
}

/// The calling thread's kernel id, from `/proc/thread-self`
/// (`<pid>/task/<tid>`).
fn current_tid() -> i32 {
    std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|p| p.file_name()?.to_str()?.parse().ok())
        .unwrap_or(0)
}

/// What a report is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The main loop did not turn.
    Loop,
    /// The main loop turns, but input was not followed by a frame.
    Frames,
    /// Asked for with `SIGUSR1`.
    Dump,
}

/// The stall in progress, if any, from the two timestamps (ms since
/// [`epoch`]; 0 = no input waiting).
fn stall(
    now: u64,
    last_beat: u64,
    input_unpainted: u64,
    limit: Duration,
) -> Option<(Kind, Duration)> {
    let limit = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let silent = now.saturating_sub(last_beat);
    if silent >= limit {
        return Some((Kind::Loop, Duration::from_millis(silent)));
    }
    if input_unpainted != 0 {
        let waited = now.saturating_sub(input_unpainted);
        if waited >= limit {
            return Some((Kind::Frames, Duration::from_millis(waited)));
        }
    }
    None
}

fn watch(limit: Option<Duration>, dir: &Path, main_tid: i32) {
    let poll = limit
        .map(|l| (l / 4).clamp(Duration::from_millis(100), Duration::from_secs(1)))
        .unwrap_or(Duration::from_millis(250))
        .min(Duration::from_millis(250));
    // The report of the current stall and its kind, if one was written.
    let mut reported: Option<(Kind, PathBuf)> = None;
    loop {
        std::thread::sleep(poll);
        if DUMP_REQUESTED.swap(false, Ordering::Relaxed) {
            let silent =
                Duration::from_millis(now_ms().saturating_sub(LAST_BEAT.load(Ordering::Relaxed)));
            match report(dir, Kind::Dump, main_tid, silent) {
                Ok(file) => tracing::warn!("dump written to {}", file.display()),
                Err(e) => tracing::error!("cannot write the dump: {e}"),
            }
        }
        let Some(limit) = limit else { continue };
        let now = now_ms();
        let current = stall(
            now,
            LAST_BEAT.load(Ordering::Relaxed),
            INPUT_UNPAINTED.load(Ordering::Relaxed),
            limit,
        );
        match (&reported, current) {
            (Some((kind, file)), c) if c.map(|c| c.0) != Some(*kind) => {
                let what = match kind {
                    Kind::Loop => "main loop turned again",
                    _ => "a frame was painted again",
                };
                append(file, &format!("\n{what} at {}\n", local_time()));
                tracing::warn!("{what}; hang report {}", file.display());
                reported = None;
            }
            _ => {}
        }
        let Some((kind, silent)) = current else {
            continue;
        };
        if reported.is_some() {
            continue;
        }
        match report(dir, kind, main_tid, silent) {
            Ok(file) => {
                tracing::error!("{}; hang report {}", headline(kind, silent), file.display());
                reported = Some((kind, file));
            }
            Err(e) => {
                tracing::error!("{}; no hang report: {e}", headline(kind, silent));
                reported = Some((kind, PathBuf::new()));
            }
        }
    }
}

fn headline(kind: Kind, silent: Duration) -> String {
    match kind {
        Kind::Loop => format!("GTK main loop silent for {silent:?}"),
        Kind::Frames => format!(
            "no frame painted for {silent:?} after input (the main loop turns: \
             the window is frozen on screen)"
        ),
        Kind::Dump => format!("dump asked for with SIGUSR1 (main loop last turned {silent:?} ago)"),
    }
}

fn local_time() -> String {
    glib::DateTime::now_local()
        .and_then(|t| t.format("%Y-%m-%d %H:%M:%S"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn append(file: &Path, text: &str) {
    if file.as_os_str().is_empty() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(file) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Writes a report and returns its path.
fn report(dir: &Path, kind: Kind, main_tid: i32, silent: Duration) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = glib::DateTime::now_local()
        .and_then(|t| t.format("%Y%m%d-%H%M%S"))
        .map(|s| s.to_string())
        .unwrap_or_else(|_| now_ms().to_string());
    let prefix = if kind == Kind::Dump { "dump" } else { "hang" };
    let file = dir.join(format!("{prefix}-{stamp}.log"));
    let mut out = std::fs::File::create(&file)?;
    let pid = std::process::id();
    writeln!(
        out,
        "tudi-gui {} pid {pid}: {} (main thread tid {main_tid}) at {}\n",
        env!("CARGO_PKG_VERSION"),
        headline(kind, silent),
        local_time(),
    )?;
    writeln!(
        out,
        "== threads (/proc/self/task: tid name state wchan syscall)"
    )?;
    out.write_all(threads_summary(main_tid).as_bytes())?;
    if let Ok(stack) = std::fs::read_to_string(format!("/proc/self/task/{main_tid}/stack")) {
        writeln!(out, "\n== kernel stack of the main thread\n{stack}")?;
    }
    writeln!(out, "\n== windows (from the main loop)")?;
    out.flush()?;
    // A main loop that does not turn cannot answer; do not wait for it.
    let state = if kind == Kind::Loop {
        "(not asked: the main loop does not turn)\n".to_string()
    } else {
        app_state()
    };
    out.write_all(state.as_bytes())?;
    if kind == Kind::Frames {
        writeln!(out, "\n== recovery\n{}", remap_frozen())?;
    }
    writeln!(out, "\n== gdb: thread apply all bt")?;
    out.flush()?;
    drop(out);
    // gdb writes straight into the report, so a slow or stuck gdb still
    // leaves the summary above.
    let gdb = gdb_stacks(pid, &file);
    if let Err(e) = gdb {
        append(&file, &format!("(gdb unavailable: {e})\n"));
    }
    Ok(file)
}

/// Asks the main loop to describe the windows, waiting at most
/// [`STATE_TIMEOUT`].
fn app_state() -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    glib::MainContext::default().invoke(move || {
        let _ = tx.send(crate::diag::app_state());
    });
    match rx.recv_timeout(STATE_TIMEOUT) {
        Ok(s) => s,
        Err(_) => format!(
            "(the main loop did not answer within {STATE_TIMEOUT:?}: it is busy or blocked)\n"
        ),
    }
}

/// Asks the main loop to hide and show again the windows frozen on
/// screen; says what was done.
fn remap_frozen() -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    glib::MainContext::default().invoke(move || {
        let _ = tx.send(crate::diag::remap_frozen());
    });
    match rx.recv_timeout(STATE_TIMEOUT) {
        Ok(0) => "no window to recover (none mapped with input after its last frame)".into(),
        Ok(n) => format!("hid and showed {n} frozen window(s) again"),
        Err(_) => format!("(the main loop did not answer within {STATE_TIMEOUT:?})"),
    }
}

/// One line per thread from `/proc/self/task`.
pub fn threads_summary(main_tid: i32) -> String {
    let mut s = String::new();
    let Ok(rd) = std::fs::read_dir("/proc/self/task") else {
        return s;
    };
    let mut tids: Vec<i32> = rd
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    tids.sort_unstable();
    for tid in tids {
        let read = |f: &str| {
            std::fs::read_to_string(format!("/proc/self/task/{tid}/{f}"))
                .map(|t| t.trim().to_string())
                .unwrap_or_default()
        };
        // `stat` is "tid (comm) S ...": the state follows the last ')'.
        let stat = read("stat");
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap_or("?")
            .to_string();
        let mark = if tid == main_tid { "  <-- main" } else { "" };
        s.push_str(&format!(
            "{tid} {:<16} {state} {:<28} {}{mark}\n",
            read("comm"),
            read("wchan"),
            read("syscall"),
        ));
    }
    s
}

fn gdb_stacks(pid: u32, file: &Path) -> std::io::Result<()> {
    use rustix::process::{PTracer, Pid, set_ptracer};
    let out = std::fs::OpenOptions::new().append(true).open(file)?;
    let err = out.try_clone()?;
    // Under Yama `ptrace_scope=1` only ancestors may attach. The shell
    // waits for a line on stdin, so this process can name it (the pid
    // stays the same across `exec gdb`) as its ptracer first.
    let mut child = std::process::Command::new("sh")
        .args([
            "-c",
            "read _ && exec gdb -nx -batch -p \"$1\" \
             -ex 'set pagination off' -ex 'thread apply all bt 40'",
            "sh",
            &pid.to_string(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(out)
        .stderr(err)
        .spawn()?;
    let traced = set_ptracer(PTracer::ProcessID(Pid::from_child(&child)));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"go\n");
    }
    let start = Instant::now();
    let result = loop {
        if child.try_wait()?.is_some() {
            break Ok(());
        }
        if start.elapsed() > GDB_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break Err(std::io::Error::other("gdb timed out"));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if traced.is_ok() {
        let _ = set_ptracer(PTracer::None);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_kinds() {
        let l = Duration::from_secs(3);
        assert_eq!(stall(10_000, 9_900, 0, l), None);
        assert_eq!(
            stall(10_000, 6_000, 0, l),
            Some((Kind::Loop, Duration::from_secs(4)))
        );
        // Input waits, but not long yet.
        assert_eq!(stall(10_000, 9_900, 8_000, l), None);
        assert_eq!(
            stall(10_000, 9_900, 5_000, l),
            Some((Kind::Frames, Duration::from_secs(5)))
        );
        // A silent loop explains the missing frames: report the loop.
        assert_eq!(
            stall(10_000, 5_000, 1_000, l).map(|s| s.0),
            Some(Kind::Loop)
        );
    }

    #[test]
    fn summary_lists_this_thread() {
        let tid = current_tid();
        let s = threads_summary(tid);
        assert!(
            s.lines()
                .any(|l| l.starts_with(&tid.to_string()) && l.ends_with("<-- main"))
        );
    }
}
