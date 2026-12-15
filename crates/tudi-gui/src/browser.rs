//! One browser window: header bar (history, path), folder tree on the left,
//! the tabs' details lists on the right (`tabs.rs`), status bar. Owns
//! navigation and routes worker replies to the tree and the tabs.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use tudi_core::config::SortBy;
use tudi_core::listing::meta::{MetaFetcher, MetaStatus};
use tudi_core::listing::sort::{SortKey, SortSpec};
use tudi_core::state::WindowState;
use tudi_core::tree::{Expand, NodeId};

use crate::activity::Task;
use crate::history::Snapshot;
use crate::i18n::{fill, ntr, tr};
use crate::pane;
use crate::shared::Shared;
use crate::sidebar::{self, TreeModel};
use crate::tabs::Tab;
use crate::worker::{Job, Reply, WatchKey, Worker};

/// Most directories watched for live updates per window (PLAN §5.1).
const WATCH_LIMIT: usize = 512;
/// Most selected entries carried over a live reload.
const KEEP_SELECTION_LIMIT: usize = 5000;

/// Metadata worker threads per listing.
const META_WORKERS: usize = 4;
/// Rows fetched first after a listing arrives (about one screen).
const FIRST_SCREEN: usize = 80;
/// Above this many selected entries the status bar omits the size, so the
/// main thread never loops over a huge selection.
const STATUS_SIZE_LIMIT: u64 = 5000;

/// A window-level shortcut handler.
type Handler = Box<dyn Fn(&Rc<Browser>)>;

enum Walk {
    Reached(NodeId),
    /// Waiting for a listing.
    Pending,
    Missing,
}

/// A pending "reveal this path in the tree" that waits for listings.
struct Reveal {
    target: PathBuf,
}

pub struct Browser {
    pub window: adw::ApplicationWindow,
    pub(crate) shared: Rc<Shared>,
    pub(crate) search: crate::search::SearchUi,
    pub(crate) search_client: crate::search::SearchClient,
    /// Bookmarks bar: buttons, and the "»" menu with everything.
    pub(crate) bar_box: gtk::Box,
    pub(crate) bar_more: gtk::MenuButton,
    pub(crate) bar: crate::bar::BarState,
    /// Latest folder history (most used folders, exclusions).
    pub(crate) hist: RefCell<Snapshot>,
    /// The settings dialog, while open.
    pub(crate) settings: RefCell<Option<std::rc::Weak<crate::settings::Settings>>>,
    settings_strong: RefCell<Option<Rc<crate::settings::Settings>>>,
    /// The folder the tree's context menu was opened on.
    pub(crate) tree_target: RefCell<Option<crate::tree_menu::Target>>,
    /// Mount points of the disks last read from mountinfo.
    disk_paths: RefCell<Vec<PathBuf>>,
    zoom_toast: RefCell<Option<adw::Toast>>,
    paned: RefCell<Option<gtk::Paned>>,
    pub(crate) toasts: adw::ToastOverlay,
    pub(crate) worker: Worker,
    pub(crate) watcher: Option<tudi_core::watch::Watcher<WatchKey>>,
    /// Tree nodes with a live watch (expanded and listed).
    watched: RefCell<std::collections::HashSet<NodeId>>,

    pub(crate) tree: TreeModel,
    pub(crate) tree_sel: gtk::SingleSelection,
    pub(crate) tree_view: gtk::ListView,
    pub(crate) roots: RefCell<Vec<(PathBuf, NodeId)>>,
    reveal: RefCell<Option<Reveal>>,
    /// Folders to expand once their ancestors are listed (restored state).
    expand_paths: RefCell<Vec<PathBuf>>,
    /// Set while the tree selection is changed programmatically.
    pub(crate) syncing: Cell<bool>,

    /// Size and date column widths (dragged in the header), shared by
    /// the tabs.
    pub(crate) columns: Rc<pane::Columns>,
    /// Tabs in strip order, the active one, and the tab being handled
    /// (see `tabs.rs`).
    pub(crate) tabs: RefCell<Vec<Rc<Tab>>>,
    pub(crate) active: RefCell<Rc<Tab>>,
    pub(crate) tab_ctx: RefCell<Vec<Rc<Tab>>>,
    pub(crate) strip: crate::tabs::TabStrip,
    pub(crate) next_tab_id: Cell<u64>,
    /// Listing generations, unique across tabs.
    pub(crate) generations: Cell<u64>,
    /// Image thumbnails for the tabs' thumbnail view.
    pub(crate) thumbs: Rc<crate::thumbs::Thumbnailer>,
    /// List / thumbnails switch (shown when the folder has images).
    pub(crate) view_toggle: gtk::Button,
    /// File operations that `Ctrl+Z` can undo, last on top.
    pub(crate) undo: RefCell<Vec<crate::undo::Op>>,
    /// This window (for code that holds only `&self`).
    pub(crate) me: std::rc::Weak<Browser>,
    /// The preview pane right of the list area, its split and its toggle.
    pub(crate) preview: crate::preview::Preview,
    pub(crate) preview_paned: gtk::Paned,
    pub(crate) preview_toggle: gtk::ToggleButton,
    /// The preview pane is below the list (else right of it).
    pub(crate) preview_below: Cell<bool>,
    /// Show / hide hidden files (follows `Ctrl+H` and the settings).
    pub(crate) hidden_toggle: gtk::ToggleButton,

    pub(crate) path_entry: gtk::Entry,
    /// The path bar's clickable folders (the entry is shown for typing).
    pub(crate) crumbs: crate::crumbs::Crumbs,
    pub(crate) back: gtk::Button,
    pub(crate) forward: gtk::Button,
    pub(crate) status: gtk::Label,
    pub(crate) status_spinner: gtk::Spinner,
    /// Height of the unfolded remote section (the sidebar divider).
    remote_height: Cell<i32>,
    /// Set while the sidebar divider is moved by code, or while a drag
    /// folds or unfolds the remote section (which must not move it).
    split_sync: Cell<bool>,
    /// The sidebar divider has been placed after the first allocation.
    split_placed: Cell<bool>,
    pub(crate) activity: crate::activity::Activity,

    pub(crate) show_hidden: Cell<bool>,
    /// Remote buckets in the sidebar and their contents pane.
    pub(crate) remote: Rc<crate::remote::RemoteSection>,
    /// Right side: the local tabs or the remote pane.
    pub(crate) view_stack: gtk::Stack,
}

fn home() -> PathBuf {
    glib::home_dir()
}

fn expand_tilde(text: &str) -> PathBuf {
    if text == "~" {
        home()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(text)
    }
}

impl Browser {
    pub fn new(
        app: &adw::Application,
        start: &Path,
        state: &WindowState,
        shared: Rc<Shared>,
        restore_tabs: bool,
    ) -> Rc<Self> {
        let config = shared.config.borrow().clone();
        let spec = SortSpec {
            key: match config.browse.sort {
                SortBy::Name => SortKey::Name,
                SortBy::Size => SortKey::Size,
                SortBy::Mtime => SortKey::Modified,
            },
            descending: config.browse.sort != SortBy::Name,
            dirs_first: config.browse.dirs_first,
        };
        let show_hidden = config.browse.show_hidden;
        crate::worker::PINYIN_SORT.store(
            config.browse.pinyin_sort,
            std::sync::atomic::Ordering::Relaxed,
        );
        let (worker, replies) = Worker::start();
        let (thumbs, thumb_rx) = crate::thumbs::Thumbnailer::start();
        let thumbs = Rc::new(thumbs);
        let remote = crate::remote::RemoteSection::new();
        let tx = worker.reply_sender();
        let watcher = tudi_core::watch::Watcher::start(WATCH_LIMIT, move |keys| {
            let _ = tx.send_blocking(Reply::Changed(keys));
        })
        .map_err(|e| tracing::warn!("live updates disabled: {e}"))
        .ok();

        // --- tree
        let tree = TreeModel::default();
        let tree_sel = gtk::SingleSelection::new(Some(tree.clone()));
        tree_sel.set_autoselect(false);
        tree_sel.set_can_unselect(true);

        // --- list (one per tab, see tabs.rs)
        let columns = Rc::new(pane::Columns::default());
        let px = |w: i32| (w > 0).then_some(w);
        columns.size.set(px(state.size_column));
        columns.date.set(px(state.date_column));

        // --- header bar
        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some(&tr("Back (Alt+Left)")));
        let forward = gtk::Button::from_icon_name("go-next-symbolic");
        forward.set_tooltip_text(Some(&tr("Forward (Alt+Right)")));
        let up = gtk::Button::from_icon_name("go-up-symbolic");
        up.set_tooltip_text(Some(&tr("Parent folder (Alt+Up)")));
        // The memory search, visible: most people never find Ctrl+P.
        let search_button = gtk::Button::from_icon_name("system-search-symbolic");
        search_button.set_tooltip_text(Some(&tr(
            "Search all files and folders by parts of the name (Ctrl+P or /)",
        )));
        let path_entry = gtk::Entry::new();
        path_entry.set_hexpand(true);
        path_entry.set_width_chars(40);
        let header = adw::HeaderBar::new();
        header.pack_start(&back);
        header.pack_start(&forward);
        header.pack_start(&up);
        header.pack_start(&search_button);
        let hidden_toggle = gtk::ToggleButton::builder()
            .icon_name("view-reveal-symbolic")
            .tooltip_text(tr("Show Hidden Files (Ctrl+H)"))
            .active(show_hidden)
            .build();
        let strip = crate::tabs::TabStrip::new();
        let preview = crate::preview::Preview::new();
        let (preview_paned, preview_toggle) = Browser::build_preview(
            strip.stage.upcast_ref(),
            state.preview_width,
            state.preview_below,
        );
        preview_paned.set_end_child(Some(&preview.widget));
        preview.widget.set_visible(state.preview_width > 0);
        preview_toggle.set_active(state.preview_width > 0);
        let view_toggle = gtk::Button::from_icon_name("view-grid-symbolic");
        view_toggle.set_visible(false);
        let gear = gtk::Button::from_icon_name("emblem-system-symbolic");
        gear.set_tooltip_text(Some(&tr("Settings (Ctrl+,)")));
        let remote_button = gtk::Button::from_icon_name("folder-remote-symbolic");
        remote_button.set_tooltip_text(Some(&tr("Remote buckets")));
        header.pack_end(&gear);
        header.pack_end(&remote_button);
        header.pack_end(&view_toggle);
        header.pack_end(&hidden_toggle);
        header.pack_end(&preview_toggle);
        let crumbs = crate::crumbs::Crumbs::new(&path_entry);
        header.set_title_widget(Some(&crumbs.stack));

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.add_css_class("dim-label");
        status.add_css_class("tudi-status");

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("tudi")
            .default_width(state.width)
            .default_height(state.height)
            .maximized(state.maximized)
            .build();
        window.add_css_class("tudi-window");

