//! Background work for the GUI: listing, sorting and filtering run on worker
//! threads; results come back to the GTK main loop over a channel.
//!
//! The main thread never touches the filesystem (AGENTS.md rule 1); it sends
//! a [`Job`] and later receives a [`Reply`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, StatxFlags};
use tudi_core::listing::meta::{MetaBatch, MetaTable};
use tudi_core::listing::sort::{NameRank, SortSpec, order};

/// `[browse] pinyin_sort`, read by the worker threads when they rank names.
pub static PINYIN_SORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn name_rank(listing: &tudi_core::listing::Listing) -> NameRank {
    NameRank::with_pinyin(
        listing,
        PINYIN_SORT.load(std::sync::atomic::Ordering::Relaxed),
    )
}
use tudi_core::listing::{Kind, ListError, Lister, Listing};
use tudi_core::tree::{ListFailure, ListedDir, NodeId};

/// Number of listing threads. Listing is mostly kernel time; two threads let
/// a tree expansion proceed while a large directory is being read.
const WORKERS: usize = 2;
/// A job running this long no longer counts as a free thread: a stand-in
/// is started, so a folder that does not answer (a dead network mount)
/// never holds up listings elsewhere.
const STALL: Duration = Duration::from_secs(2);
/// A job on a network or FUSE mount running this long is reported as not
/// responding; later jobs on that mount fail at once until it returns.
pub const NOT_RESPONDING: Duration = Duration::from_secs(5);
/// Most listing threads at once (stuck ones included).
const MAX_THREADS: usize = 16;

pub enum Job {
    /// List a directory for the details pane.
    ListPane {
        path: PathBuf,
        generation: u64,
        spec: SortSpec,
        show_hidden: bool,
        /// Find-bar filter (lowercase): show only names containing it.
        filter: Option<Arc<str>>,
        /// Names of entries whose positions should be reported (to keep or
        /// set the selection).
        select: Vec<Vec<u8>>,
    },
    /// Recompute the pane order (sort change, hidden toggle, filter,
    /// metadata).
    Sort {
        generation: u64,
        listing: Arc<Listing>,
        rank: Arc<NameRank>,
        metas: MetaTable,
        spec: SortSpec,
        show_hidden: bool,
        filter: Option<Arc<str>>,
    },
    /// List the sub-directories of a tree node. With `refresh`, the node
    /// was listed before and this is a live update.
    ListTree {
        node: NodeId,
        path: PathBuf,
        show_hidden: bool,
        refresh: bool,
    },
}

/// A display order: entry indices, and each entry's position (`u32::MAX`
/// when filtered out).
pub struct Order {
    pub order: Vec<u32>,
    pub pos_of: Vec<u32>,
    /// Shown folders and other entries (for the status bar).
    pub dirs: u32,
    pub files: u32,
    /// Shown files that are images (offers the thumbnail view).
    pub images: u32,
}

pub struct PaneListing {
    pub generation: u64,
    pub listing: Arc<Listing>,
    pub rank: Arc<NameRank>,
    pub order: Order,
    /// Positions of the requested `select` entries that are visible.
    pub select: Vec<u32>,
}

pub enum Reply {
    Pane(PaneListing),
    PaneError {
        generation: u64,
        error: ListError,
    },
    Sorted {
        generation: u64,
        order: Order,
    },
    Tree {
        node: NodeId,
        refresh: bool,
        result: Result<Vec<ListedDir>, ListFailure>,
    },
    Meta(MetaBatch),
    /// Total size below the shown folder (`None`: took over a second).
    FolderSize {
        generation: u64,
        size: Option<u64>,
        /// Free space for unprivileged users on the folder's filesystem.
        available: Option<u64>,
        /// The last reply for this computation.
        done: bool,
    },
    /// Watched directories changed.
    Changed(Vec<WatchKey>),
    /// Results from the index daemon (search overlay).
    Search {
        id: u64,
        items: Vec<tudi_proto::ResultItem>,
        partial: bool,
        error: Option<String>,
    },
    /// Recent files from the index daemon.
    Recent {
        id: u64,
        items: Vec<tudi_proto::RecentItem>,
        since: i64,
        partial: bool,
        error: Option<String>,
    },
    /// The folder history (for the "Frequent" view).
    History(crate::history::Snapshot),
}

