# tudi

> **Tudi (土地)** is the Chinese earth god who knows every inch of his local
> land. **tudi** knows every file on yours.

A fast, two-pane (folder tree + details list) file browser for Linux
(GTK4/libadwaita), with a
memory-driven search — type the fragments you remember, in any order — and
keyboard-reachable bookmarks.

![tudi: folder tree, tabs, symlinks in teal and a Markdown preview](docs/screenshots/readme.png)

**Status:** 0.2.8, a preview that is in daily use. The polish for a first
stable release is still to come (see [`docs/PLAN.md`](docs/PLAN.md)).

## Features

- **Memory search** (`Ctrl+P`): name fragments in any order, pinyin, typos
  forgiven, filters such as `.pdf`, `<7d`, `size>10M`
  ([query syntax](docs/query-syntax.md)); about 10 ms on two million entries.
- **Recent files** (`Ctrl+Shift+R`): what appeared lately, wherever it is,
  even when a copy or an archive kept an old date.
- **Tabs and two sides** (`Ctrl+T`, `Ctrl+\`), thumbnails (`Ctrl+2`), a
  clickable path bar, drag and drop, and undo (`Ctrl+Z`).
- **Preview pane** (`Alt+P`): images, Markdown, highlighted code, the first
  frame of a video.
- **Open With**: pick the application or change the default;
  `Shift`+right-click goes straight to the default.
- **Bookmarks bar** with your bookmarks, launchers for scripts and
  programs, and the folders you use most.
- **Remote buckets** in the sidebar: Alibaba Cloud OSS, AWS S3, Backblaze
  B2, Dropbox, Google Drive, WebDAV and FTP, a page at a time.
- **Stays responsive**: folders are read off the main thread, and a dead
  network mount is shown as not responding instead of freezing the window.
- Eleven interface languages.

| Recent files | Open With |
|---|---|
| ![Recent files: the newest files with their folders](docs/screenshots/0.2.6.png) | ![Choosing an application for a PDF](docs/screenshots/0.2.7.png) |

What each release added, with screenshots: [`docs/releases.md`](docs/releases.md).
Every change: [`CHANGELOG.md`](CHANGELOG.md).

## Download

Packages for Ubuntu 24.04 or newer (and other distributions with GTK ≥ 4.14
and libadwaita ≥ 1.5) are on the
[Releases page](https://github.com/baojie/tudi/releases/latest):

```sh
# Debian / Ubuntu: installs the dependencies too
sudo apt install ./tudi_0.2.8-1_amd64.deb

# any distribution: unpack into ~/.local (needs ~/.local/bin in PATH)
tar -xzf tudi-0.2.8-x86_64-linux.tar.gz -C ~/.local --strip-components=1
```

`tudi-fanotify` is an optional system service: with it, changes anywhere on
the disk reach the search index in under a second instead of within
minutes ([how it works](docs/design/fanotify.md)).

## Building

Requirements: Rust (the toolchain is pinned in `rust-toolchain.toml` and
installed by rustup), GTK ≥ 4.14, libadwaita ≥ 1.5 and GStreamer
development files, gettext; GStreamer decoder plugins at run time (video
frames in the preview pane).

```sh
scripts/install-deps.sh        # Debian/Ubuntu: installs what is missing (--list shows it)
scripts/install-deps.sh --dev  # also tools for tests, benchmarks, packaging
cargo build --workspace
cargo run -p tudi-gui
```

### Install from source for your user

```sh
scripts/install-user.sh --pin     # ~/.local/bin, menu entry, icon; --pin adds it to the GNOME dock
scripts/install-user.sh --uninstall
```

## Usage

```sh
tudi                 # open a window (last folder), or raise the running one
tudi ~/projects      # open a folder (in the running instance, if any)
tudi --new-window    # another window
tudi --background    # start the resident instance without a window (e.g. at login)
tudi --quit          # stop the resident instance
tudi q 合同 .pdf 上月  # search the index from the shell (docs/query-syntax.md)
tudi recent          # files that appeared lately, anywhere, newest first
```

Shell integration: `eval "$(tudi init bash)"` (or `zsh`, or
`tudi init fish | source`) adds `tj FRAGMENTS…` to jump to the best
matching folder; add `--hook` to count every `cd` in the folder history.

Settings live in `~/.config/tudi/config.toml` (written with all defaults
on first run): UI language (`[ui] language = "en"`, `"system"`, or one of
`zh_CN zh_TW ja ko de fr es pt_BR it ru`), sorting,
hidden files, terminal and editor commands, history exclusions.

tudi stays resident after its last window closes, so the next window opens
in a few milliseconds.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