        let b = Rc::new_cyclic(|weak: &std::rc::Weak<Browser>| {
            let w = weak.clone();
            let w2 = weak.clone();
            let w3 = weak.clone();
            let tree_view = sidebar::build_view(
                &tree,
                &tree_sel,
                move |pos| {
                    if let Some(b) = w.upgrade() {
                        b.toggle_tree_row(pos as usize);
                    }
                },
                move |pos, row, x, y| {
                    if let Some(b) = w2.upgrade() {
                        b.tree_menu(pos as usize, row, x, y);
                    }
                },
                Rc::new(move |pos, files, mods| {
                    w3.upgrade()
                        .is_some_and(|b| b.drop_on_tree(pos, files, mods))
                }),
            );
            let search_client = crate::search::SearchClient::start(worker.reply_sender());
            let first_tab = Tab::new(weak, 1, &columns, spec, &thumbs);
            Browser {
                window: window.clone(),
                shared,
                search: crate::search::SearchUi::new(),
                search_client,
                bar_box: gtk::Box::new(gtk::Orientation::Horizontal, 2),
                bar_more: gtk::MenuButton::new(),
                bar: Default::default(),
                hist: RefCell::default(),
                settings: RefCell::default(),
                settings_strong: RefCell::default(),
                tree_target: RefCell::default(),
                disk_paths: RefCell::default(),
                zoom_toast: RefCell::default(),
                paned: RefCell::default(),
                toasts: adw::ToastOverlay::new(),
                worker,
                watcher,
                watched: RefCell::default(),
                tree,
                tree_sel,
                tree_view,
                roots: RefCell::default(),
                reveal: RefCell::default(),
                // Expanded folders are not restored: a new session's tree
                // opens only down to the shown folder.
                expand_paths: RefCell::default(),
                syncing: Cell::new(false),
                columns,
                tabs: RefCell::new(vec![first_tab.clone()]),
                active: RefCell::new(first_tab),
                tab_ctx: RefCell::default(),
                strip,
                next_tab_id: Cell::new(1),
                generations: Cell::new(0),
                thumbs: thumbs.clone(),
                view_toggle: view_toggle.clone(),
                hidden_toggle: hidden_toggle.clone(),
                me: weak.clone(),
                undo: RefCell::default(),
                preview,
                preview_paned: preview_paned.clone(),
                preview_toggle: preview_toggle.clone(),
                preview_below: Cell::new(state.preview_below),
                path_entry,
                crumbs,
                back,
                forward,
                status,
                status_spinner: gtk::Spinner::new(),
                remote_height: Cell::new(state.remote_height.max(MIN_REMOTE_HEIGHT)),
                split_sync: Cell::new(false),
                split_placed: Cell::new(false),
                activity: Default::default(),
                show_hidden: Cell::new(show_hidden),
                remote: remote.clone(),
                view_stack: gtk::Stack::new(),
            }
        });

