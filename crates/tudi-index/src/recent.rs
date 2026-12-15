//! Recently appeared entries: what the index saw for the first time after
//! it was first built (downloads, copies, moves, extracted archives,
//! generated files), whatever their `mtime` says.
//!
//! The live index records every node that a listing adds
//! ([`Index::apply_listing`]) once [`Arrivals::recording`] is on; a fresh
//! build or a grafted scan of a new root records nothing, so the first scan
//! does not count everything as new. Arrivals are kept for
//! [`KEEP_SECS`], at most [`MAX`] of them, and saved with the snapshot.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::{Index, NONE, flags, pack_mtime};

/// How long arrivals are kept.
pub const KEEP_SECS: i64 = 30 * 24 * 3600;
/// The most arrivals kept (the oldest go first).
pub const MAX: usize = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrival {
    pub node: u32,
    /// When it was first seen (packed like `mtime`).
    pub seen: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arrivals {
    /// Whether new nodes are recorded (only in the live index).
    pub recording: bool,
    /// When recording began (packed; 0: never).
    pub since: u32,
    /// Oldest first.
    pub list: Vec<Arrival>,
}

/// Unix seconds now.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Arrivals {
    /// Start recording (kept across restarts through the snapshot).
    pub fn start(&mut self, now: i64) {
        self.recording = true;
        if self.since == 0 {
            self.since = pack_mtime(now);
        }
    }

    pub(crate) fn record(&mut self, node: u32, seen: u32) {
        self.list.push(Arrival { node, seen });
        if self.list.len() > MAX + MAX / 4 {
            let extra = self.list.len() - MAX;
            self.list.drain(..extra);
        }
    }

    /// Forget arrivals older than [`KEEP_SECS`].
    pub fn prune(&mut self, now: i64) {
        let cutoff = pack_mtime(now - KEEP_SECS);
        let keep_from = self.list.partition_point(|a| a.seen < cutoff);
        self.list.drain(..keep_from);
    }
}

/// One recently appeared file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recent {
    pub node: u32,
    /// Packed time first seen.
    pub seen: u32,
    /// The outermost folder that appeared with it (an extracted or copied
    /// tree), if any.
    pub batch: Option<u32>,
}

/// The most recently appeared files (not folders), newest first. Entries
/// below a hidden folder are left out unless `show_hidden`, and so are
/// entries of `offline_roots`.
pub fn recent(ix: &Index, limit: usize, show_hidden: bool, offline_roots: &[u32]) -> Vec<Recent> {
    let new_dirs: HashSet<u32> = ix
        .arrivals
        .list
        .iter()
        .map(|a| a.node)
        .filter(|&n| {
            let n = &ix.nodes[n as usize];
            n.is_dir() && !n.is_dead()
        })
        .collect();
    let mut out = Vec::new();
    for a in ix.arrivals.list.iter().rev() {
        if out.len() >= limit {
            break;
        }
        let node = &ix.nodes[a.node as usize];
        if node.is_dead() || node.is_dir() {
            continue;
        }
        let mut batch = None;
        let mut hidden = false;
        let mut cur = a.node;
        loop {
            let n = &ix.nodes[cur as usize];
            if n.parent == NONE {
                break;
            }
            if n.flags & flags::HIDDEN != 0 {
                hidden = true;
            }
            if cur != a.node && new_dirs.contains(&cur) {
                batch = Some(cur);
            }
            cur = n.parent;
        }
        if (hidden && !show_hidden) || offline_roots.contains(&cur) {
            continue;
        }
        out.push(Recent {
            node: a.node,
            seen: a.seen,
            batch,
        });
    }
    out
}

impl Index {
    /// Arrivals below `root`, by path (to carry them over a rescan that
    /// replaces the root's nodes).
    pub fn arrivals_below(&self, root: u32) -> Vec<(PathBuf, u32)> {
        self.arrivals
            .list
            .iter()
            .filter(|a| {
                let mut cur = a.node;
                while cur != root && cur != NONE {
                    cur = self.nodes[cur as usize].parent;
                }
                cur == root && !self.nodes[a.node as usize].is_dead()
            })
            .map(|a| (self.path(a.node), a.seen))
            .collect()
    }

