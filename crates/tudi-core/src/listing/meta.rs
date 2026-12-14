//! Metadata phase (PLAN §5.1): `statx` per entry on a worker pool, visible
//! rows first, results delivered in batches.
//!
//! `statx` uses `AT_SYMLINK_NOFOLLOW | AT_STATX_DONT_SYNC` relative to the
//! listing's open directory, so symlinks (including loops) are never followed
//! and network filesystems are not forced to sync. A symlink gets one more
//! `statx` that does follow it, for [`LinkTarget`] (what its icon shows),
//! unless its target lies on a network or FUSE mount the listing is not on.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rustix::fs::{AtFlags, StatxFlags};

use super::{Kind, Listing};

/// Whether an entry's metadata is known yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetaStatus {
    #[default]
    Pending,
    Ok,
    /// `statx` failed (e.g. the entry vanished or is unreadable).
    Failed,
}

/// Metadata of one entry. `Default` is "pending".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub status: MetaStatus,
    pub size: u64,
    /// Modification time, seconds since the Unix epoch.
    pub mtime: i64,
    pub mtime_nsec: u32,
    /// `st_mode` (type and permission bits).
    pub mode: u32,
    /// For a symlink: what it points to.
    pub link: LinkTarget,
}

/// What a symlink points to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkTarget {
    /// Not a symlink (or not fetched yet).
    #[default]
    None,
    Dir,
    /// A file or anything else that is not a directory.
    File,
    /// A regular file with an execute bit.
    Executable,
    /// The target does not exist (or cannot be reached: a loop, no
    /// permission).
    Broken,
    /// Not followed: the target is on a network or FUSE mount, which may
    /// not answer.
    Unchecked,
}

impl Meta {
    pub fn failed() -> Self {
        Self {
            status: MetaStatus::Failed,
            ..Self::default()
        }
    }

    /// Entry type from `mode`, or `None` unless the status is `Ok`.
    pub fn kind(&self) -> Option<Kind> {
        if self.status != MetaStatus::Ok {
            return None;
        }
        Some(match self.mode & 0o170000 {
            0o100000 => Kind::File,
            0o040000 => Kind::Dir,
            0o120000 => Kind::Symlink,
            _ => Kind::Other,
        })
    }
}

/// `statx` entry `i` of `listing`, without following symlinks. A symlink
/// is then followed once to find its [`LinkTarget`].
pub fn stat_entry(listing: &Listing, i: usize) -> Meta {
    stat_entry_with(listing, i, || None)
}

/// The mount table and the listed folder's path, to decide whether a
/// symlink may be followed.
type Mounts<'a> = Option<&'a (String, std::path::PathBuf)>;

/// [`stat_entry`], given [`Mounts`] (asked for only if entry `i` is a
/// symlink): a link whose target is on a network or FUSE mount other than
/// the listing's own is not followed.
fn stat_entry_with<'a>(listing: &Listing, i: usize, mounts: impl FnOnce() -> Mounts<'a>) -> Meta {
    let mask = StatxFlags::TYPE | StatxFlags::MODE | StatxFlags::SIZE | StatxFlags::MTIME;
    match rustix::fs::statx(
        listing.dir(),
        listing.name_cstr(i),
        AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC,
        mask,
    ) {
        Ok(st) => {
            let mode = u32::from(st.stx_mode);
            let link = if mode & 0o170000 == 0o120000 {
                link_target(listing, i, mounts())
            } else {
                LinkTarget::None
            };
            Meta {
                status: MetaStatus::Ok,
                size: st.stx_size,
                mtime: st.stx_mtime.tv_sec,
                mtime_nsec: st.stx_mtime.tv_nsec,
                mode,
                link,
            }
        }
        Err(_) => Meta::failed(),
    }
}

/// Follow symlink `i` of `listing` (one `readlink` and one `statx`).
fn link_target(listing: &Listing, i: usize, mounts: Mounts) -> LinkTarget {
    if let Some((table, dir)) = mounts {
        let Ok(target) = rustix::fs::readlinkat(listing.dir(), listing.name_cstr(i), Vec::new())
        else {
            return LinkTarget::Broken;
        };
        use std::os::unix::ffi::OsStrExt;
        let target = dir.join(std::ffi::OsStr::from_bytes(target.as_bytes()));
        if let Some(m) = crate::mounts::remote_mount_of(table, &target)
            && !dir.starts_with(&m)
        {
            return LinkTarget::Unchecked;
        }
    }
    match rustix::fs::statx(
        listing.dir(),
        listing.name_cstr(i),
        AtFlags::STATX_DONT_SYNC,
        StatxFlags::TYPE | StatxFlags::MODE,
    ) {
        Ok(st) => match u32::from(st.stx_mode) {
            m if m & 0o170000 == 0o040000 => LinkTarget::Dir,
            m if m & 0o170000 == 0o100000 && m & 0o111 != 0 => LinkTarget::Executable,
            _ => LinkTarget::File,
        },
        Err(_) => LinkTarget::Broken,
    }
}

