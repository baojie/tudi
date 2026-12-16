# Decisions

Short ADR-style records: context / decision / consequences. Newest last.

## ADR-001: GTK4 + libadwaita for the GUI

- **Context.** tudi targets GNOME on Wayland first and must work with fcitx5
  and IBus input methods, GIO trash/mounts/open-with, and the system theme.
  The main risk is list performance with 100k+ rows.
- **Decision.** Use GTK4 (≥ 4.14) and libadwaita (≥ 1.5) through the
  `gtk4`/`libadwaita` crates, with our own `gio::ListModel` over a Rust row
  array. Code is compiled against the 4.14 / 1.5 feature level so CI on
  Ubuntu 24.04 builds.
- **Consequences.** Milestone M1 is a decision gate: if neither `ListView`
  nor `ColumnView` meets P1, P5, P6, we stop and choose between GTK tuning
  and a Qt6 fallback before writing real GUI code.

## ADR-002: Optional privileged fanotify helper

- **Context.** inotify cannot watch a whole home directory cheaply; fanotify
  with `FAN_MARK_FILESYSTEM` can, but needs `CAP_SYS_ADMIN`.
- **Decision.** A tiny root helper, `tudi-fanotifyd`, forwards change events
  to user daemons over a socket. It is subscribe-only, filters by peer uid,
  keeps minimal capabilities, has no async runtime, and is packaged
  separately. The user daemon works without it (inotify on frecent
  directories, periodic reconcile, GUI listing hints).
- **Consequences.** Two change paths must be tested. The helper needs a
  documented security review (M7).

## ADR-003: The name "tudi"

- **Context.** Tudi (土地) is the Chinese earth god who knows every inch of
  his local land.
- **Decision.** The project, binary, and crate prefix are `tudi`. App ID:
  `io.github.baojie.tudi`.
- **Consequences.** Short to type for the CLI (`tudi q …`); no clash with
  common Linux packages.

## ADR-004: Maintainer notes live in a git-ignored `private/` directory

- **Context.** The plan originally made `private/` a git submodule. The
  maintainer does not need a separate repository for these notes.
- **Decision.** `private/` is a plain local directory listed in `.gitignore`.
  Nothing from it is ever committed or copied into public files.
- **Consequences.** The notes are not backed up by the repository; the
  maintainer handles that.

## ADR-005: Extra index roots on slow or limited filesystems are in v0.1

- **Context.** The reference machine has a large data disk that is a
  rotational HDD formatted as exFAT. exFAT has no file-handle export (so no
  fanotify FID events), no symlinks, no stable inode numbers, and
  case-insensitive names. Reconciling a large HDD every 10 minutes would
  keep it spinning.
- **Decision.** `[[index.extra_roots]]` with per-root settings (reconcile
  interval, excludes). The daemon detects filesystem type and rotation per
  root, skips fanotify where unsupported, defaults rotational roots to a
  daily reconcile, and treats unmounted roots as offline.
- **Consequences.** M5 gains tasks and acceptance criteria for this; M5 must
  verify whether exFAT updates directory mtime on entry changes before the
  reconcile pass relies on it.

## ADR-006: Frecency store is a `tudi-core` library; writers write directly

- **Context.** Bookmarks/frecency (M4) come before the daemon (M5), and the
  GUI must work without the daemon. The daemon also needs frecency weights
  for ranking.
- **Decision.** The frecency store lives in `tudi-core` on SQLite in WAL
  mode. The GUI and the shell hook write visits directly. The daemon only
  reads, reloading periodically or on a `FrecencyChanged` hint.
- **Consequences.** No `Visit` IPC message; two processes open the same
  database, which WAL handles.

## ADR-007: Allow MPL-2.0 for `nucleo-matcher`

- **Context.** The project is MIT OR Apache-2.0. `nucleo-matcher` is
  MPL-2.0, a file-level copyleft license.
- **Decision.** Allow `MPL-2.0` in `deny.toml`. Use the crate unmodified as a
  dependency; any change to its files would have to be published under
  MPL-2.0.
- **Consequences.** Binary distributions must make the source of MPL files
  available (crates.io already does) and include its license text.

## ADR-008: Pinned toolchain and edition

- **Context.** The plan requires a pinned stable Rust. The reference
  machine's default rustup toolchain is nightly.
- **Decision.** `rust-toolchain.toml` pins `1.94.0` (latest stable at
  bootstrap) with rustfmt and clippy; crates use edition 2024 and
  `rust-version = "1.94"`.
- **Consequences.** Bumping the toolchain is a deliberate commit.

## ADR-009: Benchmark fixtures live on a real disk

- **Context.** `/tmp` is tmpfs on many systems (including the reference
  machine). A 2M-entry tree there costs GBs of RAM and its
  `getdents`/`statx` costs differ from ext4.
- **Decision.** The fixture generator defaults to `~/.cache/tudi-fixtures`.
- **Consequences.** Benchmarks and docs use that path.

## ADR-010: Two-pane layout with a browser-style bookmarks bar

- **Context.** The original plan had a single expandable tree containing
  both folders and files, with bookmarks in a sidebar. The maintainer prefers
  the classic layout.
- **Decision.** Left pane: folder tree, directories only, with Home, File
  System, and mounted volumes as roots. Right pane: the selected folder's
  contents as a flat details list (name/size/modified, sortable); folders are
  entered by double-click/`Enter`, not expanded in place. Bookmarks live in a
  browser-style bar below the header (`Alt+1..9`), with a "Frequent ▾" menu
  at its right end.
- **Consequences.** The tree model (§5.2) only holds directories, so it is
  much smaller; the 100k-row budgets apply to the details list. Both panes
  use our own `ListModel`. P5/P6 numbers are unchanged; their wording now
  names which pane they apply to.

## ADR-011: M1 result — ListView for both panes; P1 not met (pending)

- **Context.** The M1 spike measured GTK4 with 100k rows (see
  `docs/benchmarks.md`). P6 is met with a wide margin by both variants. P5 is
  met by ListView if read as "dropped frames at p99" (0.05 % dropped, work
  time never above 16.7 ms); the raw p99 frame interval is 17.4 ms because of
  vsync jitter. P1 is not met: 370–450 ms by default, ~305 ms in the best
  GL configuration, and even an empty libadwaita window takes 237 ms (GL) or
  157 ms (cairo).
- **Decision.** Use `ListView` for the folder tree and the details list
  (better frame times than `ColumnView`; the details list gets its own header
  row with fixed-width, sortable columns). The P1 outcome and the reading of
  P5 are for the maintainer to decide, per the M1 gate; M1 stays open until
  then.
- **Consequences.** The maintainer's decision on P1 and P5 is ADR-012.

## ADR-012: P1 split into resident-instance open (P1a) and cold start (P1b); P5 measured as work time plus dropped frames