        // --- layout
        let tree_scroll = gtk::ScrolledWindow::builder()
            .overlay_scrolling(false)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&b.tree_view)
            .build();
        tree_scroll.add_css_class("tudi-tree-scroll");
        tree_scroll.set_size_request(120, -1);
        // Local tree above, remote buckets below (ADR-040). The remote
        // section is folded to its heading by default; the divider (wide,
        // draggable) sets its height when unfolded, remembered across
        // sessions with the folded state. Dragging the divider up unfolds
        // it, down to the heading folds it; a click on the heading toggles.
        // "Recent files" above the tree: files that appeared lately,
        // anywhere (search.rs).
        let recent_label = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        recent_label.append(&gtk::Image::from_icon_name("document-open-recent-symbolic"));
        recent_label.append(&gtk::Label::new(Some(&tr("Recent files"))));
        let recent_button = gtk::Button::builder()
            .child(&recent_label)
            .tooltip_text(tr("Files that appeared lately, anywhere (Ctrl+Shift+R)"))
            .build();
        recent_button.add_css_class("flat");
        recent_button.add_css_class("tudi-recent-button");
        {
            let w = Rc::downgrade(&b);
            recent_button.connect_clicked(move |_| {
                if let Some(b) = w.upgrade() {
                    b.open_recent();
                }
            });
        }
        let tree_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tree_box.append(&recent_button);
        tree_scroll.set_vexpand(true);
        tree_box.append(&tree_scroll);
        let sidebar = gtk::Paned::new(gtk::Orientation::Vertical);
        sidebar.set_start_child(Some(&tree_box));
        sidebar.set_end_child(Some(b.remote.sidebar_widget()));
        sidebar.set_wide_handle(true);
        sidebar.set_resize_start_child(true);
        sidebar.set_shrink_start_child(true);
        sidebar.set_resize_end_child(false);
        sidebar.set_shrink_end_child(false);
        b.remote.set_collapsed(state.remote_collapsed);
        // A first guess before the sidebar has a height (GTK clamps it
        // when laying out; placed exactly after the first allocation).
        sidebar.set_position(if state.remote_collapsed {
            state.height
        } else {
            (state.height - 60 - b.remote_height.get()).max(MIN_TREE_HEIGHT)
        });
        {
            // Exact once an allocation is known; on the next idle, as the
            // divider must not move inside an allocation.
            let w = Rc::downgrade(&b);
            sidebar.connect_max_position_notify(move |p| {
                let Some(b) = w.upgrade() else { return };
                // Also when folded: folding hides the bucket tree, and the
                // divider can go down to the heading only once GTK has
                // measured the section again.
                if b.split_placed.replace(true) && !b.remote.is_collapsed() {
                    return;
                }
                let (w, p) = (Rc::downgrade(&b), p.downgrade());
                glib::idle_add_local_once(move || {
                    if let (Some(b), Some(p)) = (w.upgrade(), p.upgrade()) {
                        b.place_sidebar_split(&p);
                    }
                });
            });
            let (w, p) = (Rc::downgrade(&b), sidebar.downgrade());
            b.remote.set_on_collapse(move || {
                if let (Some(b), Some(p)) = (w.upgrade(), p.upgrade())
                    && !b.split_sync.get()
                {
                    b.place_sidebar_split(&p);
                }
            });
            let w = Rc::downgrade(&b);
            sidebar.connect_position_notify(move |p| {
                if let Some(b) = w.upgrade() {
                    b.sidebar_split_dragged(p);
                }
            });
        }
        let files = gtk::Box::new(gtk::Orientation::Vertical, 0);
        files.append(&b.preview_paned);
        b.view_stack.add_named(&files, Some("local"));
        b.view_stack
            .add_named(b.remote.pane_widget(), Some("remote"));
        b.view_stack.set_visible_child_name("local");
        // The divider between the panes is draggable; a wide handle makes it
        // easy to grab (the theme's default is a 1 px line).
        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&sidebar)
            .end_child(&b.view_stack)
            .position(state.tree_width.max(120))
            .shrink_start_child(false)
            .resize_start_child(false)
            // Shrinkable: wide columns clip instead of widening the window.
            .shrink_end_child(true)
            .wide_handle(true)
            .vexpand(true)
            .build();
        b.paned.replace(Some(paned.clone()));
        {
            let stack = b.view_stack.clone();
            b.remote.set_on_select(move || {
                stack.set_visible_child_name("remote");
            });
        }
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&header);
        content.append(&b.bar_widget());
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        // The search overlay floats above the panes.
        let overlay = gtk::Overlay::builder().child(&paned).vexpand(true).build();
        overlay.add_overlay(&b.search.container);
        content.append(&overlay);
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        b.status_spinner.set_visible(false);
        b.status_spinner.set_margin_start(10);
        b.status.set_hexpand(true);
        status_row.append(&b.status_spinner);
        status_row.append(&b.status);
        content.append(&status_row);
        b.toasts.set_child(Some(&content));
        b.window.set_content(Some(&b.toasts));

        b.add_roots();
        // Volumes after the first frame: GIO's volume monitor talks to
        // udisks over D-Bus.
        let w = Rc::downgrade(&b);
        glib::idle_add_local_once(move || {
            if let Some(b) = w.upgrade() {
                b.watch_volumes();
            }
        });
        b.build_bar();
        b.connect_search();
        b.connect_signals(&up);
        b.install_shortcuts();
        b.install_file_actions();
        b.install_tree_actions();
        b.install_tab_actions();
        b.install_crumbs();
        let w = Rc::downgrade(&b);
        gear.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.open_settings();
            }
        });
        let w = Rc::downgrade(&b);
        remote_button.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.show_remote();
            }
        });
        b.spawn_reply_loop(replies);
        b.spawn_thumb_loop(thumb_rx);
        let w = Rc::downgrade(&b);
        search_button.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.open_search();
            }
        });
        b.place_preview_widgets();
        let w = Rc::downgrade(&b);
        b.preview.place.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                let below = !b.preview_below.get();
                b.set_preview_below(below);
            }
        });
        let w = Rc::downgrade(&b);
        b.preview_toggle.connect_toggled(move |t| {
            if let Some(b) = w.upgrade()
                && t.is_active() != b.preview_shown()
            {
                b.set_preview(t.is_active());
            }
        });
        let w = Rc::downgrade(&b);
        b.hidden_toggle.connect_toggled(move |t| {
            if let Some(b) = w.upgrade()
                && t.is_active() != b.show_hidden.get()
            {
                b.toggle_hidden();
            }
        });
        let w = Rc::downgrade(&b);
        b.view_toggle.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                let on = !b.tab().thumbs_mode.get();
                b.set_thumbnails(on);
            }
        });
        b.init_tabs(start, state, restore_tabs);
        b
    }

    fn add_roots(&self) {
        let home = home();
        let mut roots = self.roots.borrow_mut();
        let id = self.tree.add_root(&home.to_string_lossy(), &tr("Home"));
        roots.push((home, id));
        let id = self.tree.add_root("/", &tr("File System"));
        roots.push((PathBuf::from("/"), id));
    }

    /// Mounted volumes (USB disks, other partitions) as tree roots, kept up
    /// to date as they are mounted and unmounted. GIO's monitor runs on its
    /// own thread (see `volumes.rs`): it can block on D-Bus for 25 s.
    fn watch_volumes(self: &Rc<Self>) {
        let rx = crate::volumes::subscribe();
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(e) = rx.recv().await {
                let Some(b) = w.upgrade() else { return };
                match e {
                    crate::volumes::Event::Added { path, name } => b.add_volume_root(path, &name),
                    crate::volumes::Event::Removed(path) => b.remove_root_at(&path),
                }
            }
        });
        self.watch_disks();
    }

    /// Every mounted disk, including fstab mounts GIO hides as "system"
    /// ones (a second disk at `/data`): mountinfo is read and watched on a
    /// thread, the list applied here.
    fn watch_disks(self: &Rc<Self>) {
        use tudi_core::mounts::{self, MountWatcher};
        let (tx, rx) = async_channel::unbounded::<Vec<mounts::Disk>>();
        std::thread::Builder::new()
            .name("mounts".into())
            .spawn(move || {
                let mut w = match MountWatcher::open() {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!("mountinfo: {e}");
                        return;
                    }
                };
                let mut table = w.read();
                loop {
                    match table {
                        Ok(t) => {
                            if tx.send_blocking(mounts::disks(&t)).is_err() {
                                return; // window closed
                            }
                        }
                        Err(e) => {
                            tracing::warn!("mountinfo: {e}");
                            return;
                        }
                    }
                    table = w.wait();
                }
            })
            .expect("spawn mounts thread");
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(disks) = rx.recv().await {
                let Some(b) = w.upgrade() else { return };
                b.apply_disks(disks);
            }
        });
    }

    fn apply_disks(&self, disks: Vec<tudi_core::mounts::Disk>) {
        let old = self
            .disk_paths
            .replace(disks.iter().map(|d| d.path.clone()).collect());
        for p in old.iter().filter(|p| !disks.iter().any(|d| d.path == **p)) {
            self.remove_root_at(p);
        }
        for d in disks {
            self.add_volume_root(d.path, &d.name);
        }
    }

    /// Add a volume root unless its folder is already one.
    fn add_volume_root(&self, path: PathBuf, name: &str) {
        if path == Path::new("/") || self.roots.borrow().iter().any(|(p, _)| *p == path) {
            return;
        }
        let id = self.tree.add_root(&path.to_string_lossy(), name);
        self.roots.borrow_mut().push((path, id));
    }

    /// Remove a volume root. Home and File System (the first two roots)
    /// stay even if a disk is mounted at Home.
    fn remove_root_at(&self, path: &Path) {
        let id = {
            let mut roots = self.roots.borrow_mut();
            let Some(i) = roots
                .iter()
                .skip(2)
                .position(|(p, _)| p == path)
                .map(|i| i + 2)
            else {
                return;
            };
            roots.remove(i).1
        };
        self.unwatch_tree_node(id);
        self.tree.remove_root(id);
    }

    // ------------------------------------------------------------ signals

    fn connect_signals(self: &Rc<Self>, up: &gtk::Button) {
        let w = Rc::downgrade(self);
        self.tree_sel.connect_selection_changed(move |sel, _, _| {
            let Some(b) = w.upgrade() else { return };
            if b.syncing.get() {
                return;
            }
            b.show_local();
            let Some(row) = sel.selected_item().and_downcast::<sidebar::TreeRow>() else {
                return;
            };
            if row.is_error() {
                return;
            }
            let path = b.tree.tree().path(row.node());
            b.navigate(&path, true);
            // Count it only if the user stays (not passing over with keys).
            b.record_visit_after_dwell(path);
        });

        // Double-click (or Enter) on a tree folder expands or collapses it;
        // a single click already shows it in the list.
        let w = Rc::downgrade(self);
        self.tree_view.connect_activate(move |_, pos| {
            if let Some(b) = w.upgrade() {
                b.toggle_tree_row(pos as usize);
            }
        });

        let w = Rc::downgrade(self);
        self.path_entry.connect_activate(move |e| {
            if let Some(b) = w.upgrade() {
                let p = expand_tilde(e.text().trim());
                b.navigate(&p, true);
                b.record_visit(&p);
                b.tab().view().grab_focus();
            }
        });

        let w = Rc::downgrade(self);
        self.back.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.go_back();
            }
        });
        let w = Rc::downgrade(self);
        self.forward.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.go_forward();
            }
        });
        let w = Rc::downgrade(self);
        up.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.go_up();
            }
        });

        // Tree keys: Right expands, Left collapses or selects the parent.
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(b) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !mods.is_empty() {
                return glib::Propagation::Proceed;
            }
            let pos = b.tree_sel.selected();
            if pos == gtk::INVALID_LIST_POSITION {
                return glib::Propagation::Proceed;
            }
            match key {
                gdk::Key::Right | gdk::Key::KP_Right => {
                    b.expand_tree_row(pos as usize);
                    glib::Propagation::Stop
                }
                gdk::Key::Left | gdk::Key::KP_Left => {
                    b.collapse_or_parent(pos as usize);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.tree_view.add_controller(keys);
        // Ctrl+Z also from the tree (its menu renames, trashes, creates).
        let ctl = gtk::ShortcutController::new();
        let w = Rc::downgrade(self);
        ctl.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>z"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(b) = w.upgrade() {
                    b.undo_last();
                }
                glib::Propagation::Stop
            })),
        ));
        self.tree_view.add_controller(ctl);
    }

    fn install_shortcuts(self: &Rc<Self>) {
        let ctl = gtk::ShortcutController::new();
        ctl.set_scope(gtk::ShortcutScope::Managed);
        let add = |accel: &str, f: Handler| {
            let w = Rc::downgrade(self);
            let action = gtk::CallbackAction::new(move |_, _| {
                if let Some(b) = w.upgrade() {
                    f(&b);
                }
                glib::Propagation::Stop
            });
            ctl.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(accel),
                Some(action),
            ));
        };
        add("<Alt>Left", Box::new(|b| b.go_back()));
        add("<Alt>Right", Box::new(|b| b.go_forward()));
        add("<Alt>Up", Box::new(|b| b.go_up()));
        add("<Control>l", Box::new(|b| b.focus_path()));
        add("<Control>h", Box::new(|b| b.toggle_hidden()));
        add("F5", Box::new(|b| b.refresh_remote()));
        add("F6", Box::new(|b| b.switch_pane_focus()));
        add("<Control>d", Box::new(|b| b.bookmark_or_launcher()));
        add("<Control>p", Box::new(|b| b.open_search()));
        add("<Control><Shift>f", Box::new(|b| b.open_search_here()));
        add("<Control><Shift>r", Box::new(|b| b.open_recent()));
        add("<Control>f", Box::new(|b| b.open_find()));
        add("<Control>comma", Box::new(|b| b.open_settings()));
        for n in 1..=9usize {
            add(
                &format!("<Alt>{n}"),
                Box::new(move |b| b.open_bookmark(n - 1)),
            );
        }
        for accel in ["<Control>equal", "<Control>plus", "<Control>KP_Add"] {
            add(accel, Box::new(|b| b.show_zoom(crate::zoom::zoom_in())));
        }
        for accel in ["<Control>minus", "<Control>KP_Subtract"] {
            add(accel, Box::new(|b| b.show_zoom(crate::zoom::zoom_out())));
        }
        for accel in ["<Control>0", "<Control>KP_0"] {
            add(accel, Box::new(|b| b.show_zoom(crate::zoom::reset())));
        }
        add("<Control><Alt>t", Box::new(|b| b.open_terminal()));
        add("<Control>e", Box::new(|b| b.open_editor()));
        add("<Control><Shift>n", Box::new(|b| b.new_folder()));
        add("<Control>t", Box::new(|b| b.new_tab_here()));
        add("<Control>w", Box::new(|b| b.close_active_tab()));
        add("<Control>Tab", Box::new(|b| b.cycle_tab(1)));
        add("<Control>Page_Down", Box::new(|b| b.cycle_tab(1)));
        add("<Control><Shift>Tab", Box::new(|b| b.cycle_tab(-1)));
        add(
            "<Control><Shift>ISO_Left_Tab",
            Box::new(|b| b.cycle_tab(-1)),
        );
        add("<Control>Page_Up", Box::new(|b| b.cycle_tab(-1)));
        add("<Control>backslash", Box::new(|b| b.toggle_tile()));
        add("<Alt>p", Box::new(|b| b.toggle_preview()));
        add("<Control>1", Box::new(|b| b.set_thumbnails(false)));
        add("<Control>2", Box::new(|b| b.set_thumbnails(true)));
        self.window.add_controller(ctl);
    }

    /// The current tab's list: its signals, keys, drag and drop, find bar.
    /// Called with the new tab as [`Self::tab`].
    pub(crate) fn wire_tab(self: &Rc<Self>) {
        let tab = self.tab();
        let (w, t) = (Rc::downgrade(self), Rc::downgrade(&tab));
        tab.pane_view.connect_activate(move |_, pos| {
            if let (Some(b), Some(t)) = (w.upgrade(), t.upgrade()) {
                b.with_tab(&t, |b| b.activate_entry(pos));
            }
        });
        let (w, t) = (Rc::downgrade(self), Rc::downgrade(&tab));
        tab.pane_sel.connect_selection_changed(move |_, _, _| {
            if let (Some(b), Some(t)) = (w.upgrade(), t.upgrade()) {
                b.with_tab(&t, |b| b.update_status());
            }
        });
        for i in 0..3 {
            let (w, t) = (Rc::downgrade(self), Rc::downgrade(&tab));
            tab.sort_buttons[i].connect_clicked(move |_| {
                if let (Some(b), Some(t)) = (w.upgrade(), t.upgrade()) {
                    b.activate_tab(&t);
                    b.click_sort(i);
                }
            });
        }
        // Middle-click on a folder opens it in a new tab.
        let middle = gtk::GestureClick::new();
        middle.set_button(gdk::BUTTON_MIDDLE);
        let (w, t) = (Rc::downgrade(self), Rc::downgrade(&tab));
        middle.connect_pressed(move |g, _, x, y| {
            let (Some(b), Some(t)) = (w.upgrade(), t.upgrade()) else {
                return;
            };
            let Some(view) = g.widget() else { return };
            if let Some(path) = b.with_tab(&t, |b| b.folder_at(&view, x, y)) {
                g.set_state(gtk::EventSequenceState::Claimed);
                b.open_in_new_tab(&path);
            }
        });
        tab.pane_view.add_controller(middle);
        self.connect_find();
        // The list and the thumbnail grid take the same keys, drags and
        // drops.
        let views: [gtk::Widget; 2] = [
            tab.pane_view.clone().upcast(),
            tab.grid_view.clone().upcast(),
        ];
        for v in &views {
            self.install_list_keys(v);
            self.install_drag_source(v);
            self.install_drop_targets(v);
        }
        let (w, t) = (Rc::downgrade(self), Rc::downgrade(&tab));
        tab.grid_view.connect_activate(move |_, pos| {
            if let (Some(b), Some(t)) = (w.upgrade(), t.upgrade()) {
                b.with_tab(&t, |b| b.activate_entry(pos));
            }
        });
        self.update_sort_buttons();
    }

    /// The folder at a point of the list (middle-click), if any.
    fn folder_at(&self, view: &gtk::Widget, x: f64, y: f64) -> Option<PathBuf> {
        let picked = view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        let row = std::iter::successors(Some(picked), |c| c.parent())
            .take_while(|c| c != view)
            .find(|c| c.has_css_class("tudi-row"))?;
        let tab = self.tab();
        let pos = tab.pane.bound_position(&row)?;
        let d = tab.pane.data();
        let &e = d.order.get(pos as usize)?;
        d.is_dir(e).then(|| d.path(e))
    }

    /// Restore the remembered tabs (first window, no path given) or start
    /// with one tab on `start`.
    fn init_tabs(self: &Rc<Self>, start: &Path, state: &WindowState, restore: bool) {
        let first = self.active.borrow().clone();
        self.with_tab(&first, |b| b.wire_tab());
        self.wire_tab_button(&first);
        self.rebuild_strip();
        self.strip.sides[0].shown.replace(Some(first.clone()));
        self.show_stage();
        let saved: Vec<PathBuf> = state.tabs.iter().map(PathBuf::from).collect();
        let active = state.active_tab.min(saved.len().saturating_sub(1));
        if restore && saved.len() > 1 && saved.get(active).is_some_and(|p| p == start) {
            first.pending.replace(Some(saved[0].clone()));
            first.update_title();
            // Each is inserted after the active (first) tab: last first.
            for p in saved[1..].iter().rev() {
                self.new_tab(p, false);
            }
            // Tabs on the right side, as saved.
            {
                let tabs = self.tabs.borrow();
                for &i in &state.right_tabs {
                    if let Some(t) = tabs.get(i) {
                        t.side.set(1);
                    }
                }
            }
            self.collapse_empty_side();
            self.rebuild_strip();
            let target = self.tabs.borrow()[active].clone();
            if active == 0
                && let Some(p) = first.pending.take()
            {
                self.with_tab(&first, |b| b.navigate(&p, true));
            }
            self.activate_tab(&target);
            self.show_stage();
        } else {
            self.with_tab(&first, |b| b.navigate(start, true));
        }
    }

    /// List-only shortcuts, so they do not steal keys from the path bar.
    fn install_list_keys(self: &Rc<Self>, target: &gtk::Widget) {
        let ctl = gtk::ShortcutController::new();
        let add = |accel: &str, f: Handler| {
            let w = Rc::downgrade(self);
            let action = gtk::CallbackAction::new(move |_, _| {
                if let Some(b) = w.upgrade() {
                    f(&b);
                }
                glib::Propagation::Stop
            });
            ctl.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(accel),
                Some(action),
            ));
        };
        add("<Control>c", Box::new(|b| b.copy_files()));
        add("<Control>x", Box::new(|b| b.cut_files()));
        add("<Control>v", Box::new(|b| b.paste()));
        add("<Control>a", Box::new(|b| b.select_all()));
        add("<Alt>Return", Box::new(|b| b.show_properties()));
        add("<Control><Shift>c", Box::new(|b| b.copy_paths()));
        add("Delete", Box::new(|b| b.trash_selected()));
        add("F2", Box::new(|b| b.rename_selected()));
        add("<Control>z", Box::new(|b| b.undo_last()));
        target.add_controller(ctl);

        // Backspace goes up only from the panes, not while editing the path.
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(b) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gdk::Key::BackSpace && mods.is_empty() {
                b.go_up();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::slash && mods.is_empty() {
                b.open_search();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape
                && mods.is_empty()
                && (b.tab().find.revealer.reveals_child() || b.tab().find.filter.borrow().is_some())
            {
                b.close_find(true);
                return glib::Propagation::Stop;
            }
            let plain = (mods - gdk::ModifierType::SHIFT_MASK).is_empty();
            if plain
                && let Some(c) = key.to_unicode()
                && b.type_ahead(c)
            {
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        target.add_controller(keys);
    }

    // --------------------------------------------------------- navigation

    /// Show `path` in the details list and reveal it in the tree.
    /// Right side shows the local tabs.
    pub(crate) fn show_local(&self) {
        self.view_stack.set_visible_child_name("local");
    }

    /// Right side shows the remote pane (the sidebar tree drives it).
    pub(crate) fn show_remote(&self) {
        self.view_stack.set_visible_child_name("remote");
        self.remote.set_collapsed(false);
    }

    /// F5 while the remote pane is shown: clear its cache and re-list.
    pub(crate) fn refresh_remote(&self) {
        if self.view_stack.visible_child_name().as_deref() == Some("remote") {
            self.remote.force_refresh();
        }
    }

    pub fn navigate(self: &Rc<Self>, path: &Path, push_history: bool) {
        self.show_local();
        let path = path.to_path_buf();
        if *self.tab().current.borrow() != path {
            // The find text and filter belong to the folder they were typed in.
            self.reset_find();
        }
        {
            let tab = self.tab();
            let mut cur = tab.current.borrow_mut();
            if push_history && !cur.as_os_str().is_empty() && *cur != path {
                self.tab().history.borrow_mut().push(cur.clone());
                self.tab().future.borrow_mut().clear();
            }
            *cur = path.clone();
        }
        let tab = self.tab();
        tab.pending.replace(None);
        let generation = self.next_generation();
        tab.generation.set(generation);
        tab.fetcher.replace(None);
        tab.update_title();
        let active = self.is_active(&tab);
        if active {
            self.end_tasks(Task::Details);
            self.end_tasks(Task::Listing);
            self.begin_task(Task::Listing);
            self.set_location(&path);
            self.window
                .set_title(Some(&format!("{} — tudi", crate::tabs::title_of(&path))));
            self.back.set_sensitive(!tab.history.borrow().is_empty());
            self.forward.set_sensitive(!tab.future.borrow().is_empty());
        }
        // The new listing is ordered with the current parameters.
        self.tab().resort_pending.set(false);
        self.tab().pane_error.replace(None);
        self.tab().visit_after_load.replace(None);
        self.worker.send(Job::ListPane {
            path: path.clone(),
            generation,
            spec: self.tab().spec.get(),
            show_hidden: self.show_hidden.get(),
            filter: self.tab().find.filter.borrow().clone(),
            select: self
                .tab()
                .select_after_load
                .borrow_mut()
                .take()
                .into_iter()
                .collect(),
        });
        if let Some(w) = &self.watcher {
            w.watch(WatchKey::Pane(tab.id), path.clone(), true);
        }
        if active {
            self.reveal_in_tree(path);
        }
    }

    pub(crate) fn go_back(self: &Rc<Self>) {
        let Some(prev) = self.tab().history.borrow_mut().pop() else {
            return;
        };
        self.tab()
            .future
            .borrow_mut()
            .push(self.tab().current.borrow().clone());
        self.navigate(&prev, false);
    }

    pub(crate) fn go_forward(self: &Rc<Self>) {
        let Some(next) = self.tab().future.borrow_mut().pop() else {
            return;
        };
        self.tab()
            .history
            .borrow_mut()
            .push(self.tab().current.borrow().clone());
        self.navigate(&next, false);
    }

    pub(crate) fn go_up(self: &Rc<Self>) {
        let cur = self.tab().current.borrow().clone();
        if let Some(parent) = cur.parent() {
            use std::os::unix::ffi::OsStrExt;
            *self.tab().select_after_load.borrow_mut() =
                cur.file_name().map(|n| n.as_bytes().to_vec());
            self.navigate(parent, true);
        }
    }

    fn focus_path(&self) {
        self.edit_location();
    }

    fn switch_pane_focus(&self) {
        let view = self.tab().view();
        if view.has_focus() || view.focus_child().is_some() {
            self.tree_view.grab_focus();
        } else {
            self.tab().view().grab_focus();
        }
    }

    pub(crate) fn toggle_hidden(self: &Rc<Self>) {
        self.show_hidden.set(!self.show_hidden.get());
        // The header button shows the state (its handler sees no change).
        self.hidden_toggle.set_active(self.show_hidden.get());
        // Remembered: the next window and session start the same way
        // (`[browse] show_hidden`, the settings switch's key).
        let on = self.show_hidden.get();
        if self.shared.config.borrow().browse.show_hidden != on {
            self.shared.config.borrow_mut().browse.show_hidden = on;
            self.shared.save_config();
        }
        // Every tab's list (hidden files are a window setting).
        let tabs: Vec<Rc<Tab>> = self.tabs.borrow().clone();
        for t in &tabs {
            self.with_tab(t, |b| b.request_sort());
        }
        let nodes: Vec<NodeId> = self.watched.borrow().iter().copied().collect();
        self.refresh_tree_nodes(&nodes);
    }

    pub(crate) fn activate_entry(self: &Rc<Self>, pos: u32) {
        let (path, is_dir) = {
            let tab = self.tab();
            let d = tab.pane.data();
            let Some(&entry) = d.order.get(pos as usize) else {
                return;
            };
            (d.path(entry), d.is_dir(entry))
        };
        if is_dir {
            self.navigate(&path, true);
            self.record_visit(&path);
        } else {
            open_default(&path, &self.window);
        }
    }

    // --------------------------------------------------------------- tree

    pub(crate) fn toggle_tree_row(self: &Rc<Self>, pos: usize) {
        let expanded = {
            let tree = self.tree.tree();
            match tree.rows().get(pos) {
                // An error row stands for its parent; ignore it.
                Some(r) if r.kind == tudi_core::tree::RowKind::Error => return,
                Some(r) => tree.node(r.node).is_expanded(),
                None => return,
            }
        };
        if expanded {
            self.collapse_tree_row(pos);
        } else {
            self.expand_tree_row(pos);
        }
    }

    pub(crate) fn expand_tree_row(self: &Rc<Self>, pos: usize) {
        let node = self.tree.tree().rows()[pos].node;
        let outcome = self.tree.update(Some(node), |t| {
            let e = t.expand(pos);
            let s = match &e {
                Expand::Spliced(s) => Some(*s),
                _ => None,
            };
            (e, s)
        });
        match outcome {
            Expand::NeedsListing(node) => self.list_tree_node(node),
            Expand::Spliced(_) => self.watch_tree_node(node),
            Expand::Nothing => {}
        }
    }

    fn watch_tree_node(&self, node: NodeId) {
        if let Some(w) = &self.watcher
            && self.watched.borrow_mut().insert(node)
        {
            w.watch(WatchKey::Tree(node), self.tree.tree().path(node), false);
        }
    }

    fn unwatch_tree_node(&self, node: NodeId) {
        if let Some(w) = &self.watcher
            && self.watched.borrow_mut().remove(&node)
        {
            w.unwatch(WatchKey::Tree(node));
        }
    }

    /// Re-list tree nodes (live update or hidden-files toggle).
    fn refresh_tree_nodes(&self, nodes: &[NodeId]) {
        for &node in nodes {
            self.worker.send(Job::ListTree {
                node,
                path: self.tree.tree().path(node),
                show_hidden: self.show_hidden.get(),
                refresh: true,
            });
        }
    }

    pub(crate) fn collapse_tree_row(&self, pos: usize) {
        let node = self.tree.tree().rows()[pos].node;
        self.tree.update(Some(node), |t| ((), t.collapse(pos)));
        self.unwatch_tree_node(node);
    }

    fn collapse_or_parent(self: &Rc<Self>, pos: usize) {
        let (expanded, parent) = {
            let tree = self.tree.tree();
            let n = tree.node(tree.rows()[pos].node);
            (n.is_expanded(), n.parent())
        };
        if expanded {
            self.collapse_tree_row(pos);
        } else if let Some(p) = parent {
            let row = self.tree.tree().row_of(p);
            if let Some(row) = row {
                self.tree_sel.set_selected(row as u32);
                self.tree_view
                    .scroll_to(row as u32, gtk::ListScrollFlags::FOCUS, None);
            }
        }
    }

    fn list_tree_node(&self, node: NodeId) {
        let path = self.tree.tree().path(node);
        self.worker.send(Job::ListTree {
            node,
            path,
            show_hidden: self.show_hidden.get(),
            refresh: false,
        });
    }

    /// Expand the tree down to `target` and select it, listing directories
    /// as needed (continues in [`Self::continue_reveal`]).
    pub(crate) fn reveal_in_tree(self: &Rc<Self>, target: PathBuf) {
        *self.reveal.borrow_mut() = Some(Reveal { target });
        self.continue_reveal();
    }

    /// Walk the tree towards `target`, expanding (and listing) folders on
    /// the way, and the target itself if `expand_target`.
    fn walk_to(self: &Rc<Self>, target: &Path, expand_target: bool) -> Walk {
        use tudi_core::tree::Children;
        // The root with the longest matching prefix.
        let Some((root_path, mut node)) = self
            .roots
            .borrow()
            .iter()
            .filter(|(p, _)| target.starts_with(p))
            .max_by_key(|(p, _)| p.as_os_str().len())
            .cloned()
        else {
            return Walk::Missing;
        };
        let rest: Vec<_> = target
            .strip_prefix(&root_path)
            .unwrap()
            .components()
            .map(|c| c.as_os_str().to_owned())
            .collect();
        for comp in rest {
            if !self.ensure_expanded(node) {
                return Walk::Missing;
            }
            let child = {
                let tree = self.tree.tree();
                match tree.node(node).children() {
                    Children::Loading => return Walk::Pending,
                    Children::Loaded(kids) => kids
                        .iter()
                        .copied()
                        .find(|&k| tree.node(k).name() == comp.as_os_str()),
                    _ => None,
                }
            };
            match child {
                Some(c) => node = c,
                // Hidden (and hidden files are off), deleted, or not listed.
                None => return Walk::Missing,
            }
        }
        if expand_target && !self.ensure_expanded(node) {
            return Walk::Missing;
        }
        Walk::Reached(node)
    }

    /// Expand `node` if it is collapsed. False if it is not visible.
    fn ensure_expanded(self: &Rc<Self>, node: NodeId) -> bool {
        if self.tree.tree().node(node).is_expanded() {
            return true;
        }
        let Some(row) = self.tree.tree().row_of(node) else {
            return false;
        };
        self.expand_tree_row(row);
        true
    }

    /// Advance the pending reveal and restored expansions after a listing.
    fn continue_reveal(self: &Rc<Self>) {
        let pending: Vec<PathBuf> = std::mem::take(&mut *self.expand_paths.borrow_mut());
        let still: Vec<PathBuf> = pending
            .into_iter()
            .filter(|p| matches!(self.walk_to(p, true), Walk::Pending))
            .collect();
        self.expand_paths.borrow_mut().extend(still);

        let Some(target) = self.reveal.borrow().as_ref().map(|r| r.target.clone()) else {
            return;
        };
        let found = match self.walk_to(&target, false) {
            Walk::Pending => return, // continues on the next tree reply
            Walk::Reached(node) => self.tree.tree().row_of(node),
            Walk::Missing => None,
        };
        self.reveal.replace(None);
        self.syncing.set(true);
        match found {
            Some(row) => {
                self.tree_sel.set_selected(row as u32);
                // Rows inserted in this turn are not measured yet, and a
                // reveal can insert hundreds: scroll after each of the next
                // frames' layout while ListView refines its row heights,
                // then put the row in the middle (tree rows are all the
                // same height), not at the edge where it barely shows.
                let frames = Cell::new(0);
                self.tree_view.add_tick_callback(move |v, _| {
                    let f = frames.get() + 1;
                    frames.set(f);
                    if f < 4 {
                        v.scroll_to(row as u32, gtk::ListScrollFlags::NONE, None);
                        return glib::ControlFlow::Continue;
                    }
                    let n = v.model().map_or(0, |m| m.n_items());
                    if let Some(adj) = v.vadjustment()
                        && n > 0
                    {
                        let h = adj.upper() / f64::from(n);
                        let top = h * row as f64 - (adj.page_size() - h) / 2.0;
                        adj.set_value(top.clamp(0.0, (adj.upper() - adj.page_size()).max(0.0)));
                    }
                    glib::ControlFlow::Break
                });
            }
            // Do not highlight an ancestor as if it were the current folder.
            None => self.tree_sel.set_selected(gtk::INVALID_LIST_POSITION),
        }
        self.syncing.set(false);
    }

    /// The list shows the listing of the current navigation.
    pub(crate) fn pane_settled(&self) -> bool {
        let tab = self.tab();
        let d = tab.pane.data();
        d.generation == self.tab().generation.get() && d.listing.is_some()
    }

    pub(crate) fn show_zoom(&self, level: u32) {
        // Replace the previous zoom toast instead of stacking them.
        if let Some(t) = self.zoom_toast.take() {
            t.dismiss();
        }
        let t = adw::Toast::new(&fill(&tr("Zoom {}%"), &[&level]));
        t.set_timeout(1);
        self.toasts.add_toast(t.clone());
        self.zoom_toast.replace(Some(t));
    }

    /// Put the sidebar divider where the remote section's state wants it.
    fn place_sidebar_split(&self, p: &gtk::Paned) {
        let h = p.height();
        if h <= 0 {
            return;
        }
        let pos = if self.remote.is_collapsed() {
            // As low as the heading allows.
            p.max_position()
        } else {
            (h - self.remote_height.get()).max(MIN_TREE_HEIGHT)
        };
        self.split_sync.set(true);
        p.set_position(pos);
        self.split_sync.set(false);
    }

    /// The sidebar divider moved: by a drag, or by GTK keeping the remote
    /// section's height while the window is resized.
    fn sidebar_split_dragged(&self, p: &gtk::Paned) {
        let h = p.height();
        if self.split_sync.get() || h <= 0 || !p.is_mapped() {
            return;
        }
        let (folded, unfolded) = self.remote.min_heights();
        let height = h - p.position();
        let step = split_step(self.remote.is_collapsed(), height, folded, unfolded);
        match step {
            SplitStep::Keep => {}
            SplitStep::Remember(height) => self.remote_height.set(height),
            // Folded but pulled up a little: back to the heading.
            SplitStep::Snap => self.place_sidebar_split(p),
            // Folding moves the divider down to the heading.
            SplitStep::Fold => self.remote.set_collapsed(true),
            SplitStep::Unfold => {
                if height >= MIN_REMOTE_HEIGHT {
                    self.remote_height.set(height);
                }
                // The pointer keeps the divider; only show the body.
                self.split_sync.set(true);
                self.remote.set_collapsed(false);
                self.split_sync.set(false);
            }
        }
    }

    /// Window state to remember: size, current folder, expanded folders.
    pub fn snapshot_state(&self) -> WindowState {
        let mut st = WindowState {
            zoom: crate::zoom::level(),
            tree_width: self.paned.borrow().as_ref().map_or(280, |p| p.position()),
            size_column: self.columns.size.get().unwrap_or(0),
            preview_width: self.preview_width(),
            preview_below: self.preview_below.get(),
            remote_height: self.remote_height.get(),
            remote_collapsed: self.remote.is_collapsed(),
            date_column: self.columns.date.get().unwrap_or(0),
            width: self.window.default_width(),
            height: self.window.default_height(),
            maximized: self.window.is_maximized(),
            ..Default::default()
        };
        // Expanded tree folders are not remembered across sessions.
        st.set_paths(&self.active.borrow().current.borrow(), &[]);
        let (tabs, active, right) = self.tab_paths();
        st.tabs = tabs
            .iter()
            .filter_map(|p| p.to_str().map(String::from))
            .collect();
        if st.tabs.len() == tabs.len() {
            st.active_tab = active;
            st.right_tabs = right;
        }
        st
    }

    // ----------------------------------------------------------- settings

    pub(crate) fn open_settings(self: &Rc<Self>) {
        let open = self.settings.borrow().as_ref().and_then(|s| s.upgrade());
        if open.is_some() {
            return;
        }
        let s = crate::settings::Settings::open(self);
        // The dialog's own handlers keep it alive; hold it strongly while
        // shown (dropped on close).
        self.settings_strong.replace(Some(s.clone()));
        self.settings.replace(Some(Rc::downgrade(&s)));
    }

    pub(crate) fn drop_settings(&self) {
        // Not inside the dialog's own signal emission.
        let s = self.settings_strong.take();
        glib::idle_add_local_once(move || drop(s));
    }

    /// Apply changed browsing settings (from the settings dialog).
    pub(crate) fn apply_browse(self: &Rc<Self>, browse: &tudi_core::config::Browse) {
        let mut spec = self.tab().spec.get();
        spec.dirs_first = browse.dirs_first;
        spec.key = match browse.sort {
            SortBy::Name => SortKey::Name,
            SortBy::Size => SortKey::Size,
            SortBy::Mtime => SortKey::Modified,
        };
        spec.descending = browse.sort != SortBy::Name;
        self.tab().spec.set(spec);
        self.update_sort_buttons();
        let pinyin = &crate::worker::PINYIN_SORT;
        if pinyin.swap(browse.pinyin_sort, std::sync::atomic::Ordering::Relaxed)
            != browse.pinyin_sort
        {
            // Name ranks are made when listing: list again.
            self.reload(None);
        } else if self.show_hidden.get() != browse.show_hidden {
            self.toggle_hidden();
        } else {
            self.request_sort();
        }
    }

    // ------------------------------------------------------------ history

    /// Record a deliberate visit of a folder (ADR-016) and refresh the bar.
    /// A visit of the folder the tab is still listing waits for the
    /// listing, so a folder that cannot be opened is never recorded.
    pub(crate) fn record_visit(&self, path: &Path) {
        let tab = self.tab();
        if *tab.current.borrow() == path {
            if tab.pane_error.borrow().is_some() {
                return;
            }
            let listed = {
                let d = tab.pane.data();
                d.generation == tab.generation.get() && d.dir == path
            };
            if !listed {
                tab.visit_after_load.replace(Some(path.to_path_buf()));
                return;
            }
        }
        self.record_visit_now(path);
    }

    fn record_visit_now(&self, path: &Path) {
        self.shared.history.visit(path.to_path_buf());
        self.shared.history.query(self.worker.reply_sender());
    }

    /// Record a visit if the folder is still shown after one second, so
    /// moving through the tree with the keyboard does not count.
    fn record_visit_after_dwell(self: &Rc<Self>, path: PathBuf) {
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
            if let Some(b) = w.upgrade()
                && *b.tab().current.borrow() == path
            {
                b.record_visit(&path);
            }
        });
    }

    // Test hooks for TUDI_DEV_SCRIPT.
    fn dev_sidebar(&self) -> Option<gtk::Paned> {
        self.tree_view
            .ancestor(gtk::Paned::static_type())
            .and_downcast()
    }

    /// `remotesplit`: the sidebar divider and the remote section's state.
    pub(crate) fn dev_sidebar_split(&self) -> String {
        let Some(p) = self.dev_sidebar() else {
            return "no sidebar".into();
        };
        let min = p
            .end_child()
            .map_or(0, |e| e.measure(gtk::Orientation::Vertical, -1).0);
        format!(
            "collapsed={} sidebar={} remote={} min={} remembered={}",
            self.remote.is_collapsed(),
            p.height(),
            p.end_child().map_or(0, |e| e.height()),
            min,
            self.remote_height.get()
        )
    }

    /// `remotedrag PX`: move the divider as a drag would, leaving the
    /// remote section `px` high.
    pub(crate) fn dev_drag_split(&self, px: i32) {
        if let Some(p) = self.dev_sidebar() {
            p.set_position(p.height() - px);
        }
    }

    /// `remotetoggle`: as a click on the section's heading.
    pub(crate) fn dev_toggle_remote(&self) {
        self.remote.set_collapsed(!self.remote.is_collapsed());
    }

    pub(crate) fn dev_bar_labels(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut c = self.bar_box.first_child();
        while let Some(w) = c {
            if !w.is_visible() {
                c = w.next_sibling();
                continue;
            }
            if w.is::<gtk::Separator>() {
                out.push("‖".into());
            } else if let Some(b) = w.downcast_ref::<gtk::Button>() {
                let label = b
                    .child()
                    .and_then(|bx| bx.last_child())
                    .and_downcast::<gtk::Label>()
                    .map(|l| l.text().to_string())
                    .unwrap_or_default();
                out.push(label);
            }
            c = w.next_sibling();
        }
        if self.bar_more.is_visible() {
            out.push(format!("[{}]", self.bar_more.label().unwrap_or_default()));
        }
        out
    }

    pub(crate) fn dev_set_tree_width(&self, w: i32) {
        if let Some(p) = &*self.paned.borrow() {
            p.set_position(w);
        }
    }

    // ------------------------------------------------------------- pane

    /// A column header was clicked: sort by it, or flip the direction.
    pub(crate) fn click_sort(&self, column: usize) {
        let key = [SortKey::Name, SortKey::Size, SortKey::Modified][column];
        let mut spec = self.tab().spec.get();
        if spec.key == key {
            spec.descending = !spec.descending;
        } else {
            spec.key = key;
            spec.descending = key != SortKey::Name;
        }
        self.tab().spec.set(spec);
        self.update_sort_buttons();
        self.request_sort();
    }

    pub(crate) fn request_sort(&self) {
        let tab = self.tab();
        let d = tab.pane.data();
        if d.listing.is_none() || d.generation != self.tab().generation.get() {
            // A newer listing is on its way, ordered with the old
            // parameters; its Sorted reply would also reject this one.
            self.tab().resort_pending.set(true);
        }
        let (Some(listing), Some(rank)) = (d.listing.clone(), d.rank.clone()) else {
            return;
        };
        // MetaTable is a flat Vec of small structs: this clone is a memcpy.
        self.worker.send(Job::Sort {
            generation: d.generation,
            listing,
            rank,
            metas: d.metas.clone(),
            spec: self.tab().spec.get(),
            show_hidden: self.show_hidden.get(),
            filter: self.tab().find.filter.borrow().clone(),
        });
    }

    fn update_sort_buttons(&self) {
        let spec = self.tab().spec.get();
        let labels = [tr("Name"), tr("Size"), tr("Modified")];
        let keys = [SortKey::Name, SortKey::Size, SortKey::Modified];
        for i in 0..3 {
            let arrow = if keys[i] != spec.key {
                ""
            } else if spec.descending {
                " ▾"
            } else {
                " ▴"
            };
            if let Some(l) = self.tab().sort_buttons[i]
                .child()
                .and_downcast::<gtk::Label>()
            {
                l.set_text(&format!("{}{arrow}", labels[i]));
            }
        }
    }

    /// Bound rows queued entries in `tab.wanted`: forward them to the
    /// metadata fetcher once, after this frame's binds (an idle runs after
    /// the frame). Called by the first bind that queues one; nothing runs
    /// per frame while the list is still (ADR-038).
    pub(crate) fn schedule_prioritize(&self, tab: &Rc<Tab>) {
        if tab.wanted_scheduled.replace(true) {
            return;
        }
        let t = Rc::downgrade(tab);
        glib::idle_add_local_once(move || {
            let Some(t) = t.upgrade() else { return };
            t.wanted_scheduled.set(false);
            let wanted = std::mem::take(&mut *t.wanted.borrow_mut());
            if let Some(f) = &*t.fetcher.borrow() {
                f.prioritize(&wanted);
            }
        });
    }

    pub(crate) fn selected_entries(&self) -> Vec<u32> {
        let tab = self.tab();
        let d = tab.pane.data();
        let bits = self.tab().pane_sel.selection();
        let mut out = Vec::with_capacity(bits.size() as usize);
        if let Some((mut it, first)) = gtk::BitsetIter::init_first(&bits) {
            let mut p = first;
            loop {
                if let Some(&e) = d.order.get(p as usize) {
                    out.push(e);
                }
                match it.next() {
                    Some(n) => p = n,
                    None => break,
                }
            }
        }
        out
    }

    fn select_entries(&self, entries: &[u32]) {
        let tab = self.tab();
        let d = tab.pane.data();
        let bits = gtk::Bitset::new_empty();
        for &e in entries {
            if let Some(&p) = d.pos_of.get(e as usize)
                && p != u32::MAX
            {
                bits.add(p);
            }
        }
        drop(d);
        let n = self.tab().pane.n_items();
        self.tab()
            .pane_sel
            .set_selection(&bits, &gtk::Bitset::new_range(0, n));
    }

    pub(crate) fn update_status(&self) {
        // The status bar is the active tab's.
        if !self.is_active(&self.tab()) {
            return;
        }
        self.update_view_toggle();
        self.update_preview();
        let mut text = self.activity_text();
        if let Some(e) = self.tab().pane_error.borrow().as_deref() {
            text.push_str(e);
            self.status.set_text(&text);
            return;
        }
        let tab = self.tab();
        let d = tab.pane.data();
        let (files, dirs) = (u64::from(d.files), u64::from(d.dirs));
        text += &fill(&ntr("{} file", "{} files", files), &[&fmt_count(files)]);
        text.push_str(", ");
        text.push_str(&fill(
            &ntr("{} folder", "{} folders", dirs),
            &[&fmt_count(dirs)],
        ));
        if let Some(f) = self.tab().find.filter.borrow().as_deref() {
            text.push_str(" · ");
            text.push_str(&fill(&tr("filtered by “{}”"), &[&f]));
        }
        if let Some(size) = self.tab().folder_size.get() {
            text.push_str(" · ");
            text.push_str(&crate::format::size(size));
        }
        if let Some(free) = self.tab().free_space.get() {
            text.push_str(" · ");
            text.push_str(&fill(&tr("{} free"), &[&crate::format::size(free)]));
        }
        let selected = self.tab().pane_sel.selection().size();
        if selected > 0 {
            text.push_str(" · ");
            text.push_str(&fill(&tr("{} selected"), &[&fmt_count(selected)]));
            if selected <= STATUS_SIZE_LIMIT {
                drop(d);
                let entries = self.selected_entries();
                let tab = self.tab();
                let d = tab.pane.data();
                let mut total = 0u64;
                let mut known = true;
                for e in entries {
                    let m = d.metas.get(e as usize);
                    if d.is_dir(e) {
                        continue;
                    }
                    if m.status == MetaStatus::Ok {
                        total += m.size;
                    } else {
                        known = false;
                    }
                }
                if known && total > 0 {
                    text.push_str(&format!(" ({})", crate::format::size(total)));
                }
            }
        }
        self.status.set_text(&text);
    }

    // ------------------------------------------------------------ replies

    fn spawn_reply_loop(self: &Rc<Self>, replies: async_channel::Receiver<Reply>) {
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(reply) = replies.recv().await {
                let Some(b) = w.upgrade() else { break };
                b.handle(reply);
                // Coalesce whatever else is already queued (≤ 1 batch of
                // work per main-loop turn).
                while let Ok(reply) = replies.try_recv() {
                    b.handle(reply);
                }
            }
        });
    }

    fn handle(self: &Rc<Self>, reply: Reply) {
        // Replies about one tab's list are handled with that tab as
        // `tab()`; stale ones (closed tab, older listing) find no tab.
        let tab = match &reply {
            Reply::Pane(p) => Some(self.tab_of_generation(p.generation)),
            Reply::PaneError { generation, .. } | Reply::Sorted { generation, .. } => {
                Some(self.tab_of_generation(*generation))
            }
            Reply::Meta(batch) => Some(self.tab_of_generation(batch.generation)),
            Reply::FolderSize { generation, .. } => Some(self.tab_of_size(*generation)),
            Reply::Changed(_)
            | Reply::Tree { .. }
            | Reply::Search { .. }
            | Reply::Recent { .. }
            | Reply::History(_) => None,
        };
        match tab {
            Some(Some(t)) => self.with_tab(&t, |b| b.handle_for_tab(reply)),
            Some(None) => {}
            None => self.handle_window(reply),
        }
    }

    fn handle_for_tab(self: &Rc<Self>, reply: Reply) {
        let active = self.is_active(&self.tab());
        match reply {
            Reply::Pane(p) => {
                if p.generation != self.tab().generation.get() {
                    return;
                }
                if active {
                    self.end_tasks(Task::Listing);
                    self.end_tasks(Task::Details);
                    self.begin_task(Task::Details);
                }
                let first: Vec<u32> = p.order.order.iter().take(FIRST_SCREEN).copied().collect();
                let listing = p.listing.clone();
                // Same generation: `current` is the folder that was listed.
                let dir = self.tab().current.borrow().clone();
                self.tab().pane.set_listing(
                    p.generation,
                    dir,
                    p.listing,
                    p.rank,
                    p.order,
                    self.tab().spec.get(),
                );
                self.tab().fetcher.replace(Some(MetaFetcher::start(
                    listing,
                    &first,
                    META_WORKERS,
                    self.worker.meta_sink(),
                )));
                self.after_order_change(Vec::new(), p.select);
                if self.tab().resort_pending.take() {
                    self.request_sort();
                }
                self.start_folder_size(p.generation);
                let visit = self.tab().visit_after_load.take();
                if let Some(v) = visit
                    && v == *self.tab().current.borrow()
                {
                    self.record_visit_now(&v);
                }
            }
            Reply::FolderSize {
                generation,
                size,
                available,
                done,
            } => {
                if generation == self.tab().size_gen.get() {
                    if done && active {
                        self.end_tasks(Task::FolderSize);
                    }
                    self.tab().folder_size.set(size);
                    self.tab().free_space.set(available);
                    self.update_status();
                }
            }
            Reply::PaneError { generation, error } => {
                if generation != self.tab().generation.get() {
                    return;
                }
                self.tab().pane.clear(generation);
                self.tab().visit_after_load.replace(None);
                self.tab().resort_pending.set(false);
                self.tab().find.cancel_focus_after_sort();
                // Stored, not written to the label: any later status update
                // (a task's delayed display, selection) would replace it.
                self.tab().pane_error.replace(Some(error.to_string()));
                if active {
                    self.end_tasks(Task::Listing);
                }
                self.update_status();
            }
            Reply::Sorted { generation, order } => {
                let keep = self.selected_entries();
                if self
                    .tab()
                    .pane
                    .set_order(generation, order, self.tab().spec.get())
                {
                    self.after_order_change(keep, Vec::new());
                    self.after_find_sort();
                }
            }
            Reply::Meta(batch) => {
                if self.tab().pane.apply_meta(&batch) {
                    self.request_sort();
                }
                if active && batch.complete && batch.generation == self.tab().pane.data().generation
                {
                    self.end_tasks(Task::Details);
                }
                if batch.complete {
                    // Free accuracy for the search index: what the user
                    // looks at is always current there.
                    let tab = self.tab();
                    let d = tab.pane.data();
                    if d.generation == batch.generation
                        && let Some(l) = d.listing.clone()
                    {
                        // MetaTable is a flat Vec: this clone is a memcpy.
                        self.search_client.hint(
                            self.tab().current.borrow().clone(),
                            l,
                            d.metas.clone(),
                        );
                    }
                }
                if batch.complete || self.tab().pane_sel.selection().size() > 0 {
                    self.update_status();
                }
            }
            _ => {}
        }
    }

    fn handle_window(self: &Rc<Self>, reply: Reply) {
        match reply {
            Reply::Tree {
                node,
                refresh,
                result,
            } => {
                let ok = result.is_ok();
                self.tree.update(Some(node), |t| {
                    let s = if refresh {
                        t.refresh_children(node, result)
                    } else {
                        t.set_children(node, result)
                    };
                    ((), s)
                });
                if ok && self.tree.tree().node(node).is_expanded() {
                    self.watch_tree_node(node);
                }
                self.continue_reveal();
            }
            Reply::Search {
                id,
                items,
                partial,
                error,
            } => self.search_results(id, items, partial, error),
            Reply::Recent {
                id,
                items,
                since,
                partial,
                error,
            } => self.recent_results(id, items, since, partial, error),
            Reply::History(snap) => {
                *self.hist.borrow_mut() = snap;
                self.rebuild_bar();
                let dialog = self.settings.borrow().as_ref().and_then(|w| w.upgrade());
                if let Some(d) = dialog {
                    d.refresh_exclusions(&self.hist.borrow());
                }
            }
            Reply::Changed(keys) => {
                let mut tree_nodes = Vec::new();
                for k in keys {
                    match k {
                        WatchKey::Pane(id) => {
                            if let Some(t) = self.tab_by_id(id) {
                                self.with_tab(&t, |b| b.live_reload_pane());
                            }
                        }
                        WatchKey::Tree(n) => tree_nodes.push(n),
                    }
                }
                self.refresh_tree_nodes(&tree_nodes);
            }
            _ => {}
        }
    }

    /// Lazily compute the total size of a newly shown folder (live reloads
    /// of the same folder keep the last value).
    fn start_folder_size(self: &Rc<Self>, generation: u64) {
        let cur = self.tab().current.borrow().clone();
        if *self.tab().size_for.borrow() == cur {
            return;
        }
        if let Some(c) = self.tab().size_cancel.take() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.tab().folder_size.set(None);
        if self.is_active(&self.tab()) {
            self.end_tasks(Task::FolderSize);
            self.begin_task(Task::FolderSize);
        }
        *self.tab().size_for.borrow_mut() = cur.clone();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.tab().size_cancel.replace(Some(cancel.clone()));
        self.tab().size_gen.set(generation);
        self.worker.folder_size(cur, generation, cancel);
    }

    /// Re-list the current folder after it changed on disk, keeping the
    /// selection (by name) and the scroll position.
    fn live_reload_pane(self: &Rc<Self>) {
        // Changed images get new thumbnails.
        self.thumbs.forget_dir(&self.tab().current.borrow());
        let selected = self.selected_entries();
        let select = if selected.len() <= KEEP_SELECTION_LIMIT {
            let tab = self.tab();
            let d = tab.pane.data();
            selected.iter().map(|&e| d.name(e).to_vec()).collect()
        } else {
            Vec::new()
        };
        self.tab()
            .keep_scroll
            .set(Some(self.tab().pane_scroll.vadjustment().value()));
        let generation = self.next_generation();
        self.tab().generation.set(generation);
        if self.is_active(&self.tab()) {
            self.end_tasks(Task::Listing);
            self.begin_task(Task::Listing);
        }
        // The new listing is ordered with the current parameters.
        self.tab().resort_pending.set(false);
        self.tab().pane_error.replace(None);
        self.worker.send(Job::ListPane {
            path: self.tab().current.borrow().clone(),
            generation,
            spec: self.tab().spec.get(),
            show_hidden: self.show_hidden.get(),
            filter: self.tab().find.filter.borrow().clone(),
            select,
        });
    }

    /// Restore selection after the rows were replaced: the given entries,
    /// or the rows at `select` (focusing the first unless the scroll
    /// position is being kept).
    fn after_order_change(&self, keep: Vec<u32>, select: Vec<u32>) {
        let scroll = self.tab().keep_scroll.take();
        if !select.is_empty() {
            let bits = gtk::Bitset::new_empty();
            for &p in &select {
                bits.add(p);
            }
            self.tab()
                .pane_sel
                .set_selection(&bits, &gtk::Bitset::new_range(0, self.tab().pane.n_items()));
            if scroll.is_none() {
                self.tab().scroll_to(select[0], gtk::ListScrollFlags::FOCUS);
            }
        } else if !keep.is_empty() {
            self.select_entries(&keep);
        } else {
            // Items are positions: a selection left from the previous order
            // would point at other entries.
            self.tab().pane_sel.unselect_all();
            if scroll.is_none() {
                self.tab().pane_scroll.vadjustment().set_value(0.0);
            }
        }
        if let Some(v) = scroll {
            // Wait for the new rows' layout before restoring the position.
            let sw = self.tab().pane_scroll.downgrade();
            let frames = Cell::new(0);
            self.tab().pane_scroll.add_tick_callback(move |_, _| {
                if let Some(sw) = sw.upgrade() {
                    sw.vadjustment().set_value(v);
                }
                frames.set(frames.get() + 1);
                if frames.get() < 2 {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            });
        }
        self.update_status();
    }
}

