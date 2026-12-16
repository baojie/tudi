# Changelog

## 0.2.8 — 2026-12-15

- `Shift`+right-click a file to choose its default application; nothing
  is opened.
- Right-click → "Open With" has a check box, "Make It the Default for
  .pdf files": tick it, then pick an application, and it opens the file
  and becomes the default.
- Fix: setting a default for a file whose name does not tell its type
  (no extension) now sets it for the type the file really has. The
  properties dialog shows the default by the real type too.
- Fix: a right click on the thin edge between two rows opened the
  folder's menu instead of the file's.

## 0.2.7 — 2026-12-14

- Right-click a file: "Open With" lists the applications that can open
  it, the default one first and marked "(default)". "Other
  Application…" lists every application, with a search field and
  "Always use for .pdf files" to make the choice the default (in the
  desktop's `mimeapps.list`, so other programs follow it too). With
  several files selected, only the applications that can open all of
  them are listed.
- The properties dialog shows which application opens a file by default
  ("Opens with").

## 0.2.6 — 2026-12-14

- Recent files: "Recent files" above the folder tree (or `Ctrl+Shift+R`)
  lists the files that appeared lately, wherever they are, newest first,
  with their folder and when they appeared: downloads, copies, extracted
  archives, generated files. It goes by when the index first saw a file,
  not its modification time, which copies and archives often keep old.
  Many files that arrived together in one folder fold into one row.
  `Enter` or a double click opens a file, `Ctrl+Enter` shows it in its
  folder. Hidden files follow `Ctrl+H`. `tudi recent` prints the same
  list. Only files that appear after this version is installed count.
- While the index is catching up (its first scan, or after starting with
  an old snapshot), the search card says "Updating the index…" instead of
  "No matches" and fills in the results by itself.
- Installing a new version restarts the `tudi-indexd` user service when
  it is enabled (it used to stay stopped until the next search).
- Fix: the search card was see-through in the dark style.

## 0.2.5 — 2026-12-14

- Symlinks are drawn in another colour, in the list, the thumbnail grid,
  the folder tree, search results and the properties dialog: a link keeps
  the shape of what it points to (a folder, a page with its file-type
  band, an executable) and is teal, with a teal arrow badge. A broken
  link is a red page with a red cross. A link to a folder now shows as a
  folder (it still sorts among the files). Links into a network or FUSE
  mount are not followed to find their type, so a dead mount cannot stall
  the listing; they show as teal pages.

## 0.2.4 — 2026-12-13

- Fix: a window could stay frozen on screen for good while tudi kept
  working underneath (clicks and keys were handled, nothing was drawn):
  GTK waits for the compositor's go-ahead before drawing the next frame,
  and GNOME sometimes never sends it for one window. When a click or key
  press is not followed by a frame within 3 s, tudi now writes the hang
  report as before and then hides the window and shows it again, which
  makes it draw. Tabs, size and maximized state are kept.

## 0.2.3 — 2026-12-12

- The remote buckets section of the sidebar starts folded to its heading;
  click the heading or drag the divider up to unfold it. The divider
  between the local tree and the remote buckets is easier to grab, and
  its position and the folded state are remembered for the next start.

## 0.2.2 — 2026-12-12

- Fix: tudi could freeze for good inside GTK's Vulkan renderer, waiting on
  the GPU (seen with an AMD Radeon and Mesa's radv driver). tudi now draws
  with GTK's OpenGL renderer (`ngl`) unless `GSK_RENDERER` is set; programs
  it starts do not inherit this choice.
- Hang reports and `SIGUSR1` dumps name each window's renderer.

## 0.2.1 — 2026-12-12

- Fix: an idle window asked the compositor for a frame at the screen's
  refresh rate forever (a tick callback per tab that never stopped): about
  64 wake-ups a second doing nothing, and a window always waiting on the
  compositor. When the compositor stops sending frame callbacks (seen
  intermittently with GNOME 50 and the NVIDIA 595 driver), GTK stops
  drawing and the window looks frozen while tudi itself is idle. An idle
  window now asks for no frames.
- The hang watchdog also reports a window that stops painting while the
  main loop turns (a click or key press not followed by a frame within
  3 s), and every report now includes each window's state: visibility,
  toplevel state, frames painted, last input, recent surface events,
  tabs, running tasks and listing threads.
- `kill -USR1` on `tudi-gui` writes the same report on demand
  (`~/.local/state/tudi/dump-*.log`), to collect evidence from a frozen
  window before restarting it.
- Fix: a folder on a dead network mount opened while two others were
  still stuck said "Reading folder…" for 5 s longer than needed; it is now
  reported as not responding together with the first.

## 0.2.0 — 2026-12-09

- Fix: a dead network mount (an `sshfs` whose server is gone) froze
  tudi. Starting it, or opening a window after all were closed, waited
  25 s for GIO's volume monitor, which now runs on its own thread; opening the dead mount twice used up the
  listing threads, so every folder after it stayed at "Reading folder…".
  Listings stuck for 2 s are now replaced by fresh threads, a network or
  FUSE mount that has not answered for 5 s is shown as "not responding",
  and further folders on it fail at once until it answers again.
- A hang watchdog: when the main loop stalls for 3 s
  (`TUDI_HANG_SECS`), `~/.local/state/tudi/hang-*.log` gets every
  thread's state and stack (stacks need `gdb`).
- `scripts/hang-check.sh`: checks, in a headless session, that tudi stays
  responsive next to a FUSE mount that never answers.
- Remote buckets in the sidebar: the local tree above, the remote tree
  below,
  grouped by cloud provider (Alibaba Cloud OSS, AWS S3, Backblaze B2,
  Dropbox, Google Drive, WebDAV, FTP), then account, bucket and common prefix. Expanding
  is lazy; a failed request marks only that node, never local browsing.
  Selecting a bucket or prefix lists its first page (200 entries) in the
  details list with “Load more”; files download to the cache and open
  (over 100 MB asks first). OSS/S3 page on the server; B2/Drive/FTP go
  through `rclone`. Credentials stay in the CLIs' configuration;
  `~/.config/tudi/remote.toml` configures the accounts (detected
  automatically when absent). The header-bar folder-remote button and
  `tudi --remote` still switch to the pane.
- Remote listings are cached for five minutes; F5 (or the pane's Reload
  button) clears the cache and refetches the current tree node and pane.
  Remote folders use the local folder icon in purple.
- Showing hidden files (`Ctrl+H`, the eye button) is remembered for new
  windows and the next start.
- The folder tree no longer reopens the folders expanded in the last
  session; it opens only down to the shown folder.
- The preview pane can sit below the list as well as right of it (button
  at the top of the pane); remembered per window.
- Undo (`Ctrl+Z`) for moves, copies, renames, trashing and new folders
  or files.
- Pasting or dropping onto existing names asks: replace (the old ones go
  to the trash), skip, or keep both.
- The path bar is a row of clickable folders; the `›` after each lists its
  subfolders, and files can be dropped on a folder. Click the empty part
  or press `Ctrl+L` to type a path.
- "Copy Name" next to "Copy Full Path" in the list and tree menus.
- `docs/ideas.md`: design ideas from Finder and Windows Explorer.
- Hidden files and folders are shown dimmed, in the list, the tree and
  the thumbnails.
- Fix: double-clicking a column divider did not fit the column.
- The memory search is easier to find: a search button in the header bar,
  and tips on how to search under the empty search field.
- Fix: opening a folder from outside (`tudi PATH`) could leave it at the
  edge of the folder tree or out of view; it is now shown in the middle.
- Preview pane (`Alt+P` or the header-bar button): shows the selected
  image, the start of a text file, or the item's details. Markdown is
  rendered, code (also in Markdown) is highlighted, and a video shows its
  first frame (needs the GStreamer plugins the `.deb` recommends).
- New installations sort by modification time, newest first.
- Every mounted disk is a root in the folder tree, also those mounted
  through `fstab` (such as `/data`).
- `tudi-fanotify`, an optional package with a small system service: the
  search index learns of changes anywhere on the disk in under a second.
  Without it tudi works as before. See `docs/design/fanotify.md`.
- The index daemon needs much less memory while it refreshes the search
  data (about 1.5 times its size at the peak, 4 times before), and no
  longer indexes new excluded folders such as `node_modules`.
- `scripts/install-deps.sh` installs what building tudi needs.
- Fix: double-clicking a row while a slow folder was still loading opened
  a wrong path.
- Fix: folders that could not be opened no longer show up among the
  frequent folders.

## 0.1.2 — 2026-11-20

Tabs and a side-by-side view, thumbnails, drag and drop, resizable
columns and nine more interface languages.

- Tabs in the file list, named after their folder, "+" after the last tab
  (`Ctrl+T`, `Ctrl+W`, `Ctrl+Tab`, middle-click a folder or "Open in New
  Tab"); the list can be split in two sides, each with its own tabs
  (tab menu "Open Side by Side" or `Ctrl+\`). Tabs are restored on the
  next start.
- Thumbnail view: in a folder with images, a header-bar button (or
  `Ctrl+2` / `Ctrl+1`) switches between thumbnails and the list.
- Drag files onto a folder in the list or the tree, or onto the list's
  empty space, to move them (same disk) or copy them (another disk);
  `Ctrl` copies, `Shift` moves. Works with files from other apps.
- Columns: drag the handles between the column headers to resize the size
  and modified columns, double-click a handle to fit the column to its
  content (up to a limit); remembered per window. A faint line separates
  the columns. When the name would get too narrow (e.g. side by side), the
  modified and then the size column are hidden.
- Languages: Traditional Chinese, Japanese, Korean, German, French,
  Spanish, Portuguese (Brazil), Italian and Russian, selectable in the
  settings (or `[ui] language = "de"` …) whatever the system language.
- A header-bar button shows or hides hidden files (`Ctrl+H`).
- "New File…" in the list's right-click menu on empty space.
- Bookmarks bar: shows as many buttons as fit the window instead of at
  most 10; long folder names are shortened to their first two words or a
  length limit (full name in the tooltip and the drop-down). Bookmarks
  and frequent folders are ordered by how often they were opened
  (`Alt+1..9` follow the shown order); drag a bookmark to put them in
  your own order instead, "Sort by Open Count" goes back.
- Fix: right-click on the list's empty space showed no menu; a context
  menu taller than the room above and below the pointer closed at once.
- Fix: an empty band above the column headers (the closed find bar still
  took its height).

## 0.1.1 — 2026-11-20

Memory search with its index daemon, the bookmarks bar, launchers and many
browsing improvements.

- `Ctrl+F` finds in the shown folder: typing jumps to the first name
  containing the text, `↓`/`F3` and `↑`/`Shift+F3` step through matches,
  `Enter` filters the list to the matches, `Esc` clears.
- The status bar says what is running in the background (reading the
  folder, file details, folder size, copying, moving, trashing) with a
  spinner, for work that takes longer than a moment.
- Fix: launching tudi from the dock while it was already running left the
  dock icon busy until a timeout.
- Context menus always show all their items (no scrollbar); near the
  bottom of the window they open upwards.
- Bookmarks bar: launchers first, then bookmarks and frequent folders; at
  most 10 buttons, the rest in an "N more" drop-down.
- Search filters (`docs/query-syntax.md`): `.pdf`, `ext:`, `in:acme`,
  `dir:` / `file:`, `<7d`, `>2025-06`, `date:2025-06`, `today` … `lastyear`
  and `今天 昨天 本周 上周 本月 上月 今年 去年`, `size>10M`. Unreadable filters
  show a hint instead of failing.
- `Ctrl+Shift+F` searches below the selected folder; `tudi q --in DIR`.
- Shell integration: `tudi init bash|zsh|fish` adds `tj` to jump to
  folders; `--hook` records each `cd` in the folder history.
- Optional pinyin sorting of Chinese names (settings → Browsing).
- Extra index roots (`[[index.extra_roots]]`), e.g. a data disk or SD card:
  slow devices are checked daily, unmounted ones are hidden from results
  and re-checked when they come back.
- Memory search: `Ctrl+P` (or `/`) searches every file and folder in your
  home by name fragments in any order, pinyin initials or full pinyin, and
  tolerates typos; results in ~10 ms on two million entries.
- Index daemon `tudi-indexd` (started on demand, or at login via the
  settings), and `tudi q TERMS…` / `tudi index status|rescan|stop` on the
  command line.
- First-run import of GTK bookmarks and autojump / zoxide history;
  `tudi --reimport`.
- Mounted volumes appear as roots in the folder tree.
- Free space in the status bar.
- Properties dialog (context menu, `Alt+Enter`): type, location, dates,
  permissions, owner, and the size of folders counted live with a spinner.
- Finder-like look: light sidebar, blue selection in the list (grey when
  unfocused), tighter rows.
- Status bar: files and folders in the shown folder, and its total size
  (computed in the background, skipped if it takes over a second).
- Context menu on folders in the tree (open, expand, terminal, copy / cut /
  paste into, new folder, rename, bookmark, trash).
- Double-click (or Enter) on a folder in the tree expands or collapses it.
- Launchers: `Ctrl+D` on a script, executable or `.desktop` file pins it to
  the bookmarks bar; click to run (in a terminal, or in the background with
  a log), drop files on it to run it with them.
- tudi's own drawn file icons: blue folders, pages with a colour band per
  file type.
- Cut / copy / paste files (`Ctrl+X`, `Ctrl+C`, `Ctrl+V`), also with other file
  managers; `Ctrl+A` selects all.
- Context menu on files and on empty space in the list.
- Bookmarks bar under the header: your bookmarks (`Ctrl+D`, `Alt+1..9`,
  drag to reorder), then your most used folders; a "»" menu lists all.
  Replaces the "Frequent" tree root.
- Settings dialog (gear button, `Ctrl+,`); changes are saved to
  `config.toml` keeping your comments.
- tudi can be the default folder handler (`inode/directory`, file:// URIs).
- Fix: the "Frequent" tree root showed an expander and a folder icon.
- Fix: files of unknown type showed a missing-image icon with some icon
  themes; executables without an extension get an executable icon.
- Always-visible, wider scrollbars.

## 0.1.0 — 2026-11-18

First public preview. Usable as a daily file browser; search (index
daemon, `Ctrl+P`), bookmarks bar and launchers are not there yet (see
`docs/PLAN.md`).

- Two panes: folder tree (directories only) on the left, details list on
  the right with sortable name / size / modified columns, natural sort,
  directories first.
- Fast listing: `getdents64` without `stat`, metadata on a worker pool with
  visible rows first; 100k-entry folders open in ~140 ms.
- Live updates via inotify for the shown folder and expanded tree folders,
  keeping selection and scroll position.
- History, path bar, type-ahead, hidden files (`Ctrl+H`), copy files and
  paths, open terminal / editor (configurable), rename, trash, new folder,
  drag out.
- "Frequent" view: folders by frecency with open counts and last visit;
  folders can be excluded (with or without subfolders, or by glob rules).
- Resident single instance: closing the last window keeps tudi running, so
  windows reopen in ~30 ms; `tudi PATH` forwards to it in ~10 ms.
- Interface zoom (`Ctrl+=`, `Ctrl+-`, `Ctrl+0`).
- English UI by default; Simplified Chinese with `[ui] language = "system"`
  on a Chinese system.
- Packages: `.deb` and a `tar.gz` for Ubuntu 24.04 or newer (GTK ≥ 4.14,
  libadwaita ≥ 1.5).