/// What a directory watch belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WatchKey {
    /// The folder shown in a tab's details list (by tab id).
    Pane(u64),
    /// An expanded folder in the tree.
    Tree(NodeId),
}

#[derive(Clone)]
pub struct Worker {
    jobs: async_channel::Sender<Job>,
    replies: async_channel::Sender<Reply>,
    pool: Arc<Pool>,
}

impl Worker {
    /// Start the worker threads. Replies arrive on the returned receiver.
    pub fn start() -> (Self, async_channel::Receiver<Reply>) {
        let (jobs, job_rx) = async_channel::unbounded::<Job>();
        let (replies, reply_rx) = async_channel::unbounded::<Reply>();
        let pool = Pool::start(
            job_rx,
            replies.clone(),
            Box::new(read_mountinfo),
            Box::new(run_job),
        );
        (
            Self {
                jobs,
                replies,
                pool,
            },
            reply_rx,
        )
    }

    /// Queue lengths and the listing threads' jobs, for diagnostic dumps.
    pub fn describe(&self) -> String {
        format!(
            "jobs queued {}, replies queued {}; {}",
            self.jobs.len(),
            self.replies.len(),
            self.pool.describe()
        )
    }

    pub fn send(&self, job: Job) {
        // The workers live as long as the process; a send cannot fail.
        let _ = self.jobs.send_blocking(job);
    }

    /// A sender for replies produced elsewhere (e.g. the directory watcher).
    pub fn reply_sender(&self) -> async_channel::Sender<Reply> {
        self.replies.clone()
    }

    /// Compute the total size below `path` on its own thread, giving up
    /// after one second or when `cancel` is set. Replies `FolderSize`.
    pub fn folder_size(
        &self,
        path: PathBuf,
        generation: u64,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let tx = self.replies.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let available = rustix::fs::statvfs(&path)
                .ok()
                .map(|v| v.f_bavail.saturating_mul(v.f_frsize));
            let _ = tx.send_blocking(Reply::FolderSize {
                generation,
                size: None,
                available,
                done: false,
            });
            let size = tudi_core::listing::meta::tree_size(&path, deadline, &cancel);
            let _ = tx.send_blocking(Reply::FolderSize {
                generation,
                size,
                available,
                done: true,
            });
        });
    }

    /// A sink for metadata batches, forwarding them as [`Reply::Meta`].
    pub fn meta_sink(&self) -> tudi_core::listing::meta::Sink {
        let tx = self.replies.clone();
        Arc::new(move |b| {
            let _ = tx.send_blocking(Reply::Meta(b));
        })
    }
}