impl Browser {
    /// Ctrl+2 / Ctrl+1: show the active tab as thumbnails or as the list.
    pub(crate) fn set_thumbnails(self: &Rc<Self>, on: bool) {
        let tab = self.tab();
        if tab.thumbs_mode.replace(on) == on {
            return;
        }
        let had_focus = {
            let v = if on {
                tab.pane_view.clone().upcast::<gtk::Widget>()
            } else {
                tab.grid_view.clone().upcast()
            };
            v.has_focus() || v.focus_child().is_some()
        };
        let v = tab.view();
        tab.grid_view.set_model(on.then_some(&tab.pane_sel));
        tab.pane_scroll.set_child(Some(&v));
        // The column header sorts both views but its columns are the
        // list's.
        if let Some(h) = tab.sort_buttons[0].parent() {
            h.set_visible(!on);
        }
        tab.refresh_grid(&self.thumbs);
        if let Some(row) = self.focused_row() {
            tab.scroll_to(row as u32, gtk::ListScrollFlags::FOCUS);
        } else if had_focus || on {
            v.grab_focus();
        }
        self.update_view_toggle();
    }

    /// The switch shows while the folder has images (or thumbnails are on).
    pub(crate) fn update_view_toggle(&self) {
        let tab = self.active.borrow().clone();
        let on = tab.thumbs_mode.get();
        let images = tab.pane.data().images;
        self.view_toggle.set_visible(on || images > 0);
        let (icon, tip) = if on {
            ("view-list-symbolic", tr("List (Ctrl+1)"))
        } else {
            ("view-grid-symbolic", tr("Thumbnails (Ctrl+2)"))
        };
        self.view_toggle.set_icon_name(icon);
        self.view_toggle.set_tooltip_text(Some(&tip));
    }