/// What a size walk has found so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SizeStats {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Entries that could not be read (permissions, vanished).
    pub errors: u64,
}

/// Walk everything below `dir` (apparent sizes, symlinks not followed and
/// counted as files, staying on `dir`'s filesystem), calling `progress`
/// about every 100 ms. Returns `None` if `cancel` is set or `deadline`
/// passes first.
pub fn walk_size(
    dir: &std::path::Path,
    deadline: Option<std::time::Instant>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&SizeStats),
) -> Option<SizeStats> {
    use rustix::fs::{Mode, OFlags, RawDir};
    use std::mem::MaybeUninit;
    use std::time::{Duration, Instant};

    let stop = || cancel.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() > d);
    let root = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let mnt = rustix::fs::statx(&root, c".", AtFlags::empty(), StatxFlags::MNT_ID)
        .ok()?
        .stx_mnt_id;
    let mut buf = vec![MaybeUninit::<u8>::uninit(); 64 * 1024];
    let mut stack = vec![root];
    let mut st = SizeStats::default();
    let mut last_report = Instant::now();
    let mut seen = 0u32;
    while let Some(fd) = stack.pop() {
        let mut names: Vec<std::ffi::CString> = Vec::new();
        let mut raw = RawDir::new(&fd, &mut buf);
        loop {
            match raw.next() {
                Some(Ok(e)) => {
                    let n = e.file_name();
                    if n.to_bytes() != b"." && n.to_bytes() != b".." {
                        names.push(n.to_owned());
                    }
                }
                Some(Err(_)) => {
                    st.errors += 1;
                    break;
                }
                None => break,
            }
        }
        for name in names {
            seen += 1;
            if seen.is_multiple_of(256) {
                if stop() {
                    return None;
                }
                if last_report.elapsed() >= Duration::from_millis(100) {
                    progress(&st);
                    last_report = Instant::now();
                }
            }
            let Ok(x) = rustix::fs::statx(
                &fd,
                name.as_c_str(),
                AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC,
                StatxFlags::TYPE | StatxFlags::SIZE | StatxFlags::MNT_ID,
            ) else {
                st.errors += 1;
                continue;
            };
            if u32::from(x.stx_mode) & 0o170000 == 0o040000 {
                st.dirs += 1;
                if x.stx_mnt_id == mnt {
                    match rustix::fs::openat(
                        &fd,
                        name.as_c_str(),
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                        Mode::empty(),
                    ) {
                        Ok(sub) => stack.push(sub),
                        Err(_) => st.errors += 1,
                    }
                }
            } else {
                st.files += 1;
                st.bytes += x.stx_size;
            }
        }
        if stop() {
            return None;
        }
    }
    progress(&st);
    Some(st)
}

/// Total size in bytes below `dir`, or `None` past `deadline` or on
/// `cancel`. For the status bar (see [`walk_size`]).
pub fn tree_size(
    dir: &std::path::Path,
    deadline: std::time::Instant,
    cancel: &AtomicBool,
) -> Option<u64> {
    walk_size(dir, Some(deadline), cancel, |_| {}).map(|s| s.bytes)
}

/// Metadata for every entry of one listing, filled in from batches.
#[derive(Clone, Debug, Default)]
pub struct MetaTable {
    metas: Vec<Meta>,
    /// Entries whose `getdents` type was unknown and has been resolved.
    resolved_unknown: usize,
}

impl MetaTable {
    pub fn new(len: usize) -> Self {
        Self {
            metas: vec![Meta::default(); len],
            resolved_unknown: 0,
        }
    }

    pub fn get(&self, i: usize) -> &Meta {
        &self.metas[i]
    }