fn read_mountinfo() -> String {
    std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

/// What a running job is about, for the pool's supervisor.
#[derive(Clone)]
enum Target {
    Pane {
        path: PathBuf,
        generation: u64,
    },
    Tree {
        path: PathBuf,
        node: NodeId,
        refresh: bool,
    },
}

impl Target {
    fn of(job: &Job) -> Option<Self> {
        match job {
            Job::ListPane {
                path, generation, ..
            } => Some(Self::Pane {
                path: path.clone(),
                generation: *generation,
            }),
            Job::ListTree {
                path,
                node,
                refresh,
                ..
            } => Some(Self::Tree {
                path: path.clone(),
                node: *node,
                refresh: *refresh,
            }),
            Job::Sort { .. } => None,
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Pane { path, .. } | Self::Tree { path, .. } => path,
        }
    }

    /// The error reply for a folder whose mount does not answer.
    fn not_responding(&self, mount: &Path) -> Reply {
        let message = format!("{} is not responding", mount.display());
        match self {
            Self::Pane { path, generation } => Reply::PaneError {
                generation: *generation,
                error: ListError {
                    path: path.clone(),
                    source: std::io::Error::new(std::io::ErrorKind::TimedOut, message),
                },
            },
            Self::Tree { node, refresh, .. } => Reply::Tree {
                node: *node,
                refresh: *refresh,
                result: Err(ListFailure {
                    kind: std::io::ErrorKind::TimedOut,
                    message,
                }),
            },
        }
    }
}

struct Busy {
    since: Instant,
    target: Option<Target>,
    /// Counted as stuck (past [`STALL`]).
    stalled: bool,
    /// The network/FUSE mount it waits on, once reported (past
    /// [`NOT_RESPONDING`]).
    dead_mount: Option<PathBuf>,
}

#[derive(Default)]
struct PoolState {
    /// Listing threads alive.
    alive: usize,
    next_id: u64,
    busy: HashMap<u64, Busy>,
    /// Mounts with a reported job still out, and how many.
    dead_mounts: HashMap<PathBuf, usize>,
}

impl PoolState {
    fn stalled(&self) -> usize {
        self.busy.values().filter(|b| b.stalled).count()
    }
}

/// The listing threads. A thread stuck in the kernel (a dead `sshfs`
/// mount blocks `getdents` forever) cannot be cancelled; the pool counts
/// it out and starts a stand-in, keeps no more than [`WORKERS`] free
/// threads once it returns, and fails new jobs on a mount that does not
/// answer instead of sending more threads into it.
struct Pool {
    state: Mutex<PoolState>,
    jobs: async_channel::Receiver<Job>,
    replies: async_channel::Sender<Reply>,
    mountinfo: Box<dyn Fn() -> String + Send + Sync>,
    runner: Box<Runner>,
}

type Runner = dyn Fn(&mut Lister, Job) -> Reply + Send + Sync;

impl Pool {
    fn start(
        jobs: async_channel::Receiver<Job>,
        replies: async_channel::Sender<Reply>,
        mountinfo: Box<dyn Fn() -> String + Send + Sync>,
        runner: Box<Runner>,
    ) -> Arc<Self> {
        let pool = Arc::new(Self {
            state: Mutex::default(),
            jobs,
            replies,
            mountinfo,
            runner,
        });
        for _ in 0..WORKERS {
            pool.spawn_worker();
        }
        let p = Arc::downgrade(&pool);
        std::thread::Builder::new()
            .name("tudi-list-watch".into())
            .spawn(move || {
                while let Some(pool) = p.upgrade() {
                    if pool.replies.is_closed() {
                        return;
                    }
                    pool.supervise();
                    drop(pool);
                    std::thread::sleep(Duration::from_millis(250));
                }
            })
            .expect("spawn listing supervisor");
        pool
    }

    fn spawn_worker(self: &Arc<Self>) {
        let n = {
            let mut st = self.state.lock().unwrap();
            st.alive += 1;
            st.next_id += 1;
            st.next_id
        };
        let pool = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("tudi-list-{}", n - 1))
            .spawn(move || run(&pool, n));
        if let Err(e) = spawned {
            tracing::error!("cannot start a listing thread: {e}");
            self.state.lock().unwrap().alive -= 1;
        }
    }

    /// Count out stuck jobs, report the ones on dead mounts, and keep
    /// [`WORKERS`] threads free.
    fn supervise(self: &Arc<Self>) {
        let mut reports = Vec::new();
        let spawn = {
            let mut st = self.state.lock().unwrap();
            let mut table: Option<String> = None;
            let mut newly_dead = Vec::new();
            for b in st.busy.values_mut() {
                let age = b.since.elapsed();
                if age >= STALL && !b.stalled {
                    b.stalled = true;
                }
                if age < NOT_RESPONDING || b.dead_mount.is_some() {
                    continue;
                }
                let Some(target) = &b.target else { continue };
                let table = table.get_or_insert_with(|| (self.mountinfo)());
                if let Some(m) = tudi_core::mounts::remote_mount_of(table, target.path()) {
                    tracing::warn!(
                        "listing {} has not returned for {age:?}: {} is not responding",
                        target.path().display(),
                        m.display()
                    );
                    reports.push(target.not_responding(&m));
                    newly_dead.push(m.clone());
                    b.dead_mount = Some(m);
                }
            }
            // Other jobs already waiting on a mount just found dead wait on
            // the same server: report them now, not 5 s after each began.
            if !newly_dead.is_empty() {
                let mut more = Vec::new();
                for b in st.busy.values_mut() {
                    let Some(target) = b.target.as_ref().filter(|_| b.dead_mount.is_none()) else {
                        continue;
                    };
                    if let Some(m) = newly_dead.iter().find(|m| target.path().starts_with(m)) {
                        reports.push(target.not_responding(m));
                        b.dead_mount = Some(m.clone());
                        more.push(m.clone());
                    }
                }
                newly_dead.extend(more);
            }
            for m in newly_dead {
                *st.dead_mounts.entry(m).or_default() += 1;
            }
            let free = st.alive - st.stalled();
            (WORKERS.saturating_sub(free)).min(MAX_THREADS.saturating_sub(st.alive))
        };
        for r in reports {
            let _ = self.replies.send_blocking(r);
        }
        for _ in 0..spawn {
            self.spawn_worker();
        }
    }

    fn describe(&self) -> String {
        let st = self.state.lock().unwrap();
        let mut s = format!("listing threads {} alive", st.alive);
        let mut busy: Vec<_> = st.busy.values().collect();
        busy.sort_by_key(|b| b.since);
        for b in busy {
            let what = match &b.target {
                Some(t) => t.path().display().to_string(),
                None => "sort".into(),
            };
            s.push_str(&format!(
                "; busy {:.1}s on {what}{}",
                b.since.elapsed().as_secs_f64(),
                if b.stalled { " (stalled)" } else { "" }
            ));
        }
        for (m, n) in &st.dead_mounts {
            s.push_str(&format!("; {} not responding ({n} jobs out)", m.display()));
        }
        s
    }

    /// The dead mount holding `path`, if any.
    fn dead_mount_for(&self, path: &Path) -> Option<PathBuf> {
        let st = self.state.lock().unwrap();
        st.dead_mounts.keys().find(|m| path.starts_with(m)).cloned()
    }

    fn begin(&self, id: u64, target: Option<Target>) {
        self.state.lock().unwrap().busy.insert(
            id,
            Busy {
                since: Instant::now(),
                target,
                stalled: false,
                dead_mount: None,
            },
        );
    }

    /// The job of thread `id` returned. Returns whether the thread should
    /// exit (a stand-in took its place while it was stuck).
    fn end(&self, id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(b) = st.busy.remove(&id) else {
            return false;
        };
        if let Some(m) = b.dead_mount {
            tracing::info!("{} answers again", m.display());
            if let Some(n) = st.dead_mounts.get_mut(&m) {
                *n -= 1;
                if *n == 0 {
                    st.dead_mounts.remove(&m);
                }
            }
        }
        let free = st.alive - st.stalled();
        if b.stalled && free > WORKERS {
            st.alive -= 1;
            return true;
        }
        false
    }
}