    /// Thumbnails arrive from the loader threads: keep them and refill the
    /// grids that show them.
    fn spawn_thumb_loop(self: &Rc<Self>, rx: async_channel::Receiver<crate::thumbs::Loaded>) {
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(first) = rx.recv().await {
                let Some(b) = w.upgrade() else { break };
                b.thumbs.store(first);
                // Refill once for everything already queued.
                while let Ok(more) = rx.try_recv() {
                    b.thumbs.store(more);
                }
                for t in b.tabs.borrow().iter() {
                    t.refresh_grid(&b.thumbs);
                }
            }
        });
    }
}

pub(crate) fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Open a file with its default application, asynchronously (GIO looks up
/// the content type off the main thread).
pub(crate) fn open_default(path: &Path, window: &adw::ApplicationWindow) {
    let uri = gio::File::for_path(path).uri();
    let ctx = gtk::prelude::WidgetExt::display(window).app_launch_context();
    crate::renderer::clean_context(&ctx);
    glib::spawn_future_local(async move {
        if let Err(e) = gio::AppInfo::launch_default_for_uri_future(&uri, Some(&ctx)).await {
            tracing::warn!("cannot open {uri}: {e}");
        }
    });
}

/// The remote section is never remembered or unfolded smaller than this.
const MIN_REMOTE_HEIGHT: i32 = 120;
/// The local tree keeps at least this much when the remote section unfolds.
const MIN_TREE_HEIGHT: i32 = 60;
/// Drag the folded section this far above its unfolded minimum to unfold.
const UNFOLD_DRAG: i32 = 24;
/// A folded section this much taller than its heading (the divider's
/// handle) is left alone.
const SNAP_SLACK: i32 = 8;
/// Drag the unfolded section to within this of its minimum to fold.
const FOLD_DRAG: i32 = 8;

/// What a move of the sidebar divider does to the remote section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitStep {
    Keep,
    /// Unfolded and resized: remember this height.
    Remember(i32),
    /// Folded but taller than its heading: move the divider back.
    Snap,
    Fold,
    Unfold,
}

