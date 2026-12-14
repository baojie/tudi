# Directory listing (M2)

Code: `crates/tudi-core/src/listing/`. Plan: `docs/PLAN.md` §5.1.

## Pipeline

1. **Read** (`Lister::list`). `open(O_DIRECTORY)` then `getdents64` through
   `rustix::fs::RawDir` with a reusable 256 KiB buffer (one `Lister` per
   worker thread). No `stat`. `.` and `..` are skipped. Result: a `Listing`
   holding the open directory fd, a name arena (`Vec<u8>`, every name
   NUL-terminated so it can be passed to `*at` syscalls without copying) and
   per entry `(offset, len, kind)`. `kind` comes from `d_type` and may be
   `Unknown`.
2. **Name rank** (`sort::NameRank::new`). Each name gets a byte key
   (`natural::key`) whose bytewise order is the natural order; entries are
   sorted by an 8-byte big-endian key prefix, then the full key, then the
   raw name. The result is a rank per entry and the inverse (indices in name
   order). Parallel (rayon) from 8k entries.
3. **Display order** (`sort::order`). By name: walk the name order (or its
   reverse) and split off directories: O(n). By size or modified time: one
   packed `u128` key per entry, `group | missing | primary | name rank`,
   sorted as integers; the unique name rank identifies the entry afterwards.
4. **Metadata** (`meta::MetaFetcher`). `statx(dirfd, name,
   AT_SYMLINK_NOFOLLOW | AT_STATX_DONT_SYNC, TYPE|MODE|SIZE|MTIME)` on a
   dedicated rayon pool (`tudi-meta-N`, at most 8 threads). Each entry is
   claimed once through an atomic bitset. Workers take entries from the
   priority queue (the visible rows; replaced by `prioritize`) before the
   background sweep, and flush a batch as soon as the priority queue drains,
   otherwise every 256 entries. The last worker to finish sends an empty
   batch with `complete = true`; after `cancel` (or drop) no `complete`
   batch is sent.

## Listing threads and dead mounts

The GUI lists on two threads (`tudi-list-N`, `crates/tudi-gui/src/worker.rs`).
A call on a dead network or FUSE mount (an `sshfs` whose server is gone)
blocks in the kernel for good; it cannot be cancelled and even SIGKILL waits.
So the pool is supervised (`tudi-list-watch`, every 250 ms, ADR-037):

- A job running for 2 s no longer counts as a free thread; a stand-in is
  started, so two free threads always remain (at most 16 threads in all).
  A stand-in retires once the stuck job returns.
- A pane or tree listing on a network/FUSE mount (`mounts::remote_mount_of`,
  read from mountinfo without touching the path) that has run for 5 s is
  answered with a `TimedOut` error, "*mount* is not responding", shown in
  the status bar or on the tree row. Until it returns, new listings on that
  mount fail at once instead of sending more threads into it.
- If the stuck job returns after all, its result still arrives: the pane
  shows it when it is still the current listing (same generation).

The metadata (`tudi-meta-N`) and thumbnail threads are not supervised: on a
mount whose directories list but whose `statx` hangs, sizes and dates stay
blank; the interface stays responsive.

## Natural order

`natural::compare` is the definition; `natural::key` is proven equivalent by
a property test. Rules: one leading `.` ignored; digit runs by numeric value
(any length); ASCII case-insensitive; non-ASCII bytes raw (code-point order
for UTF-8, so CJK sorts after Latin in code-point order; pinyin collation is
M8); ties broken by raw bytes, so the order is total.

Known v0 limit: case folding is ASCII only (`É` and `é` are not folded).

## Generations and staleness

`Listing::generation` is chosen by the caller and copied into every
`MetaBatch`. The GUI drops batches whose generation is not the current one
and cancels the old fetcher (dropping a `MetaFetcher` cancels it).

## DT_UNKNOWN and symlinks

Entries of unknown type sort as non-directories until metadata resolves
them. `MetaTable::apply` returns `true` when a batch resolved an unknown
type; the caller then recomputes the order (directories first may change).
Symlinks are not followed when listing, and their `statx` does not follow
them; they sort as files. For their icon, the metadata worker then follows
each symlink once (`readlinkat`, then `statx` without `AT_SYMLINK_NOFOLLOW`,
`TYPE|MODE`) and records `Meta::link`: `Dir`, `File`, `Executable` or
`Broken`. A link whose target lies on a network or FUSE mount other than
the listed folder's own (checked as text against `/proc/self/mountinfo`,
read once per listing when the first symlink is met) is not followed
(`Unchecked`), so a dead mount cannot block a metadata thread (ADR-042).

## Errors

`Lister::list` returns `ListError { path, source: io::Error }`; callers use
`kind()` (e.g. `PermissionDenied`). An entry whose `statx` fails (vanished,
unreadable) gets `MetaStatus::Failed` and sorts with the pending entries.
