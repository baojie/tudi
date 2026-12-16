# Releases

What each release added, with screenshots of the new features. The full
list of changes is in [`CHANGELOG.md`](../CHANGELOG.md). Screenshots are
made with `scripts/screenshots.py` from a demo home folder in a sandbox,
so they show no real files. Those of 0.2.0 to 0.2.7 were taken with 0.2.8,
so they also show a few later additions.

## 0.2.8 — 2026-12-15

- `Shift`+right-click a file sets its default application, and
  right-click → "Open With" has a check box to make the application you
  pick the default.
- Fixes: the default is set for the type a file really has, also when its
  name has no extension; a right click between two rows acts on the row.

![The default application for PDF files, after Shift+right-click](screenshots/0.2.8-2.png)

![The Open With menu with its check box](screenshots/0.2.8.png)

## 0.2.7 — 2026-12-14

- Right-click → "Open With": pick the application, see which one is the
  default, and change the default ("Other Application…" → "Always use
  for …"). Properties show the default application.

![Choosing an application](screenshots/0.2.7.png)

## 0.2.6 — 2026-12-14

- "Recent files" above the folder tree (`Ctrl+Shift+R`): the files that
  appeared lately, anywhere, newest first — downloads, copies, extracted
  archives — even when they keep an old modification date. A batch of
  files that came together folds into one row. Also `tudi recent`.
- The search card says when the index is still updating, instead of
  showing no results.

![Recent files](screenshots/0.2.6.png)

## 0.2.5 — 2026-12-14

- Symlinks stand out: a link is drawn in teal in the shape of what it
  points to (a teal folder, a teal page) with an arrow badge, and a
  broken link is red with a cross. Links to folders now look like
  folders, in the list and in the folder tree.

![A linked folder and file in teal, a broken link in red](screenshots/0.2.5.png)

## 0.2.4 — 2026-12-13

- A window that stops drawing while tudi keeps working (the compositor
  never lets it draw the next frame) recovers by itself: about 3 s after
  a click or key press that drew nothing, tudi hides the window and
  shows it again. A hang report is still written each time.

## 0.2.3 — 2026-12-12

- The remote buckets section of the sidebar starts folded to its
  heading; click it or drag the divider up to open it. The divider
  between local files and remote buckets is easier to grab, and its
  position is remembered.

## 0.2.2 — 2026-12-12

- tudi draws with GTK's OpenGL renderer by default: the Vulkan renderer
  could hang waiting on the GPU (AMD Radeon). Set `GSK_RENDERER` to choose
  another.

## 0.2.1 — 2026-12-12

Fixes for a window that froze on screen while tudi was idle.

- An idle window no longer asks the compositor for 60 frames a second.
- The watchdog reports a window that stops painting, with each window's
  state; `pkill -USR1 -x tudi-gui` writes the same report on demand.

## 0.2.0 — 2026-12-09

Remote buckets in the sidebar, undo, a preview pane, and no more freezes
on a dead network mount.

- Remote buckets (Alibaba Cloud OSS, AWS S3, Backblaze B2, Dropbox,
  Google Drive, WebDAV, FTP) below the local tree, listed page by page.
- Undo (`Ctrl+Z`) for moves, copies, renames, trashing and new items;
  replace / skip / keep both when names collide.
- A preview pane (`Alt+P`), right of or below the list: images, rendered
  Markdown, highlighted code, the first frame of a video.
- A clickable path bar; every mounted disk in the folder tree; newest files
  first by default.
- An optional system service (`tudi-fanotify`) that keeps the search index
  up to date within a second.
- A dead `sshfs` or other network mount no longer freezes the window: it
  is shown as not responding. A watchdog writes
  `~/.local/state/tudi/hang-*.log` if the interface ever stalls.

![The preview pane with a Markdown file](screenshots/0.2.0.png)

![Copying onto an existing name](screenshots/0.2.0-2.png)

## 0.1.2 — 2026-11-20

Tabs and a side-by-side view, thumbnails, drag and drop, resizable
columns and nine more interface languages.

- Tabs in the file list ("+" after the last tab, `Ctrl+T`, `Ctrl+W`,
  middle-click a folder); the list splits into two sides, each with its
  own tabs (`Ctrl+\`).
- Thumbnail view for folders with images (`Ctrl+2` / `Ctrl+1`).
- Drag and drop: move on the same disk, copy to another (`Ctrl` copies,
  `Shift` moves).
- Resizable columns (double-click fits), auto-hidden when the name needs
  the room.
- Traditional Chinese, Japanese, Korean, German, French, Spanish,
  Portuguese, Italian and Russian.

![Tabs on two sides, thumbnails on the right](screenshots/0.1.2.png)

![The interface in Japanese](screenshots/0.1.2-2.png)

## 0.1.1 — 2026-11-20

Memory search with its index daemon, the bookmarks bar, launchers.

- Memory search (`Ctrl+P` or `/`): fragments in any order, pinyin, typos;
  about 10 ms on two million entries.
- Bookmarks bar with your bookmarks, launchers and most used folders.
- Find in the shown folder (`Ctrl+F`), `Enter` filters the list.

![Memory search](screenshots/0.1.1.png)

![Bookmarks bar and Ctrl+F filtering](screenshots/0.1.1-2.png)

## 0.1.0 — 2026-11-18

First public preview: a fast two-pane browser.

- Folder tree on the left, details list on the right; 100,000-entry
  folders open in about 140 ms.
- Live updates, history, path bar, type-ahead, folder history by use.
- A resident instance: new windows in about 30 ms.

![Folder tree and details list](screenshots/0.1.0.png)