- **Context.** ADR-011: on the reference machine even an empty libadwaita
  window needs 157–237 ms to its first frame, so the original P1 (cold start
  < 150 ms) cannot be met by GTK4 regardless of tudi's own code. The raw p99
  frame interval in P5 is dominated by ±1 ms vsync jitter at 60 Hz, which is
  not a visible stutter. The maintainer decided both questions.
- **Decision.**
  - tudi keeps a resident instance: closing the last window does not exit the
    process; an optional XDG autostart entry starts it hidden at login.
  - P1 becomes two hard budgets: **P1a** opening a window from the resident
    instance < 150 ms, and **P1b** true cold start < 400 ms.
  - P5 is met when frame work time (before-paint → after-paint) is
    ≤ 16.7 ms at p99 and fewer than 1 % of frame intervals exceed 1.5
    refresh periods (25 ms at 60 Hz).
  - Startup tuning is part of M3: symbolic icons for file rows (themed
    colour icons go through glycin, which spawns a `bwrap` sandbox), and
    investigating integrated-GPU rendering on hybrid-GPU machines.
- **Consequences.** The resident process costs memory while no window is
  open; it must trim caches when the last window closes. P1a is measured by
  the spike's `--bench reopen` mode and later by tudi itself.
- **Follow-up (same day).** A desktop re-run was invalid (machine fully loaded
  by unrelated jobs, on battery). The maintainer chose to close M1 on the
  headless numbers and continue; P1a, P1b, P5 and P6 are confirmed on the
  desktop as part of M3 acceptance, which already measures them.

## ADR-013: Typo-tolerant fallback and full pinyin in memory search

- **Context.** The maintainer wants to find files despite typos and by full
  pinyin, not only by subsequence and pinyin initials. `nucleo-matcher` is a
  subsequence matcher, so transpositions and wrong letters find nothing.
- **Decision.** Full pinyin (already stored at index time) becomes an M6
  acceptance query. A typo fallback (Damerau-Levenshtein ≤ 1 or 2 by token
  length) runs only when a token has fewer than K strict matches, over a
  deduplicated name-word vocabulary with a deletion-neighbourhood index. Typo
  hits rank below strict hits. Content search stays out of v0.1.
- **Consequences.** The vocabulary index adds daemon memory that counts
  against P8, and the fallback counts against P7; both are measured in M6.
  The golden set gets typo and full-pinyin cases.

## ADR-014: Launchers — a special collection that runs scripts and apps

- **Context.** The maintainer wants a special favourites collection where a
  double-click starts any script or application.
- **Decision.** A "Launchers" root in the folder tree (plus a bookmarks-bar
  button) shows the collection in the details list; activating an item runs
  it. `.desktop` files launch via GIO; executables run in their own
  directory. Each item has a run mode: terminal (default for scripts, via a
  `commands.terminal_exec` template that keeps the window open) or
  background (log file plus an exit-code toast). Files dropped onto an item
  become its arguments; fixed arguments and working directory are optional
  per item. Stored in `launchers.toml`. Scheduled in M4 with bookmarks.
- **Consequences.** tudi starts arbitrary programs, but only on an explicit
  double-click, `Enter` or drop on an item the user added themselves; normal
  folders keep "open with default app" for executables. Spawning and
  `.desktop` parsing happen off the main thread.

## ADR-015: `tudi` is a GIO-only launcher; the GUI is `tudi-gui`

- **Context.** A second `tudi PATH` (P2, < 50 ms) took 45–53 ms in release
  builds although it only forwards its command line: linking GTK 4.22 pulls
  in `libgstgl` → `libGL` → the NVIDIA GLX driver, which initializes at load
  time (about 5,800 syscalls) even when nothing is drawn.
- **Decision.** Two binaries in `tudi-gui`: `tudi`, linking only GLib/GIO,
  registers the application id; if an instance is running it forwards the
  command line (GApplication remote protocol), otherwise it execs
  `tudi-gui` next to it with the same arguments. Both declare the same
  options. `cargo run -p tudi-gui` runs the GUI directly.
- **Consequences.** P2 drops to 10–11 ms. A cold start pays one extra
  `exec` of a small binary (~2 ms). The CLI (`tudi q`, M6) goes into the
  launcher, which keeps it free of GTK as §5.8 requires.

## ADR-016: Folder history counts deliberate opens and supports exclusions

- **Context.** The maintainer wants the number of times each folder was
  opened by hand recorded, the most used folders first in the history, and
  some folders never to appear there.
- **Decision.** Keep the zoxide-style frecency ranking (count weighted by
  recency, ADR-006) and also store and show the raw open count and last
  visit. Only deliberate entries count (list activation, tree choice,
  bookmark, path bar, search result, `tudi PATH`); restores, back/forward,
  going up, live reloads and keyboard pass-overs in the tree (< 1 s) do
  not. Exclusions come from the context menu (one folder, or with its
  subfolders) and from glob rules in `[history] exclude`; an excluded folder
  is not recorded, and its existing records are deleted.
- **Consequences.** The store has an exclusion table next to the visits.
  Database access runs on a dedicated thread in the GUI. A "Frequent" root
  in the tree shows the history.

## ADR-017: Publish 0.1.0 as an early preview; M9 becomes the next minor

- **Context.** The maintainer asked to publish the project on GitHub and
  release 0.1.0 now, while PLAN called the M9 release "v0.1".
- **Decision.** 0.1.0 is the first public preview (M0–M2 done, M3 features
  done, its acceptance open). The M9 release keeps its scope and takes the
  next minor version. Releases are built by `.github/workflows/release.yml`
  on Ubuntu 24.04 when a `v*` tag matching the workspace version is pushed:
  a `.deb` (cargo-deb, dependencies from `dpkg-shlibdeps`) and a `tar.gz`
  in prefix layout, with SHA-256 sums. The Debian Maintainer field is built
  from the repository owner's GitHub noreply address in CI, so it is not in
  the repository files.
- **Consequences.** Packages are only built in CI (local builds embed local
  paths). The English UI is the default; translations follow the system
  locale only with `[ui] language = "system"`.
- **Follow-up (0.1.1).** Releases before M9 are patch versions (0.1.x),
  even when they add features; the next minor stays reserved for the M9
  release.

### ADR-014 follow-up: launchers live on the bookmarks bar

After the "Frequent" tree root was replaced by the bookmarks bar (ADR-016),
the maintainer chose to show launchers on the bar too, right after the
folder bookmarks, instead of a tree root with a list. `Ctrl+D` on a selected
script, executable or `.desktop` file adds a launcher; on a folder (or with
nothing selected) it adds a bookmark. Non-executable `.sh` / `.py` files run
through `sh` / `python3`; `.desktop` files through `gio launch`.

## ADR-019: Query syntax: forgiving parser, jiff, scope over the protocol