    /// Apply a batch. Returns true if it resolved a `DT_UNKNOWN` type, in
    /// which case a "directories first" order may need re-sorting.
    pub fn apply(&mut self, listing: &Listing, batch: &MetaBatch) -> bool {
        let before = self.resolved_unknown;
        for &(i, meta) in &batch.items {
            let i = i as usize;
            if listing.kind(i) == Kind::Unknown
                && self.metas[i].status == MetaStatus::Pending
                && meta.kind().is_some()
            {
                self.resolved_unknown += 1;
            }
            self.metas[i] = meta;
        }
        self.resolved_unknown != before
    }

    /// Entry type: from `getdents`, or from `statx` if that was unknown.
    pub fn kind(&self, listing: &Listing, i: usize) -> Kind {
        match listing.kind(i) {
            Kind::Unknown => self.metas[i].kind().unwrap_or(Kind::Unknown),
            k => k,
        }
    }
}

/// A batch of metadata results for one listing generation.
#[derive(Debug, Default)]
pub struct MetaBatch {
    pub generation: u64,
    /// `(entry index, metadata)`.
    pub items: Vec<(u32, Meta)>,
    /// Set on the last batch when every entry has been fetched (not sent
    /// after a cancel).
    pub complete: bool,
}

/// Receives batches on a worker thread; typically forwards to a channel.
pub type Sink = Arc<dyn Fn(MetaBatch) + Send + Sync>;

/// Results are flushed every this many entries.
const BATCH: usize = 256;

struct Shared {
    listing: Arc<Listing>,
    /// One bit per entry: claimed by a worker.
    claimed: Vec<AtomicU64>,
    /// Priority entries (visible rows), popped from the end.
    priority: Mutex<Vec<u32>>,
    /// Next entry for the background sweep.
    cursor: AtomicUsize,
    cancelled: AtomicBool,
    active: AtomicUsize,
    sink: Sink,
    /// `/proc/self/mountinfo` and the listed folder's path, read when the
    /// first symlink is met.
    mounts: OnceLock<Option<(String, std::path::PathBuf)>>,
}

impl Shared {
    fn claim(&self, i: usize) -> bool {
        let bit = 1u64 << (i % 64);
        self.claimed[i / 64].fetch_or(bit, Ordering::AcqRel) & bit == 0
    }

    /// Next entry to fetch, and whether it came from the priority queue.
    fn next(&self) -> Option<(usize, bool)> {
        {
            let mut q = self.priority.lock().unwrap();
            while let Some(i) = q.pop() {
                if self.claim(i as usize) {
                    return Some((i as usize, true));
                }
            }
        }
        loop {
            let i = self.cursor.fetch_add(1, Ordering::Relaxed);
            if i >= self.listing.len() {
                return None;
            }
            if self.claim(i) {
                return Some((i, false));
            }
        }
    }

    fn priority_empty(&self) -> bool {
        self.priority.lock().unwrap().is_empty()
    }

    fn flush(&self, items: &mut Vec<(u32, Meta)>) {
        if !items.is_empty() {
            (self.sink)(MetaBatch {
                generation: self.listing.generation,
                items: std::mem::take(items),
                complete: false,
            });
        }
    }

    fn work(&self) {
        let mut items = Vec::with_capacity(BATCH);
        while !self.cancelled.load(Ordering::Relaxed) {
            let Some((i, prio)) = self.next() else { break };
            let meta = stat_entry_with(&self.listing, i, || {
                self.mounts
                    .get_or_init(|| {
                        use std::os::fd::AsRawFd;
                        let fd = self.listing.dir().as_raw_fd();
                        let dir = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
                        Some((std::fs::read_to_string("/proc/self/mountinfo").ok()?, dir))
                    })
                    .as_ref()
            });
            items.push((i as u32, meta));
            // Visible rows go out as soon as the priority queue drains.
            if items.len() >= BATCH || (prio && self.priority_empty()) {
                self.flush(&mut items);
            }
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        self.flush(&mut items);
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            (self.sink)(MetaBatch {
                generation: self.listing.generation,
                items: Vec::new(),
                complete: true,
            });
        }
    }
}

fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("tudi-meta-{i}"))
            .build()
            .expect("metadata thread pool")
    })
}

/// Fetches metadata for one listing in the background. Dropping it cancels
/// the remaining work.
pub struct MetaFetcher {
    shared: Arc<Shared>,
}