fn run(pool: &Pool, id: u64) {
    let mut lister = Lister::new();
    while let Ok(job) = pool.jobs.recv_blocking() {
        let target = Target::of(&job);
        if let Some(t) = &target
            && let Some(m) = pool.dead_mount_for(t.path())
        {
            if pool.replies.send_blocking(t.not_responding(&m)).is_err() {
                return;
            }
            continue;
        }
        pool.begin(id, target);
        let reply = (pool.runner)(&mut lister, job);
        let exit = pool.end(id);
        if pool.replies.send_blocking(reply).is_err() {
            return;
        }
        if exit {
            return;
        }
    }
}

fn run_job(lister: &mut Lister, job: Job) -> Reply {
    match job {
        Job::ListPane {
            path,
            generation,
            spec,
            show_hidden,
            filter,
            select,
        } => match lister.list(&path, generation) {
            Ok(listing) => {
                let rank = name_rank(&listing);
                let metas = MetaTable::new(listing.len());
                let order = filtered_order(
                    &listing,
                    &rank,
                    &metas,
                    spec,
                    show_hidden,
                    filter.as_deref(),
                );
                let select = positions_of(&listing, &order, &select);
                Reply::Pane(PaneListing {
                    generation,
                    listing: Arc::new(listing),
                    rank: Arc::new(rank),
                    order,
                    select,
                })
            }
            Err(error) => Reply::PaneError { generation, error },
        },
        Job::Sort {
            generation,
            listing,
            rank,
            metas,
            spec,
            show_hidden,
            filter,
        } => Reply::Sorted {
            generation,
            order: filtered_order(
                &listing,
                &rank,
                &metas,
                spec,
                show_hidden,
                filter.as_deref(),
            ),
        },
        Job::ListTree {
            node,
            path,
            show_hidden,
            refresh,
        } => Reply::Tree {
            node,
            refresh,
            result: list_subdirs(lister, &path, show_hidden),
        },
    }
}