- **Context.** M8 adds filters (extension, kind, dates, size), scoped
  search and shell integration. `chrono` is flagged unmaintained by
  RustSec (RUSTSEC-2026-0543), so `cargo deny` rejects it.
- **Decision.**
  - The parser (`tudi-index::query`) never fails: unreadable filters are
    dropped and reported as structured `Hint`s. The daemon returns them in
    English (`Results.hints`, for `tudi q`); the GUI parses the text itself
    to show translated hints immediately. Calendar math uses `jiff`
    (local time zone, DST-aware).
  - `.xxx` is both an extension filter and a dotfile-name prefix, so
    `.pdf` and `.bashrc` both do what one expects. `size…` is a filter only
    when followed by `:`, `<`, `>` or `=`.
  - Scoped search sends the folder path in `Request::Query.scope`
    (resolved by the daemon) instead of encoding it in the text, so paths
    need no quoting; a folder outside the index is an error.
  - `tudi init` prints shell code; the `cd` hook is opt-in (`--hook`) and
    does not count the folder a shell starts in, matching ADR-016's
    "deliberate opens only". `tudi visit` records with the same exclusions.
  - Pinyin collation is opt-in (`[browse] pinyin_sort`) and implemented as
    a transliteration before the natural sort key.
- **Consequences.** The GUI binary links `tudi-index` (parser only; the
  launcher does not). Adding `scope` changed the wire format: a running
  daemon from an older build must be restarted (the install script does).

## ADR-018: Matcher in `tudi-index`; daemon memory and priority

- **Context.** PLAN placed the matcher in `tudi-core::matcher`, but the
  token-mask propagation works directly on the index's node arrays.
  Measurements showed the daemon at 200–370 MB RSS although the live data
  is about 130 MB: temporary memory of builds on rayon threads stays in
  glibc's per-thread arenas.
- **Decision.** The matcher lives in `tudi-index` (`tudi-core` stays free of
  index types). Pinyin alternates and the typo vocabulary use arenas
  instead of per-entry `String`s. The daemon calls `malloc_trim(0)` (a thin
  `unsafe` wrapper) after builds and reconciles, streams snapshots instead
  of encoding them in memory, and lowers its own CPU and I/O priority.
  `tudi q` / `tudi index` live in the GIO-only launcher (ADR-015) and
  start the daemon on demand, like the GUI's search; the systemd user unit
  is optional.
- **Consequences.** P8 is met (≈ 140 MB with 1.83M entries) with a
  transient peak during the vocabulary build. The daemon depends on glibc
  for `malloc_trim` (Linux-only project).

## ADR-020: `Ctrl+F` finds in the shown folder; `Enter` filters

- **Context.** Type-ahead only matches name prefixes and resets after a
  second; the memory search (`Ctrl+P`) leaves the folder. Users wanted to
  find a row in the current list by any part of its name.
- **Decision.** `Ctrl+F` shows a find field above the list. Typing jumps to
  the first row containing the text (case-insensitive substring); `Enter`
  filters the list to the matches rather than going to the next match
  (`Down`/`F3` do that). The jump scans on the main loop in chunks, sharing
  type-ahead's scan; the filter is applied on the listing workers as part
  of the order (`Job::Sort`), never by iterating the `GListModel`.
- **Consequences.** A filtered listing is an ordinary order, so live
  reloads, sorting and selection keep working; one extra lowercase pass per
  sort while a filter is set. The filter is per folder and is dropped on
  navigation.

## ADR-021: Forward the activation token through the environment

- **Context.** Launching from the dock while the resident instance runs
  (ADR-012) went through the GIO-only launcher, whose forwarded command
  line carried only `cwd` and options. The primary never got the shell's
  activation token, so the shell kept its "starting" spinner until a
  timeout. gio-rs cannot override `add_platform_data`.
- **Decision.** The launcher sets `SEND_ENVIRONMENT`; the primary takes
  `XDG_ACTIVATION_TOKEN` / `DESKTOP_STARTUP_ID` from a remote command
  line's environment and passes it to `GtkWindow::set_startup_id` before
  `present()`. No `unsafe` class-struct patching.
- **Consequences.** Each forwarded launch sends the launcher's environment
  (a few KB over D-Bus, local only).

## ADR-022: Drop in before M9: move on the same filesystem, else copy

- **Context.** PLAN put drop-in (copy/move) in M9; the maintainer asked for
  it now, with "copy across disks, move on the same disk".
- **Decision.** Implement drop-in now on list rows, list empty space and
  tree rows. The default per item is move within the destination's
  filesystem and copy across filesystems (like Nautilus and Finder);
  `Ctrl` forces copy, `Shift` forces move. The filesystem test (`st_dev`)
  runs on the transfer thread with the copy itself. Paste and drop share
  one transfer path. No progress dialog yet (the status bar names the
  task); conflicts still get `name (2)` names.
- **Consequences.** Dragging within tudi moves files by default, which is
  what most users expect on one disk. Large cross-disk copies show only the
  status-bar spinner until the M9 progress UI.

## ADR-023: The bookmarks bar is ordered by open count

- **Context.** The maintainer wants the bar's buttons in the order of how
  often each folder was opened, not a hand-arranged order.
- **Decision.** Bookmarks are shown by their open count in the folder
  history (most first; ties, including never-opened bookmarks, keep the
  saved order), and the frequent folders after the separator are the same
  frecency top list as before, shown by open count. `Alt+1..9` follow the
  shown order. Moving bookmarks left/right and drag-to-reorder are removed.
  The history thread sends every folder's count with each snapshot.
- **Consequences.** The order changes as folders are used, so `Alt+N` is
  not a fixed binding. `bookmarks.toml` keeps its order, used only for
  ties.
- **Follow-up.** The maintainer also wants to drag bookmarks into an
  order. Dragging one fixes the shown order as the saved order and sets
  `manual_order = true` in `bookmarks.toml`: from then on bookmarks are
  shown in that order (new ones at the end) and open counts no longer move
  them; "Sort by Open Count" in a bookmark's menu goes back. The bar's drag
  source runs in the capture phase, before the button's click gesture.

## ADR-024: UI language: English, the system's, or a chosen translation

- **Context.** Besides Simplified Chinese, the maintainer wants common
  languages selectable in the settings: Traditional Chinese, Japanese,
  Korean, German, French, Spanish, Portuguese, Italian, Russian.
- **Decision.** `[ui] language` takes `"en"`, `"system"` or a catalog
  name (`config::LANGUAGES`, stored as a plain string, so existing configs
  stay valid). For a chosen language, `i18n::init` sets `LANGUAGE` at the
  start of `main` (before any thread; the one `set_var`) and binds the
  catalogs as for `"system"`; gettext consults `LANGUAGE` before the
  locale, so GTK's own strings follow too. The settings list shows each
  language by its own name, untranslated. The new catalogs were
  machine-translated from `tudi.pot` with `zh_CN.po` as context and are
  checked by `msgfmt -c` and a placeholder-count check.