impl MetaFetcher {
    /// Start fetching with `workers` threads (capped by the pool size).
    /// `priority` entries (e.g. the initially visible rows) go first, in
    /// order.
    pub fn start(listing: Arc<Listing>, priority: &[u32], workers: usize, sink: Sink) -> Self {
        let n = listing.len();
        let workers = workers.max(1).min(n.max(1));
        let shared = Arc::new(Shared {
            claimed: (0..n.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            priority: Mutex::new(priority.iter().rev().copied().collect()),
            cursor: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            active: AtomicUsize::new(workers),
            listing,
            sink,
            mounts: OnceLock::new(),
        });
        for _ in 0..workers {
            let s = shared.clone();
            pool().spawn(move || s.work());
        }
        Self { shared }
    }

    /// Replace the priority queue, e.g. when the visible rows change.
    pub fn prioritize(&self, entries: &[u32]) {
        let mut q = self.shared.priority.lock().unwrap();
        q.clear();
        q.extend(entries.iter().rev().copied());
    }

    /// Stop; batches already sent may still arrive and are not `complete`.
    pub fn cancel(&self) {
        self.shared.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for MetaFetcher {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::super::{Kind, Lister, Listing};
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    fn collect(rx: &mpsc::Receiver<MetaBatch>) -> Vec<MetaBatch> {
        let mut out = Vec::new();
        loop {
            let b = rx.recv_timeout(Duration::from_secs(10)).expect("batch");
            let done = b.complete;
            out.push(b);
            if done {
                return out;
            }
        }
    }

    fn channel_sink() -> (Sink, mpsc::Receiver<MetaBatch>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        (Arc::new(move |b| tx.lock().unwrap().send(b).unwrap()), rx)
    }

    #[test]
    fn symlinks_report_what_they_point_to() {
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), b"f", 1);
        touch(t.path(), b"x", 1);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(t.path().join("x"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        symlink("x", t.path().join("to-exec")).unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        symlink("d", t.path().join("to-dir")).unwrap();
        symlink("f", t.path().join("to-file")).unwrap();
        symlink("missing", t.path().join("dangling")).unwrap();
        symlink("loop", t.path().join("loop")).unwrap();
        let l = Lister::new().list(t.path(), 0).unwrap();
        let dir = std::fs::canonicalize(t.path()).unwrap();
        // The listed folder is on a "FUSE" mount: links staying on it are
        // followed; one leaving it for another such mount is not.
        let table = format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
             2 1 0:50 / {d} rw - fuse.sshfs h:/ rw\n\
             3 1 0:51 / /net/dead rw - fuse.sshfs g:/ rw\n",
            d = dir.display()
        );
        let mounts = (table, dir);
        symlink("/net/dead/x", t.path().join("remote")).unwrap();
        let l2 = Lister::new().list(t.path(), 0).unwrap();
        let want = |n: &[u8]| match n {
            b"to-dir" => LinkTarget::Dir,
            b"to-file" => LinkTarget::File,
            b"to-exec" => LinkTarget::Executable,
            b"dangling" | b"loop" => LinkTarget::Broken,
            b"remote" => LinkTarget::Unchecked,
            _ => LinkTarget::None,
        };
        for i in 0..l.len() {
            assert_eq!(stat_entry(&l, i).link, want(l.name(i)), "{:?}", l.name(i));
        }
        for i in 0..l2.len() {
            let m = stat_entry_with(&l2, i, || Some(&mounts));
            assert_eq!(m.link, want(l2.name(i)), "{:?}", l2.name(i));
        }
    }

    #[test]
    fn stat_reports_size_mode_and_does_not_follow_symlinks() {
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), b"f", 1234);
        symlink("loop", t.path().join("loop")).unwrap();
        std::fs::create_dir(t.path().join("d")).unwrap();
        let l = Lister::new().list(t.path(), 0).unwrap();
        for i in 0..l.len() {
            let m = stat_entry(&l, i);
            assert_eq!(m.status, MetaStatus::Ok);
            match l.name(i) {
                b"f" => {
                    assert_eq!(m.size, 1234);
                    assert_eq!(m.kind(), Some(Kind::File));
                    assert!(m.mtime > 1_600_000_000);
                }
                b"loop" => assert_eq!(m.kind(), Some(Kind::Symlink)),
                b"d" => assert_eq!(m.kind(), Some(Kind::Dir)),
                n => panic!("unexpected {n:?}"),
            }
        }
    }