    /// Record again arrivals saved by [`Index::arrivals_below`] for the
    /// paths that still exist, keeping the time order.
    pub fn restore_arrivals(&mut self, saved: Vec<(PathBuf, u32)>) {
        let mut found: Vec<Arrival> = saved
            .into_iter()
            .filter_map(|(p, seen)| self.find(&p).map(|node| Arrival { node, seen }))
            .collect();
        found.append(&mut self.arrivals.list);
        found.sort_by_key(|a| a.seen);
        self.arrivals.list = found;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, Kind};
    use std::path::Path;

    fn e(name: &str, kind: Kind) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            kind,
            size: 1,
            mtime: 1_000_000_000, // an old mtime, as cp -p or unzip keep
        }
    }

    fn names(ix: &Index, r: &[Recent]) -> Vec<String> {
        r.iter()
            .map(|r| String::from_utf8_lossy(ix.name(r.node)).into_owned())
            .collect()
    }

    #[test]
    fn first_build_is_not_new_later_arrivals_are() {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/h"), 0);
        let (d, _) = ix.apply_listing(root, &[e("old.txt", Kind::File), e("Downloads", Kind::Dir)]);
        assert!(recent(&ix, 10, false, &[]).is_empty(), "not recording yet");
        ix.arrivals.start(now());
        ix.apply_listing(
            d[0],
            &[
                e("a.pdf", Kind::File),
                e("pkg", Kind::Dir),
                e(".partial", Kind::File),
            ],
        );
        ix.apply_listing(
            root,
            &[
                e("old.txt", Kind::File),
                e("Downloads", Kind::Dir),
                e("b.txt", Kind::File),
            ],
        );
        let pkg = ix.find(Path::new("/h/Downloads/pkg")).unwrap();
        ix.apply_listing(pkg, &[e("lib", Kind::Dir)]);
        let lib = ix.find(Path::new("/h/Downloads/pkg/lib")).unwrap();
        ix.apply_listing(lib, &[e("x.rs", Kind::File)]);
        let r = recent(&ix, 10, false, &[]);
        // Newest first; folders and hidden files are not listed.
        assert_eq!(names(&ix, &r), ["x.rs", "b.txt", "a.pdf"]);
        // x.rs came with the new folder pkg (its outermost new folder).
        assert_eq!(r[0].batch, Some(pkg));
        assert_eq!(r[1].batch, None);
        assert_eq!(names(&ix, &recent(&ix, 10, true, &[])).len(), 4);
        assert_eq!(recent(&ix, 2, false, &[]).len(), 2);
        assert!(recent(&ix, 10, false, &[root]).is_empty(), "offline root");
        // Deleted: gone from the list.
        ix.apply_listing(root, &[e("Downloads", Kind::Dir)]);
        assert_eq!(names(&ix, &recent(&ix, 10, false, &[])), ["x.rs", "a.pdf"]);
    }

    #[test]
    fn compaction_rescan_and_pruning_keep_arrivals_right() {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/h"), 0);
        ix.apply_listing(root, &[e("gone", Kind::Dir)]);
        ix.arrivals.start(now());
        ix.apply_listing(root, &[e("gone", Kind::Dir), e("n.txt", Kind::File)]);
        let gone = ix.find(Path::new("/h/gone")).unwrap();
        let many: Vec<Entry> = (0..20).map(|i| e(&format!("f{i}"), Kind::File)).collect();
        ix.apply_listing(gone, &many);
        ix.apply_listing(root, &[e("n.txt", Kind::File)]);
        assert!(ix.needs_compaction());
        ix.compact();
        assert!(ix.arrivals.recording);
        assert_eq!(names(&ix, &recent(&ix, 10, false, &[])), ["n.txt"]);
        assert_eq!(ix.arrivals.list.len(), 1, "dead arrivals dropped");
        // A rescan replaces the root's nodes; arrivals are carried by path.
        let root = ix.roots[0].1;
        let saved = ix.arrivals_below(root);
        let mut fresh = Index::new();
        let r2 = fresh.add_root(Path::new("/h"), 0);
        fresh.apply_listing(r2, &[e("n.txt", Kind::File)]);
        ix.remove_root(root);
        ix.graft(&fresh);
        ix.restore_arrivals(saved);
        assert_eq!(names(&ix, &recent(&ix, 10, false, &[])), ["n.txt"]);
        // Old arrivals are pruned.
        ix.arrivals.prune(now() + KEEP_SECS + 10);
        assert!(ix.arrivals.list.is_empty());
    }
}