/// `height`: the remote section's height after the divider moved;
/// `folded`, `unfolded`: its minimum height with only the heading and with
/// the bucket tree shown. The gap between the two thresholds keeps a drag
/// from folding and unfolding in turn.
fn split_step(collapsed: bool, height: i32, folded: i32, unfolded: i32) -> SplitStep {
    if collapsed {
        if height >= unfolded + UNFOLD_DRAG {
            SplitStep::Unfold
        } else if height > folded + SNAP_SLACK {
            SplitStep::Snap
        } else {
            SplitStep::Keep
        }
    } else if height <= unfolded + FOLD_DRAG {
        SplitStep::Fold
    } else if height >= MIN_REMOTE_HEIGHT {
        SplitStep::Remember(height)
    } else {
        SplitStep::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Measured in a headless session: heading 34 px, with the tree 93 px.
    const FOLDED: i32 = 34;
    const UNFOLDED: i32 = 93;

    fn step(collapsed: bool, height: i32) -> SplitStep {
        split_step(collapsed, height, FOLDED, UNFOLDED)
    }

    #[test]
    fn folded_section_unfolds_only_on_a_real_pull() {
        assert_eq!(step(true, FOLDED), SplitStep::Keep);
        assert_eq!(step(true, FOLDED + SNAP_SLACK), SplitStep::Keep);
        assert_eq!(step(true, FOLDED + SNAP_SLACK + 1), SplitStep::Snap);
        assert_eq!(step(true, UNFOLDED + UNFOLD_DRAG - 1), SplitStep::Snap);
        assert_eq!(step(true, UNFOLDED + UNFOLD_DRAG), SplitStep::Unfold);
    }

    #[test]
    fn unfolded_section_remembers_its_height_and_folds_at_the_bottom() {
        assert_eq!(step(false, 300), SplitStep::Remember(300));
        assert_eq!(step(false, MIN_REMOTE_HEIGHT - 1), SplitStep::Keep);
        assert_eq!(step(false, UNFOLDED + FOLD_DRAG), SplitStep::Fold);
        // GTK clamps the divider to the minimum: folds.
        assert_eq!(step(false, UNFOLDED), SplitStep::Fold);
    }

    #[test]
    fn no_flapping_between_fold_and_unfold() {
        // Every height that unfolds a folded section keeps it unfolded,
        // and every height that folds an unfolded one keeps it folded.
        for h in 0..600 {
            if step(true, h) == SplitStep::Unfold {
                assert_ne!(step(false, h), SplitStep::Fold, "{h}");
            }
            if step(false, h) == SplitStep::Fold {
                assert_ne!(step(true, h), SplitStep::Unfold, "{h}");
            }
        }
    }
}
