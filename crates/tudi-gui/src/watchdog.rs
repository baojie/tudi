//! Hang watchdog: notices when the GTK main loop stops turning and writes
//! a report of what every thread is doing.
//!
//! The main loop bumps a heartbeat every [`BEAT`]. A plain thread checks
//! it; when the main thread has been silent for longer than the limit
//! (`TUDI_HANG_SECS`, default 3 s) it writes
//! `$XDG_STATE_HOME/tudi/hang-YYYYMMDD-HHMMSS.log` with, per thread, the
//! name, state, kernel wait channel and current system call (from
//! `/proc/self/task`), then the stacks of all threads from `gdb` (a child
//! process may attach under Yama `ptrace_scope=1`). One report per stall;
//! when the loop turns again a line with the stall's length is appended.
//! `TUDI_HANG_SECS=0` turns the watchdog off.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk::glib;

/// How often the main loop bumps the heartbeat.
const BEAT: Duration = Duration::from_millis(200);
/// Default stall length that counts as a hang.
const DEFAULT_LIMIT: Duration = Duration::from_secs(3);
/// Longest time `gdb` may take to print the stacks.
const GDB_TIMEOUT: Duration = Duration::from_secs(30);

/// Milliseconds since [`epoch`] at the last heartbeat.
static LAST_BEAT: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static E: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *E.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX)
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

/// Starts the heartbeat on the main loop and the watching thread. Call on
/// the GTK main thread.
pub fn install() {
    let Some(limit) = limit() else {
        return;
    };
    let Some(dir) = tudi_core::config::state_dir() else {
        return;
    };
    LAST_BEAT.store(now_ms(), Ordering::Relaxed);
    glib::timeout_add_local(BEAT, || {
        LAST_BEAT.store(now_ms(), Ordering::Relaxed);
        glib::ControlFlow::Continue
    });
    let main_tid = current_tid();
    let spawned = std::thread::Builder::new()
        .name("tudi-watchdog".into())
        .spawn(move || watch(limit, &dir, main_tid));
    if let Err(e) = spawned {
        tracing::warn!("hang watchdog not started: {e}");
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

fn watch(limit: Duration, dir: &Path, main_tid: i32) {
    let poll = (limit / 4).clamp(Duration::from_millis(100), Duration::from_secs(1));
    // The report of the current stall, if one was written.
    let mut reported: Option<PathBuf> = None;
    loop {
        std::thread::sleep(poll);
        let silent =
            Duration::from_millis(now_ms().saturating_sub(LAST_BEAT.load(Ordering::Relaxed)));
        if silent < limit {
            if let Some(file) = reported.take() {
                append(
                    &file,
                    &format!("\nmain loop turned again (stall >= {silent:?} ago)\n"),
                );
                tracing::warn!("main loop recovered; hang report {}", file.display());
            }
            continue;
        }
        if reported.is_some() {
            continue;
        }
        match report(dir, main_tid, silent) {
            Ok(file) => {
                tracing::error!(
                    "main loop stalled for {silent:?}; hang report {}",
                    file.display()
                );
                reported = Some(file);
            }
            Err(e) => {
                tracing::error!("main loop stalled for {silent:?}; no hang report: {e}");
                reported = Some(PathBuf::new());
            }
        }
    }
}

fn append(file: &Path, text: &str) {
    if file.as_os_str().is_empty() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(file) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Writes the hang report and returns its path.
fn report(dir: &Path, main_tid: i32, silent: Duration) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = glib::DateTime::now_local()
        .and_then(|t| t.format("%Y%m%d-%H%M%S"))
        .map(|s| s.to_string())
        .unwrap_or_else(|_| now_ms().to_string());
    let file = dir.join(format!("hang-{stamp}.log"));
    let mut out = std::fs::File::create(&file)?;
    let pid = std::process::id();
    writeln!(
        out,
        "tudi-gui {} pid {pid}: GTK main loop silent for {silent:?} (main thread tid {main_tid})\n",
        env!("CARGO_PKG_VERSION")
    )?;
    writeln!(
        out,
        "== threads (/proc/self/task: tid name state wchan syscall)"
    )?;
    out.write_all(threads_summary(main_tid).as_bytes())?;
    if let Ok(stack) = std::fs::read_to_string(format!("/proc/self/task/{main_tid}/stack")) {
        writeln!(out, "\n== kernel stack of the main thread\n{stack}")?;
    }
    writeln!(out, "\n== gdb: thread apply all bt")?;
    out.flush()?;
    drop(out);
    // gdb writes straight into the report, so a slow or stuck gdb still
    // leaves the /proc summary above.
    let gdb = gdb_stacks(pid, &file);
    if let Err(e) = gdb {
        append(&file, &format!("(gdb unavailable: {e})\n"));
    }
    Ok(file)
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
    fn summary_lists_this_thread() {
        let tid = current_tid();
        let s = threads_summary(tid);
        assert!(
            s.lines()
                .any(|l| l.starts_with(&tid.to_string()) && l.ends_with("<-- main"))
        );
    }
}