- **Consequences.** A chosen language needs a non-`C` locale (gettext
  ignores `LANGUAGE` under `LANG=C`), which every desktop session has. The
  translations need review by native speakers; new strings must be added
  to every catalog (`msgmerge`), untranslated ones show in English.

## ADR-025: Tabs in the file list, two can be shown side by side

- **Context.** The maintainer wants browser-like tabs in the list (named
  after the folder, a "+" after the last tab) and tabs that can be tiled.
- **Decision.** A `Tab` struct owns everything that belonged to the one
  list (model, view, history, find bar, folder size, watch key); the
  window keeps the tree, path bar, status bar, worker and watcher and
  follows the active tab. Existing list code reaches its tab through
  `Browser::tab()`, which is the active tab unless `with_tab` set the tab
  of the reply or event being handled; generations are unique per window
  so replies are routed by them. The strip is our own widgets (not
  `AdwTabBar`, whose "+" sits at the far end). Side by side is two sides
  in a `GtkPaned`, each with its own strip and tabs (like an editor's
  split groups), not a pair of tabs under one strip: the maintainer
  wanted the tabs to follow the split, and a pair under one strip widened
  the window with wide columns. Tabs
  are restored in the first window; inactive ones are listed when first
  shown, so startup lists one folder as before.
- **Consequences.** Every tab keeps its listing in memory and a live watch
  on its folder (within the window's 512 watches). Window-level settings
  (hidden files, column widths) apply to all tabs. Status-bar tasks of a
  background tab are not shown.

## ADR-026: Thumbnail view, thumbnails decoded off the main thread

- **Context.** The maintainer wants to browse folders with images as
  thumbnails.
- **Decision.** A per-tab `GtkGridView` over the same `PaneModel` and
  selection as the list (GridView is a recycling view like ListView; the
  model stays ours, AGENTS.md rule 3). It is offered when the folder has
  image files by extension (`icons::category`, counted on the listing
  worker). Thumbnails are loaded only for bound cells, on two loader
  threads (freedesktop cache first, else gdk-pixbuf at 256 px); the main
  thread only builds textures. Reading file contents here is the purpose
  of the view, not part of listing (rule 5 is about listing).
- **Consequences.** tudi does not write the freedesktop cache, so folders
  never opened by another file manager are decoded each session (once per
  window, then cached in memory). Formats gdk-pixbuf cannot load (e.g.
  HEIC without its loader, RAW) show their icon.

## ADR-027: An optional preview pane

- **Context.** The maintainer wants an optional pane that previews files
  and images.
- **Decision.** One pane per window, right of the list area (both sides
  of a split), following the active tab's selection. Images go through
  gdk-pixbuf at up to 1600 px, text through a 64 KB read, both on a
  short-lived thread per selection; other types show details only (no
  external thumbnailers or document renderers). Hidden by default.
- **Consequences.** Moving through a list with the pane open starts a read
  per selected file; only the newest result is shown. PDF, video and
  office documents show no content preview.

## ADR-028: fanotify helper reports changed folders, checks access itself

- **Context.** M7 needs a root helper that forwards fanotify events to
  user daemons without leaking names (PLAN §5.6). The plan suggested
  checking access with the client's credentials and marking the
  filesystems of the configured roots.
- **Decision.**
  - Messages name changed *folders*, not entries; the client re-lists them.
    Events are deduplicated per folder over a 200 ms window.
  - A folder is sent only if the client can list every folder from one of
    its roots down to it (and search above the root). Permissions are
    evaluated in the helper from `lstat` and POSIX ACLs, not by switching
    to the client's credentials, so the helper keeps only
    `CAP_DAC_READ_SEARCH` (no `CAP_SETUID` / `CAP_SETGID`) and runs as
    `nobody` after setup.
  - Every mounted filesystem of a supported type is marked once at
    startup; `CAP_SYS_ADMIN` is dropped right after. Clients never cause
    marks; they learn which filesystems are covered from the fsids in
    `Covered`.
  - Hand-written frame protocol, `libc` only; logs go to stderr (journald)
    instead of `tracing`, to keep the root binary's dependencies minimal.
- **Consequences.** LSM policies (SELinux, AppArmor) are not evaluated: a
  client may hear about a folder an LSM hides, never one that file
  permissions hide. Filesystems mounted after the helper started are not
  covered until it restarts (their roots keep the fallback). Marking all
  filesystems means the helper also wakes for changes outside any user's
  roots (e.g. `/var`); those are resolved and dropped.

## ADR-029: Live roots reconciled hourly; search data refreshed off the updater

- **Context.** With the helper, a root's changes arrive within a second;
  the 10-minute reconcile and inotify on frequent folders become
  redundant work. Measuring P10 also showed that the once-a-minute search
  data refresh (≈ 1.2 s on the updater thread, peaking at ≈ 4× the
  daemon's RSS while rebuilding the typo vocabulary) delays events and,
  now that the home folder produces changes every minute, runs every
  minute.
- **Decision.**
  - A root covered by the helper ("live") is reconciled at most hourly as
    a safety net, and inotify events inside it are ignored. Overflow, or a
    connection made after the root's startup pass began, reconciles at
    once. On disconnect live roots return to their interval and inotify.
  - Change batches are re-listed with no lock held and applied under the
    write lock (`scan::apply_dir`), which also excludes new folders such
    as `node_modules` instead of indexing their contents (a bug the
    listing-hint and inotify paths had before).
  - The refresh after small changes runs on a `refresher` thread, under a
    read lock, without copying the index. It keeps the previous typo
    vocabulary (shared `Arc`) and builds a small one for the nodes added
    since, as long as node ids are unchanged (`Index::generation`, bumped
    by compaction); the typo fallback skips deleted nodes. Reconciles use
    the same reuse.
  - `mallopt(M_MMAP_THRESHOLD, 1 MiB)` at daemon start, so large
    temporary buffers are returned to the system when freed.
- **Consequences.** A refresh takes ≈ 0.2 s and peaks at ≈ 1.5× RSS; the
  updater waits at most that long for its write lock. The extra
  vocabulary grows with the nodes added since the last compaction (when
  tombstones exceed 20 %), and so does its rebuild each minute. If the
  helper missed events without an overflow, results could stay stale for
  up to an hour; the kernel reports queue overflows, so this needs a
  helper bug.

## ADR-030: Markdown rendered in the preview pane with text tags

- **Context.** The maintainer wants Markdown files rendered, not shown as
  source, in the preview pane.
- **Decision.** `pulldown-cmark` (MIT, no default features) parses the
  first 64 KB on the loader thread into runs of text with style names
  (`markdown.rs`, unit-tested without GTK); the pane inserts them into its
  `GtkTextView` with `GtkTextTag`s: headings, bold, italic,
  strikethrough, inline and block code, links, quotes, nested lists,
  task boxes, rules, tables as `│`-separated rows. No WebKit or HTML.
- **Consequences.** Raw HTML is dropped, images show their alt text, links
  are styled but not clickable, table columns are not aligned. A file cut
  at 64 KB may end mid-construct (rendered as far as it parses).

## ADR-031: Syntax highlighting in the preview pane with syntect

- **Context.** The maintainer wants code highlighted in the preview pane:
  code files and fenced code blocks in Markdown. GtkSourceView highlights
  one language per buffer (Markdown with code blocks needs several) and
  its development files are not a build dependency so far.
- **Decision.** `syntect` (MIT) with its bundled Sublime grammars and
  themes and the pure-Rust `fancy-regex` engine (no oniguruma), on the
  loader thread, into the same text runs as Markdown plus a colour per
  run; the pane creates colour tags on demand. Grammar by code block info
  string, else file extension or name, else first line (shebang). Themes:
  `InspiredGitHub` (light), `base16-ocean.dark` (dark), picked from the
  style manager when the file is loaded; colours equal to the theme's
  default foreground are left unset. Lines beyond 4,000 or longer than
  2,000 bytes stay plain.
- **Consequences.** The release binary grows by ≈ 1.4 MB (10.9 → 12.2 MB,
  with pulldown-cmark). syntect pulls in
  bincode 1.x, flagged unmaintained (RUSTSEC-2025-0141); ignored in
  `deny.toml` because it only decodes syntect's embedded dumps. Highlighting
  64 KB takes ≈ 0.25 s on the loader thread (34 KB of Rust: 129 ms,
  release). A theme switch applies on the next selection.

## ADR-032: Video frames in the preview pane through a GStreamer appsink

- **Context.** The maintainer wants the preview pane to show a video's
  first frame. GTK's own `GtkMediaFile` (GStreamer inside GTK, no new
  dependency) was tried first: in the headless test session it sometimes
  never prepared and once showed a solid green frame (its sink goes
  through GL), so its result could not be verified.
- **Decision.** gstreamer-rs (MIT/Apache-2.0, same glib as gtk-rs): on the
  pane's loader thread, a `playbin` with video only, an `appsink` behind
  `videoconvert ! videoscale` asking for RGB with square pixels, set to
  PAUSED; the prerolled sample is copied into a pixbuf (scaled to 1600 px)
  and shown like an image. Timeout 10 s; a missing decoder or a broken
  file leaves the icon.
- **Consequences.** Building needs the GStreamer development files
  (`scripts/install-deps.sh`); the `.deb` recommends the good/bad/libav
  plugin sets. 0.2–0.4 s per real video (release; the first one includes
  GStreamer's start-up). The first frame is often black (fade-in); no
  seeking past it. Rotation metadata of phone videos is not applied.

## ADR-033: Every mounted disk is a tree root, read from mountinfo

- **Context.** Volumes came only from `gio::VolumeMonitor`, which hides
  mounts it judges to be "system" ones: every fstab mount outside `/media`
  and `/run/media` (a second disk at `/data`, an exFAT disk at `/extra`, an
  NTFS partition at `/data/quip`). The maintainer wants every mounted disk
  shown as a volume in the tree.
- **Decision.** Keep the GIO monitor (it names removable media and adds
  gvfs mounts) and also read `/proc/self/mountinfo` on a `mounts` thread
  that blocks in `poll` (`POLLPRI`) until the table changes and sends the
  list of disks to the main loop (`tudi_core::mounts`). A disk is a mount
  of a disk filesystem type (ext4, xfs, btrfs, vfat, exfat, ntfs3,
  fuseblk, iso9660, …) that is not plumbing: not `/`, not under `/boot`,
  `/snap`, `/var`, `/usr`, `/tmp`, or `/run` except `/run/media`. Bind
  mounts of a folder are skipped (btrfs subvolumes are kept), and a
  filesystem mounted twice is listed once. The label is the mount point's
  last component. Roots are deduplicated by path with the GIO ones.
- **Consequences.** fstab disks appear and disappear live without GIO.
  Network filesystems (nfs, cifs, sshfs) are not disks and still appear
  only if GIO shows them. A btrfs `/home` subvolume shows as `home` next
  to Home.

## ADR-034: Remote buckets as a paginated view, not a mount

- **Context.** The maintainer wants to look inside the company's Alibaba
  Cloud OSS and AWS S3 buckets from tudi. Mounting them (rclone/ossfs) was
  tried first and rejected: a FUSE mount can hang the whole desktop when
  the network stalls (the maintainer had this with Google Drive), and a
  bucket can hold tens of millions of objects, so listing one whole is
  neither fast nor cheap. tudi has no plugin API, and its listing model is built on an open
  directory fd (`statx`, `getdents64`), so a remote source cannot reuse it.
- **Decision.** A self-contained view in `tudi-gui` (`remote.rs`), opened
  from the header bar or with `tudi --remote`: one row per bucket (grouped
  by account), and inside a bucket the first `PAGE` (200) entries of one
  prefix via ListObjectsV2 with `delimiter=/`; “Load more” follows the
  continuation token. Nothing is mounted, indexed or watched. Alibaba OSS
  goes through `ossutil api`, AWS through `aws s3api`; credentials stay in
  those CLIs' own configuration (Aliyun profiles, AWS profile chain) and
  never enter tudi's config. A file activation downloads it to
  `~/.cache/tudi/remote/` and opens it with the default application;
  nothing larger than 100 MB is downloaded without confirmation. Accounts
  come from `~/.config/tudi/remote.toml`, or are detected from the CLIs
  when the file is absent. All subprocess and network work runs on helper
  threads; results are applied on the main thread with a generation
  counter that drops stale pages.
- **Consequences.** This is the first and only network feature in tudi: an
  explicit, user-opened view through external CLIs, never a background
  connection, and local browsing stays fully local. `ossutil` and `aws`
  must be installed (a missing binary is reported in the view). No
  uploads, deletes, previews or recursive listing; each page costs one
  API call, and downloads cost egress. Bucket rows are flat (account,
  region and storage class in the detail column), so two accounts with
  the same bucket name stay distinguishable.

## ADR-035: Remote buckets live in the sidebar tree and the details list

- **Context.** ADR-034 shipped the remote view as its own window, one row
  per bucket. The maintainer asked for the buckets in the left tree and
  their contents in the right list, grouped by cloud provider, with
  Backblaze B2 and Google Drive as well; remote loading must stay lazy and
  a dead network must not affect local browsing.
- **Decision.** A self-contained section (`remote.rs`) inside the main
  window: the sidebar becomes a vertical split, a remote tree above the
  local tree, and the right side a `GtkStack` between the local tabs and
  the remote pane. The tree is provider → account → bucket → common
  prefix. Expanding a provider shows its accounts (no I/O); expanding an
  account lists its buckets; expanding a bucket or prefix lists that
  level's first page of prefixes (`PAGE` = 200). Selecting a bucket or
  prefix fills the pane; the pane keeps its own level stack for folders
  and a “Load more” button. OSS/S3 keep server-side `ListObjectsV2`
  paging; B2, Drive and FTP (an rclone FTP remote on the LAN, currently
  the remote disk) go through `rclone lsjson --max-depth 1`, paged in
  memory. Every request runs on a helper thread; the reply carries the
  node id, a per-expansion request number and a pane serial, so stale
  results are dropped. A failure marks only that node (warning icon,
  tooltip) or the pane's status line; the local tree, tabs and search
  never wait for the network.
- **Consequences.** The sidebar is always split; the remote section costs
  vertical room even when unused (drag the divider). rclone providers
  fetch a whole folder per page, so a folder with very many entries is
  slower and uses more memory than OSS/S3 (which page server-side). No
  upload, delete or rename; downloads go to the cache and open. Bucket
  identity in the cache includes provider and account, so equal bucket
  names do not collide. `remote.toml` accounts now carry `kind` and
  either `profile` (oss/aws) or `remote` (rclone).

## ADR-036: Remote listings are cached for five minutes; F5 refetches

- **Context.** Expanding an account or bucket, and selecting a bucket or
  prefix, each cost one provider round trip; going back and forth repeated
  the same calls. The maintainer asked for a short-lived directory cache
  and an explicit forced refresh.
- **Decision.** Cache account bucket lists and listing pages (keyed by
  provider, account, bucket, prefix and continuation token) for five
  minutes in memory, at most 128 pages (the oldest is evicted first).
  Failures are not cached, so a retry always goes out. F5 while the remote
  pane is shown, or the pane's Reload button, clears every cached listing,
  re-lists the selected expanded tree node and reloads the pane's current
  level.
- **Consequences.** Re-visiting a bucket or folder within five minutes is
  instant and costs no API calls; changes made elsewhere can be up to five
  minutes stale until F5. The cache is per window and dies with it; it
  holds names, sizes and dates, not file contents. Bucket totals
  (`GetBucketStat`) are cached for the window's lifetime, not by this TTL.

## ADR-037: Nothing that can wait on a dead mount runs on the main thread; a watchdog reports stalls

- **Context.** tudi froze on the maintainer's desktop (2026-12-09) while
  an `sshfs` mount (`~/mnt/remote-disk`) was dead: every call on it
  blocks in the kernel forever. Two paths turned that into a frozen
  window. (1) `Browser::watch_volumes` called `gio::VolumeMonitor::get()`
  on the main thread; that makes synchronous D-Bus calls to the gvfs
  volume monitors, and `gvfs-udisks2-volume-monitor` was itself stuck on
  the dead mount (state D, `fuse_get_req`), so each call waited for the
  25 s D-Bus timeout, at every new window after the last one closed.
  (2) Opening the dead mount (or a folder below it) twice put both
  listing threads into the kernel for good; every later listing, local
  ones included, queued behind them and the list showed "Reading folder…"
  forever. Neither left anything in the journal.
- **Decision.** The GIO volume monitor is created and used only on a
  `tudi-volumes` thread with its own main context, once per process;
  windows subscribe to its add/remove events. The listing pool is
  supervised: a job over 2 s is counted out and replaced by a stand-in
  thread (at most 16 threads); a listing on a network/FUSE mount over 5 s
  is reported as "not responding", and later listings on that mount fail
  at once until the stuck one returns. A hang watchdog (`watchdog.rs`)
  checks a 200 ms main-loop heartbeat from a plain thread; after 3 s of
  silence (`TUDI_HANG_SECS`) it writes
  `$XDG_STATE_HOME/tudi/hang-*.log` with every thread's state, wait channel
  and system call from `/proc/self/task`, then all stacks from `gdb` (the
  process names the gdb child as its ptracer with `PR_SET_PTRACER`, since
  Yama `ptrace_scope=1` only lets ancestors attach). `scripts/hang-check.sh`
  reproduces the dead mount without root (`sshfs -o delay_connect` with an
  ssh command that never connects) in a headless session and fails if the
  main loop stalls for 1 s.
- **Consequences.** A dead mount costs at most one stuck thread per
  attempt within 5 s and an error message, never the window. Threads stuck
  in the kernel cannot be reclaimed until the mount answers or is
  unmounted (`fusermount3 -uz`, or killing its `sshfs`). Metadata and
  thumbnail threads are not supervised. The watchdog thread wakes every
  0.75 s; `gdb` must be installed for stacks, otherwise the report has the
  `/proc` part only.

## ADR-038: The window asks for frames only when it has something to draw; the watchdog also catches a frozen window whose main loop turns

- **Context.** tudi "froze" again on the maintainer's desktop
  (2026-12-12 16:06, process up 1 day 18 h, three windows opened over
  that time). Unlike ADR-037 nothing was blocked: every thread slept, the
  main thread in `poll` of the top-level main loop, CPU 0.1 %, the
  network mount answered, and the watchdog wrote nothing because the main
  loop kept turning. The screen had been unlocked at 16:00:25 (the
  journal shows the fingerprint prompt and the shell restarting its
  desktop-icons process). Findings:
  (1) The same picture was reproduced in a private headless gnome-shell,
  intermittently (four runs in a row, then none in eleven), with the 0.2.0
  build as well: the window mapped and not suspended, the new folder
  listed (the title already showed it), the main loop idle in `poll`, and
  exactly one frame ever painted (frame counter 0): GTK's frame clock
  waited for a frame callback from the compositor that never came, so
  nothing was drawn again. On the desktop, Chromium logs "The server has
  buggy presentation feedback" hundreds of times a day (journal from
  2026-12-04 on); mutter 50.1-0ubuntu2.5, the NVIDIA 595.112 driver and
  Mesa 26.2 were installed on 2026-12-06. The missing frame callbacks are
  the compositor's; tudi cannot make it send them.
  (2) Every tab added a tick callback to its list view that never
  returned `Break` (it forwarded rows bound in the frame to the metadata
  fetcher). A tick callback keeps the frame clock running, so every
  window asked the compositor for a frame at the refresh rate forever:
  64 main-thread wake-ups a second while idle (measured on the desktop),
  and an idle window that was always exposed to a lost frame callback.
  A frozen window at 0.1 % CPU, below that idle cost, is a frame clock
  that stopped ticking. The `TUDI_BENCH=open` scenario relied on these
  endless frames to see the list settle.
  (3) The watchdog only measured the main loop, so a window that stops
  painting while the loop turns was invisible to it, and the in-process
  `gdb` stacks (which work under Yama) were never taken.
- **Decision.** No tick callback runs while the list is still: the first
  row bind that queues an entry with unread details schedules one idle
  (after the frame) that forwards the queue (`pane::WantedQueue`,
  `Browser::schedule_prioritize`, now per tab). The watchdog gains a
  second detector: every key press, button press, touch or scroll on a
  browser window asks its frame clock for a paint (no redraw when nothing
  changed) and marks the time; a painted frame (`after-paint`), an
  unmapped window or a `SUSPENDED` toplevel clears it; input not followed
  by a frame within the limit writes a `hang-*.log` ("no frame painted
  … after input"). Reports now also hold the windows' state, asked from
  the main loop with a 2 s limit (`diag.rs`): each toplevel's visibility,
  activity, toplevel state, size, scale and frame counter; per browser
  window the frames painted, last paint and last input, open dialog,
  tabs with folder and generation, running tasks, the listing pool's
  queues and busy jobs, and the last 24 surface events (realized, mapped,
  toplevel state changes with times). `kill -USR1 <tudi-gui pid>` writes
  the same report on demand as `dump-*.log`: the handler only sets a flag
  that the watchdog thread polls every 250 ms.
- **Consequences.** An idle window costs no frames; the 60 Hz wake-ups
  are gone. If the compositor still stops sending frame callbacks, the
  next click writes a report with the surface history and stacks instead
  of leaving nothing, and the maintainer (or the CEO agent) can take a
  dump while the window is frozen without killing it. Detection needs
  input: a window frozen while nobody touches it is not reported, and
  input that never reaches tudi (a compositor grab) is visible only in a
  dump ("last input … ago"). Each input event asks for one frame, which
  costs nothing when nothing changed. `TUDI_HANG_SECS=0` turns both
  detectors off; the `SIGUSR1` dump stays.

## ADR-039: Draw with GTK's OpenGL renderer (`ngl`) by default, not Vulkan

- **Context.** tudi on the second machine (AMD Radeon iGPU driving
  the display through Mesa's radv, plus an NVIDIA GPU; GTK 4.22.4, Mesa
  26.0.8) froze on 2026-12-12 after two days up. `gdb` showed the main
  thread blocked in `gsk_renderer_render` → `libvulkan_radeon` →
  `drmSyncobjTimelineWait`: GTK's Vulkan renderer, GTK 4.22's default,
  waited for a GPU timeline semaphore that never signalled. It was a
  build from 2026-11-19, older than the watchdog (ADR-037), so nothing
  was reported. A restart with `GSK_RENDERER=ngl` was the workaround. The
  freeze on puti the same day (ADR-038) looked different, with the main
  thread idle in `poll`, but it also ran the Vulkan renderer (on NVIDIA),
  and its stall was GTK waiting on frame presentation.
- **Decision.** At the start of `main`, before any thread exists, tudi
  sets `GSK_RENDERER=ngl` unless the user set the variable
  (`renderer.rs`); GTK reads it when each window is realized. Programs
  tudi starts (external commands, launchers, default applications through
  GIO) get the environment without tudi's choice, so other GTK apps keep
  their own default. Dumps and hang reports name the renderer of each
  window.
- **Consequences.** In the headless session ngl starts faster (startup
  459–682 ms vs 599–837 ms) and opens folders about the same or a little
  slower (10k entries: median 76–82 ms vs 66–70 ms; 100k: 136–146 ms vs
  122–136 ms; noisy, load 1.4). A user can still pick any renderer with
  `GSK_RENDERER`. If the GL driver path hangs instead, the watchdog now
  reports it with stacks (main loop silent). Whether this also prevents
  the puti freeze is not known; ADR-038's frame-stall reports will tell.

## ADR-040: The remote buckets section folds to its heading by default; the sidebar divider is remembered

- **Context.** ADR-035 split the sidebar into the local tree and the
  remote buckets with a draggable divider, but the divider was placed
  220 px above the bottom on every start, and the remote section took that
  room even for users who never open a bucket. The maintainer asked
  (2026-12-12) for the divider between local files and remote buckets to
  be draggable with its place remembered, and for the remote section to
  be folded by default.
- **Decision.** The section's heading ("› Remote buckets") is a flat
  button that folds and unfolds the section; folded, only the heading
  shows and the local tree takes the rest. The divider is a wide
  `GtkPaned` handle. Unfolded, a drag sets the section's height, which is
  remembered (`remote_height`, at least 120 px) with the folded state
  (`remote_collapsed`, default true) in `state.toml`; an unfolded start
  restores the height and GTK keeps it while the window is resized. A
  drag also folds and unfolds: pulling a folded section up past its
  unfolded minimum + 24 px unfolds it, and pushing an unfolded one to
  within 8 px of its minimum folds it. The thresholds are 16 px apart, so
  a drag never flips back and forth. A smaller pull on a folded section
  snaps back to the heading. The header's remote button unfolds the
  section. The rule is the pure function `split_step` in `browser.rs`,
  with unit tests.
- **Consequences.** New users and old state files start folded (the
  setting is absent, so the default applies); whoever unfolds keeps it
  unfolded. Folding changes no I/O: listing was already lazy (ADR-035).
  The folded divider is placed after GTK has measured the folded section
  again (on the next `max-position` change, on idle), so for one frame
  after a fold it can sit at the unfolded minimum. The bucket tree's
  minimum height is measured only once it has been shown; before that a
  60 px guess is used (59 px measured at 100% zoom), so at other zooms
  the very first drag-unfold threshold can be a few pixels off.

## ADR-041: A window frozen on screen is hidden and shown again

- **Context.** tudi froze on puti again on 2026-12-13 (0.2.3, ngl
  renderer, Wayland, GNOME 50 with four monitors on Intel + NVIDIA). The
  ADR-038 detector wrote two reports: every thread idle, the main loop in
  `poll`, the window mapped, maximized, focused and not suspended, and its
  frame clock stopped at frame 180 for good. tudi still handled every
  click and key (the user navigated to another folder blind; the title
  changed) but nothing was drawn. GTK 4.22's Wayland backend freezes a
  surface's updates after each frame until the compositor's
  `wl_surface.frame` callback arrives (`awaiting_frame_frozen`), with no
  timeout; only the callback or unmapping the surface ends the wait, and
  GTK has no public call to end it. A second window opened in the same
  process, on another monitor, painted normally, so the compositor withheld
  callbacks for one surface. The window had recovered once by itself, when
  it was unmaximized and maximized again (the compositor repainted it).
  `GDK_DEBUG=no-vsync` also removes the wait, but it unthrottles the frame
  clock (100 % CPU during any animation).
- **Decision.** When the watchdog's frame detector fires (input not
  followed by a frame within `TUDI_HANG_SECS`), it writes the report as
  before and then, from the main loop, hides and presents again each
  browser window that is mapped, not suspended or minimized, and has had
  input after its last painted frame (`diag::remap_frozen`). The report
  gets a `== recovery` section; the window's surface events show
  `remapped`. One recovery per stall, and a new stall needs new input,
  so a compositor that never draws the window costs at most one flash
  per click, never a loop.
- **Consequences.** A frozen window comes back after about 3 s (the
  detector's limit) with a brief flash, keeping its tabs, size and
  maximized state; the compositor may place it on another monitor. The
  cause, the compositor withholding frame callbacks, is not fixed; each
  recovery leaves a `hang-*.log` so how often it happens stays visible.
  Tested in the headless shell by recording input without asking for a
  frame (`fakeinput`): report, recovery, then a painted frame. A real
  lost callback has not been reproduced on demand. `TUDI_HANG_SECS=0`
  turns the recovery off along with the detector.

## ADR-042: Symlinks are drawn in another colour; broken ones in red

- **Context.** The maintainer moves folders out of `~` to `/data` and
  leaves symlinks in their place, and wants to see at a glance which
  entries are links (2026-12-14: "tudi symlink用不同颜色的图标"). tudi
  drew a small white arrow badge on links, hard to see, and a link to a
  folder looked like a file because symlinks are never followed while
  listing.
- **Decision.** Links keep the shape of their target and change colour:
  a teal folder, or a page tinted and outlined in teal, plus a teal badge
  with a white arrow; a broken link is a red-tinted page with a red badge
  and a white cross. Teal is not used by folders (blue, remote purple) and
  differs from the file-type bands it could sit next to. The badge keeps
  links recognisable without colour. To know the target, the metadata
  worker follows each symlink once after its own `statx`
  (`meta::LinkTarget`), off the main thread and only for symlinks. It does
  not follow a link whose target path (as written, joined to the listed
  folder) is on a network or FUSE mount other than the folder's own: such
  a mount may hang, and a hung metadata thread would stay stuck. Those
  links get the teal badge with a page. The folder tree marks links from
  the listing it already resolves (`tree::ListedDir`).
- **Consequences.** One `readlinkat` + one `statx` more per symlink per
  listing; `metadata/flat-10k` (no links) is unchanged. A link chain that
  reaches a dead mount through a local link is still followed (the check
  is on the first target only). Links to folders still sort among files
  ("directories first" is decided from the listing); sorting them with
  folders would need a re-sort after metadata and is left for later.

## ADR-043: Recent files are the files the index first saw lately, not the newest mtimes

- **Context.** The maintainer wants one place that shows the files that
  appeared lately, wherever they are (2026-12-14: "tudi要个地方看最近出现
  的文件，不管在哪里"): downloads, copies, extracted archives, files
  agents write. Such files often keep an old `mtime` (`cp -p`, `unzip`,
  `tar`, `mv`), so sorting by `mtime` misses them; `btime` is not kept by
  every filesystem and changes on copy-back. On puti the daemon was also
  not running between uses, so the index was weeks old.
- **Decision.** The index records when it first sees an entry
  (`Index::arrivals`, `recent.rs`): every node a listing adds while the
  daemon runs, never the nodes of a first scan or a newly configured root
  (scanned apart and grafted). They are kept 30 days, at most 200,000, in
  the snapshot (layout version 2, same file name). `Request::Recent`
  returns the newest files with their outermost new ancestor folder; the
  GUI folds bursts of 5 or more files from one folder into one row. The
  entry point is "Recent files" above the folder tree (`Ctrl+Shift+R`)
  and `tudi recent`. Replies say `partial` until the daemon's startup
  pass is done, and the card shows "Updating the index…" and asks again.
  `install-user.sh` restarts the `tudi-indexd` service after an install
  when it is enabled (it stopped it, and a clean exit is not restarted).
- **Consequences.** Nothing shows until files appear after the upgrade;
  only what lies under the index roots is seen, never remote or FUSE
  mounts (not crossed by the index). How soon a file shows depends on
  how the index learns of it: at once with the fanotify helper, else on
  the next reconcile. Moving or renaming a folder inside the index makes
  everything in it "new" at the new place (folded into one row). The
  daemon must run to notice anything, so it should run as the user
  service (`systemctl --user enable --now tudi-indexd`).

## ADR-044: "Open With" lists GIO's applications by the name's type; the default is set in mimeapps.list

- **Context.** The maintainer wants the right-click menu to let them
  choose the application that opens a file, and to see which one is the
  default (2026-12-14: "右键要能选择用什么app打开，什么是缺省app").
  tudi only had "Open" (GIO's default application). GTK's own
  `GtkAppChooserDialog` is deprecated since GTK 4.10. Rule 1 forbids
  filesystem calls on the main thread: sniffing a file's content to find
  its type is one, and GIO's first query of the application database
  reads every `.desktop` file.
- **Decision.** The row menu gets an "Open With" submenu built from
  `gio::AppInfo` (recommended and all applications for the type, the
  default first and marked) and "Other Application…", a small dialog of
  our own listing every visible application with an "Always use for …"
  check that calls `set_as_default_for_type`, which writes the user's
  `~/.config/mimeapps.list` like every desktop does. The content type is
  guessed from the name alone (`content_type_guess` without data).
  `gio::AppInfo::all()` runs once on a thread at startup so later queries
  are answered from GIO's cache. The properties dialog shows the default
  application.
- **Consequences.** A file whose name says nothing (no extension) gets
  the generic list, though "Open" may still pick a better default after
  GIO sniffs it. A mixed selection offers only the applications common to
  all its types (often none; "Other Application…" is always there).
  Changing the default changes it for every application that follows
  `mimeapps.list`, which is what "default" means on the desktop. If GIO's
  cache is invalidated (an application installed while tudi runs) the
  next query reads the desktop files again on the main thread; that is
  rare and short, and is accepted.

## ADR-045: The default application is set by Shift+right-click or a check in "Open With", for the type found from the content

- **Context.** The maintainer (2026-12-15): "shift右键选择一个文件，应该是
  选择默认打开应用。右键菜单选择应用的时候，可以有一个勾选选择这个应用为默认应用".
  ADR-044 hid this behind "Other Application…". It also took the type
  from the name alone: for a text file without an extension the default
  would go to `application/octet-stream`, while opening the file looks at
  its content and goes by `text/plain`, so the choice had no effect.
- **Decision.** `Shift`+right-click on a file opens the chooser in a mode
  that only sets the default. The "Open With" submenu has a check box
  that makes the next pick the default. Before a default is set, the type
  is read on a thread (`open_with::real_types`, 1 s limit, then the name
  decides). Folders are left out of `Shift`+right-click: their default is
  the desktop's file manager.
- **Consequences.** The default applies to what double-click uses. In the
  submenu itself, the list and the "(default)" mark still go by the name.
  The check is never remembered, so a later pick does not change the
  default by accident.