/// Visible positions of the entries named in `names`.
fn positions_of(listing: &Listing, order: &Order, names: &[Vec<u8>]) -> Vec<u32> {
    if names.is_empty() {
        return Vec::new();
    }
    let wanted: std::collections::HashSet<&[u8]> = names.iter().map(|n| n.as_slice()).collect();
    (0..listing.len())
        .filter(|&i| wanted.contains(listing.name(i)))
        .map(|i| order.pos_of[i])
        .filter(|&p| p != u32::MAX)
        .collect()
}

/// Whether `name` contains `needle_lower` (already lowercase), ignoring
/// case. Shared by the find bar's jump and its filter so both agree.
pub fn name_contains(name: &[u8], needle_lower: &str) -> bool {
    String::from_utf8_lossy(name)
        .to_lowercase()
        .contains(needle_lower)
}

pub fn is_hidden(name: &[u8]) -> bool {
    name.first() == Some(&b'.')
}

fn filtered_order(
    listing: &Listing,
    rank: &NameRank,
    metas: &MetaTable,
    spec: SortSpec,
    show_hidden: bool,
    filter: Option<&str>,
) -> Order {
    let mut order = order(listing, rank, metas, spec);
    if !show_hidden {
        order.retain(|&i| !is_hidden(listing.name(i as usize)));
    }
    if let Some(needle) = filter.filter(|f| !f.is_empty()) {
        order.retain(|&i| name_contains(listing.name(i as usize), needle));
    }
    let mut pos_of = vec![u32::MAX; listing.len()];
    let (mut dirs, mut images) = (0, 0);
    for (p, &i) in order.iter().enumerate() {
        pos_of[i as usize] = p as u32;
        if metas.kind(listing, i as usize) == Kind::Dir {
            dirs += 1;
        } else if crate::thumbs::is_image(listing.name(i as usize)) {
            images += 1;
        }
    }
    let files = order.len() as u32 - dirs;
    Order {
        order,
        pos_of,
        dirs,
        files,
        images,
    }
}