    #[test]
    fn tree_size_sums_files_and_respects_deadline() {
        use std::time::{Duration, Instant};
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), b"a", 100);
        std::fs::create_dir_all(t.path().join("d/e")).unwrap();
        std::fs::write(t.path().join("d/e/b"), vec![0u8; 50]).unwrap();
        symlink("/usr", t.path().join("link")).unwrap();
        let none = AtomicBool::new(false);
        let far = Instant::now() + Duration::from_secs(10);
        // Files 100 + 50, plus the symlink itself (its target's length);
        // the link is not followed into /usr.
        assert_eq!(
            tree_size(t.path(), far, &none),
            Some(150 + "/usr".len() as u64)
        );
        // An expired deadline gives up.
        assert_eq!(
            tree_size(t.path(), Instant::now() - Duration::from_secs(1), &none),
            None
        );
        let cancel = AtomicBool::new(true);
        assert_eq!(tree_size(t.path(), far, &cancel), None);

        // Full stats, with a final progress report.
        let mut last = None;
        let s = walk_size(t.path(), None, &none, |s| last = Some(*s)).unwrap();
        assert_eq!((s.files, s.dirs, s.errors), (3, 2, 0)); // a, b, link; d, e
        assert_eq!(last, Some(s));
    }

    #[test]
    fn vanished_entry_is_failed() {
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), b"gone", 0);
        let l = Lister::new().list(t.path(), 0).unwrap();
        std::fs::remove_file(t.path().join("gone")).unwrap();
        assert_eq!(stat_entry(&l, 0).status, MetaStatus::Failed);
    }

    #[test]
    fn dt_unknown_is_resolved_by_metadata() {
        let t = tempfile::tempdir().unwrap();
        touch(t.path(), b"file", 0);
        std::fs::create_dir(t.path().join("dir")).unwrap();
        let fd = Lister::new().list(t.path(), 0).unwrap().dir;
        let l = Listing::from_parts(fd, &[(b"file", Kind::Unknown), (b"dir", Kind::Unknown)]);
        let mut table = MetaTable::new(l.len());
        assert_eq!(table.kind(&l, 1), Kind::Unknown);
        let batch = MetaBatch {
            items: (0..2).map(|i| (i as u32, stat_entry(&l, i))).collect(),
            ..Default::default()
        };
        assert!(table.apply(&l, &batch));
        assert_eq!(table.kind(&l, 0), Kind::File);
        assert_eq!(table.kind(&l, 1), Kind::Dir);
        // Re-applying resolves nothing new.
        assert!(!table.apply(&l, &batch));
    }

    #[test]
    fn fetcher_covers_every_entry_once_and_completes() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..1000 {
            touch(t.path(), format!("f{i}").as_bytes(), i);
        }
        let l = Arc::new(Lister::new().list(t.path(), 42).unwrap());
        let (sink, rx) = channel_sink();
        let _f = MetaFetcher::start(l.clone(), &[], 4, sink);
        let batches = collect(&rx);
        let mut seen = vec![0u32; l.len()];
        for b in &batches {
            assert_eq!(b.generation, 42);
            for &(i, m) in &b.items {
                seen[i as usize] += 1;
                let want: usize = std::str::from_utf8(&l.name(i as usize)[1..])
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(m.size, want as u64);
            }
        }
        assert!(seen.iter().all(|&n| n == 1));
        assert_eq!(batches.iter().filter(|b| b.complete).count(), 1);
    }

    #[test]
    fn priority_entries_come_first() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..2000 {
            touch(t.path(), format!("f{i}").as_bytes(), 0);
        }
        let l = Arc::new(Lister::new().list(t.path(), 0).unwrap());
        let prio: Vec<u32> = (1990..2000).collect();
        let (sink, rx) = channel_sink();
        let _f = MetaFetcher::start(l, &prio, 1, sink);
        let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let got: Vec<u32> = first.items.iter().map(|&(i, _)| i).collect();
        assert_eq!(got, prio, "visible rows are flushed alone and first");
        collect(&rx);
    }

    #[test]
    fn cancel_stops_without_complete() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..3000 {
            touch(t.path(), format!("f{i}").as_bytes(), 0);
        }
        let l = Arc::new(Lister::new().list(t.path(), 0).unwrap());
        let (sink, rx) = channel_sink();
        let f = MetaFetcher::start(l, &[], 1, sink);
        f.cancel();
        drop(f);
        let mut n = 0;
        while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) {
            assert!(!b.complete);
            n += b.items.len();
        }
        assert!(n < 3000);
    }
}