/// Sub-directories of `path` in natural order, for the folder tree.
/// Entries of unknown type and symlinks are resolved with `statx`
/// (following symlinks, so a symlink to a directory is shown as one,
/// marked as a link).
fn list_subdirs(
    lister: &mut Lister,
    path: &std::path::Path,
    show_hidden: bool,
) -> Result<Vec<ListedDir>, ListFailure> {
    let listing = lister.list(path, 0).map_err(|e| ListFailure {
        kind: e.kind(),
        message: e.source.to_string(),
    })?;
    let is_dir = |i: usize| match listing.kind(i) {
        Kind::Dir => true,
        Kind::Unknown | Kind::Symlink => rustix::fs::statx(
            listing.dir(),
            listing.name_cstr(i),
            AtFlags::STATX_DONT_SYNC,
            StatxFlags::TYPE,
        )
        .is_ok_and(|st| u32::from(st.stx_mode) & 0o170000 == 0o040000),
        _ => false,
    };
    let rank = name_rank(&listing);
    Ok(rank
        .sorted()
        .iter()
        .map(|&i| i as usize)
        .filter(|&i| show_hidden || !is_hidden(listing.name(i)))
        .filter(|&i| is_dir(i))
        .map(|i| ListedDir {
            name: listing.name(i).into(),
            link: listing.kind(i) == Kind::Symlink,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing pool whose "filesystem" hangs under `/dead` (a FUSE mount
    /// in the fake table) until `release` is sent, and answers at once
    /// elsewhere.
    fn hanging_pool() -> (
        async_channel::Sender<Job>,
        async_channel::Receiver<Reply>,
        std::sync::mpsc::SyncSender<()>,
        Arc<Pool>,
    ) {
        let (jobs, job_rx) = async_channel::unbounded();
        let (replies, reply_rx) = async_channel::unbounded();
        let (release, gate) = std::sync::mpsc::sync_channel::<()>(0);
        let gate = Mutex::new(gate);
        let runner = move |_: &mut Lister, job: Job| {
            let Some(Target::Pane { path, generation }) = Target::of(&job) else {
                unreachable!()
            };
            if path.starts_with("/dead") {
                let _ = gate.lock().unwrap().recv();
            }
            Reply::PaneError {
                generation,
                error: ListError {
                    path,
                    source: std::io::Error::other("listed"),
                },
            }
        };
        let table = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
                     2 1 0:70 / /dead rw - fuse.sshfs host:/ rw\n";
        let pool = Pool::start(
            job_rx,
            replies,
            Box::new(move || table.to_string()),
            Box::new(runner),
        );
        (jobs, reply_rx, release, pool)
    }

    fn pane(path: &str, generation: u64) -> Job {
        Job::ListPane {
            path: path.into(),
            generation,
            spec: SortSpec::default(),
            show_hidden: false,
            filter: None,
            select: Vec::new(),
        }
    }

    fn next(rx: &async_channel::Receiver<Reply>, within: Duration) -> (u64, std::io::ErrorKind) {
        let start = Instant::now();
        loop {
            match rx.try_recv() {
                Ok(Reply::PaneError { generation, error }) => return (generation, error.kind()),
                Ok(_) => unreachable!(),
                Err(_) => {
                    assert!(start.elapsed() < within, "no reply within {within:?}");
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    #[test]
    fn a_dead_mount_never_holds_up_other_listings() {
        let (jobs, rx, release, pool) = hanging_pool();
        // Both regular threads go into the dead mount.
        jobs.send_blocking(pane("/dead/a", 1)).unwrap();
        jobs.send_blocking(pane("/dead/b", 2)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // A local folder is still listed, by a stand-in thread.
        jobs.send_blocking(pane("/home/x", 3)).unwrap();
        assert_eq!(next(&rx, STALL + Duration::from_secs(1)).0, 3);
        // The stuck listings are reported as not responding...
        let mut stuck = [next(&rx, NOT_RESPONDING), next(&rx, Duration::from_secs(1))];
        stuck.sort();
        assert_eq!(
            stuck,
            [
                (1, std::io::ErrorKind::TimedOut),
                (2, std::io::ErrorKind::TimedOut)
            ]
        );
        // ...and the next one on that mount fails at once.
        jobs.send_blocking(pane("/dead/c", 4)).unwrap();
        assert_eq!(
            next(&rx, Duration::from_millis(500)),
            (4, std::io::ErrorKind::TimedOut)
        );
        // The mount answers again: the late results arrive, the stand-ins
        // retire, and the mount is listed normally.
        release.send(()).unwrap();
        release.send(()).unwrap();
        let mut late = [
            next(&rx, Duration::from_secs(1)),
            next(&rx, Duration::from_secs(1)),
        ];
        late.sort();
        assert_eq!(late.map(|r| r.0), [1, 2]);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(pool.state.lock().unwrap().alive, WORKERS);
        jobs.send_blocking(pane("/home/y", 5)).unwrap();
        assert_eq!(
            next(&rx, Duration::from_secs(1)),
            (5, std::io::ErrorKind::Other)
        );
    }

    #[test]
    fn a_later_listing_on_a_dead_mount_is_reported_with_the_first() {
        let (jobs, rx, release, _pool) = hanging_pool();
        jobs.send_blocking(pane("/dead/a", 1)).unwrap();
        jobs.send_blocking(pane("/dead/b", 2)).unwrap();
        // Waits for a stand-in, starts before the mount is known dead.
        std::thread::sleep(Duration::from_millis(1000));
        jobs.send_blocking(pane("/dead/c", 3)).unwrap();
        let start = Instant::now();
        let mut stuck: Vec<_> = (0..3)
            .map(|_| next(&rx, NOT_RESPONDING + Duration::from_secs(1)))
            .collect();
        stuck.sort();
        assert_eq!(stuck.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2, 3]);
        // All within one supervisor round of the first report, not 5 s
        // after the third began.
        assert!(
            start.elapsed() < NOT_RESPONDING,
            "reported after {:?}",
            start.elapsed()
        );
        for _ in 0..3 {
            release.send(()).unwrap();
        }
    }

    #[test]
    fn name_contains_ignores_case_and_handles_bytes() {
        assert!(name_contains(b"Report-2025.PDF", "port-2025.pdf"));
        assert!(name_contains("资料Notes.txt".as_bytes(), "料notes"));
        assert!(name_contains(b"bad\xffname", "name"));
        assert!(!name_contains(b"alpha", "beta"));
    }
}
