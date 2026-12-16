//! The details list (right pane): a custom `gio::ListModel` over the sorted
//! entry indices of one listing (PLAN §5.3), and its `ListView`.
//!
//! Metadata arrives in batches after the rows are shown. Instead of
//! `items-changed` (which would drop the selection), the model tracks which
//! row widget is bound to which position and refills those widgets directly.
//!
//! Items are *positions*, not entries: a row object stands for "row i", and
//! the entry shown there is `order[i]`, looked up at bind time. A new order
//! (sorting, hidden files, another folder) therefore changes no items except
//! a tail when the row count changes; the bound widgets are refilled in
//! place. Replacing all items instead would make GTK destroy and recreate
//! its ~200 cached row widgets (measured: ~205 `setup` calls per re-sort).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib, pango};
use tudi_core::listing::meta::{MetaBatch, MetaStatus, MetaTable};
use tudi_core::listing::sort::{NameRank, SortKey, SortSpec};
use tudi_core::listing::{Kind, Listing};

use crate::format;
use crate::i18n::tr;
use crate::worker::Order;

// ---------------------------------------------------------------- row object

mod row_imp {
    use super::*;

    #[derive(Default)]
    pub struct PaneRow {
        pub position: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PaneRow {
        const NAME: &'static str = "TudiPaneRow";
        type Type = super::PaneRow;
    }

    impl ObjectImpl for PaneRow {}
}

glib::wrapper! {
    /// One row of the details list: just its position.
    pub struct PaneRow(ObjectSubclass<row_imp::PaneRow>);
}

impl PaneRow {
    fn new(position: u32) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().position.set(position);
        obj
    }

    pub fn position(&self) -> u32 {
        self.imp().position.get()
    }
}

// --------------------------------------------------------------------- model

/// Everything the pane shows for the current directory.
#[derive(Default)]
pub struct PaneData {
    pub generation: u64,
    /// The folder the rows were listed from. While a new folder is being
    /// listed the tab's `current` already names it but the rows are still
    /// the old folder's, so paths of rows are built from this.
    pub dir: PathBuf,
    pub listing: Option<Arc<Listing>>,
    pub rank: Option<Arc<NameRank>>,
    pub order: Vec<u32>,
    pub pos_of: Vec<u32>,
    pub metas: MetaTable,
    pub spec: SortSpec,
    pub meta_complete: bool,
    /// Shown folders and other entries.
    pub dirs: u32,
    pub files: u32,
    /// Shown image files.
    pub images: u32,
    /// Unknown entry types were resolved since the order was computed.
    pub resort_pending: bool,
}

impl PaneData {
    pub fn kind(&self, entry: u32) -> Kind {
        let l = self.listing.as_ref().expect("listing");
        self.metas.kind(l, entry as usize)
    }

    pub fn name(&self, entry: u32) -> &[u8] {
        self.listing.as_ref().expect("listing").name(entry as usize)
    }

    /// Absolute path of an entry.
    pub fn path(&self, entry: u32) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        self.dir.join(std::ffi::OsStr::from_bytes(self.name(entry)))
    }

    pub fn is_dir(&self, entry: u32) -> bool {
        self.kind(entry) == Kind::Dir
    }
}

mod model_imp {
    use super::*;

    #[derive(Default)]
    pub struct PaneModel {
        pub data: RefCell<PaneData>,
        pub live: RefCell<HashMap<u32, glib::WeakRef<PaneRow>>>,
        /// Row widgets currently bound, by position.
        pub bound: RefCell<HashMap<u32, glib::WeakRef<gtk::Box>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PaneModel {
        const NAME: &'static str = "TudiPaneModel";
        type Type = super::PaneModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for PaneModel {}

    impl ListModelImpl for PaneModel {
        fn item_type(&self) -> glib::Type {
            PaneRow::static_type()
        }

        fn n_items(&self) -> u32 {
            self.data.borrow().order.len() as u32
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            if position as usize >= self.data.borrow().order.len() {
                return None;
            }
            let mut live = self.live.borrow_mut();
            if let Some(obj) = live.get(&position).and_then(|w| w.upgrade()) {
                return Some(obj.upcast());
            }
            // GTK holds only visible items plus a margin; prune dead weak
            // refs when the cache grows.
            if live.len() > 2048 {
                live.retain(|_, w| w.upgrade().is_some());
            }
            let obj = PaneRow::new(position);
            live.insert(position, obj.downgrade());
            Some(obj.upcast())
        }
    }
}

glib::wrapper! {
    pub struct PaneModel(ObjectSubclass<model_imp::PaneModel>)
        @implements gio::ListModel;
}

impl Default for PaneModel {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl PaneModel {
    pub fn data(&self) -> std::cell::Ref<'_, PaneData> {
        self.imp().data.borrow()
    }

    /// Show a new directory (replaces all rows).
    pub fn set_listing(
        &self,
        generation: u64,
        dir: PathBuf,
        listing: Arc<Listing>,
        rank: Arc<NameRank>,
        order: Order,
        spec: SortSpec,
    ) {
        let removed = self.n_items();
        {
            let mut d = self.imp().data.borrow_mut();
            d.dir = dir;
            d.metas = MetaTable::new(listing.len());
            d.generation = generation;
            d.listing = Some(listing);
            d.rank = Some(rank);
            d.order = order.order;
            d.pos_of = order.pos_of;
            d.dirs = order.dirs;
            d.files = order.files;
            d.images = order.images;
            d.spec = spec;
            d.meta_complete = false;
            d.resort_pending = false;
        }
        self.reshape(removed);
    }

    /// Show nothing (e.g. the directory could not be listed).
    pub fn clear(&self, generation: u64) {
        let removed = self.n_items();
        *self.imp().data.borrow_mut() = PaneData {
            generation,
            ..Default::default()
        };
        self.reshape(removed);
    }

    /// Replace the order (same listing). Returns false if stale.
    pub fn set_order(&self, generation: u64, order: Order, spec: SortSpec) -> bool {
        let removed = self.n_items();
        {
            let mut d = self.imp().data.borrow_mut();
            if d.generation != generation {
                return false;
            }
            d.order = order.order;
            d.pos_of = order.pos_of;
            d.dirs = order.dirs;
            d.files = order.files;
            d.images = order.images;
            d.spec = spec;
            d.resort_pending = false;
        }
        self.reshape(removed);
        true
    }

    /// The rows now show a new order. Only a changed row count is reported
    /// to GTK (as a change at the tail); bound widgets are refilled.
    fn reshape(&self, old_len: u32) {
        let new_len = self.n_items();
        let common = old_len.min(new_len);
        if old_len != new_len {
            self.items_changed(common, old_len - common, new_len - common);
        }
        let rows: Vec<(u32, gtk::Box)> = self
            .imp()
            .bound
            .borrow()
            .iter()
            .filter(|&(&pos, _)| pos < common)
            .filter_map(|(&pos, w)| Some((pos, w.upgrade()?)))
            .collect();
        for (pos, row) in rows {
            fill(&row, self, pos);
        }
    }

    /// Apply a metadata batch and refresh bound rows it touches. Returns
    /// whether a re-sort is due: once metadata is complete, if unknown types
    /// were resolved or the order depends on size/time.
    pub fn apply_meta(&self, batch: &MetaBatch) -> bool {
        let resort = {
            let mut d = self.imp().data.borrow_mut();
            if d.generation != batch.generation {
                return false;
            }
            let Some(listing) = d.listing.clone() else {
                return false;
            };
            if d.metas.apply(&listing, batch) {
                d.resort_pending = true;
            }
            if batch.complete {
                d.meta_complete = true;
            }
            batch.complete && (d.resort_pending || d.spec.key != SortKey::Name)
        };
        let rows: Vec<(u32, gtk::Box)> = {
            let bound = self.imp().bound.borrow();
            let d = self.data();
            batch
                .items
                .iter()
                .filter_map(|&(e, _)| {
                    let pos = *d.pos_of.get(e as usize)?;
                    Some((pos, bound.get(&pos)?.upgrade()?))
                })
                .collect()
        };
        for (pos, row) in rows {
            fill(&row, self, pos);
        }
        resort
    }
}

// ---------------------------------------------------------------------- view

const COL_SIZE_CHARS: i32 = 9;
const COL_DATE_CHARS: i32 = 11;
/// Narrowest and widest a dragged column gets, in pixels.
const COL_MIN: i32 = 24;
const COL_MAX: i32 = 800;

/// Widths of the size and date columns in pixels, set by dragging the
/// handles in the column header; `None` is the default width in characters
/// (which follows the zoom). The name column takes the rest. Shared by the
/// header and the rows (applied to a row when it is bound).
#[derive(Default)]
pub struct Columns {
    pub size: Cell<Option<i32>>,
    pub date: Cell<Option<i32>>,
}

/// Give a size or date label (row or header) its column width.
fn apply_width(label: &gtk::Label, px: Option<i32>, chars: i32) {
    match px {
        Some(px) => {
            // Narrow natural width, so the size request is the width.
            label.set_width_chars(-1);
            label.set_max_width_chars(1);
            label.set_ellipsize(pango::EllipsizeMode::End);
            label.set_size_request(px, -1);
        }
        None => {
            label.set_width_chars(chars);
            label.set_max_width_chars(-1);
            label.set_ellipsize(pango::EllipsizeMode::None);
            label.set_size_request(-1, -1);
        }
    }
}

/// Columns hidden from the right because the list is too narrow: 0 none,
/// 1 the date, 2 the date and the size (per tab).
pub type Hidden = Rc<Cell<u8>>;

fn apply_row_widths(row: &gtk::Box, cols: &Columns, hidden: &Cell<u8>) {
    let p = parts(row);
    apply_width(&p.size, cols.size.get(), COL_SIZE_CHARS);
    apply_width(&p.date, cols.date.get(), COL_DATE_CHARS);
    p.date.set_visible(hidden.get() < 1);
    p.size.set_visible(hidden.get() < 2);
}

/// What a row has besides its columns: padding, icon and its gap, room
/// for the scrollbar.
const ROW_FIXED: i32 = 12 + 16 + 8 + 12 + 14;
/// Narrowest the name column gets before columns are hidden, in pixels.
const NAME_MIN: i32 = 180;
/// Widest a double-click makes a column (fit to its content).
const COL_AUTO_MAX: i32 = 280;

/// A column's width in pixels: the dragged one, or the default in
/// characters measured in `label`'s font.
fn column_px(label: &gtk::Label, px: Option<i32>, chars: i32) -> i32 {
    px.unwrap_or_else(|| {
        label
            .create_pango_layout(Some(&"0".repeat(chars as usize)))
            .pixel_size()
            .0
    })
}

/// How many columns to hide so the name keeps [`NAME_MIN`] in `width`.
fn columns_to_hide(width: i32, fixed: i32, size: i32, date: i32) -> u8 {
    // Each shown column also takes its 8 px gap.
    let room = width - fixed - NAME_MIN;
    if room >= size + date + 16 {
        0
    } else if room >= size + 8 {
        1
    } else {
        2
    }
}

/// The column header: its box, the three sort buttons, and `fit`, which
/// hides columns that do not fit in `width` and re-applies widths.
pub struct Header {
    pub widget: gtk::Box,
    pub buttons: [gtk::Button; 3],
    pub fit: Rc<dyn Fn(i32)>,
}

fn fixed_label(chars: i32) -> gtk::Label {
    let l = gtk::Label::new(None);
    l.set_xalign(1.0);
    l.set_width_chars(chars);
    l.set_max_width_chars(chars);
    l.add_css_class("dim-label");
    l.add_css_class("numeric");
    l.add_css_class("tudi-col");
    l
}

/// Row widget: icon, name, size, modified.
/// Marks a row widget (to tell rows from the list's empty space).
const ROW_CLASS: &str = "tudi-row";

fn row_widget() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class(ROW_CLASS);
    let icon = crate::icons::FileIcon::default();
    let name = gtk::Label::new(None);
    name.set_xalign(0.0);
    name.set_hexpand(true);
    name.set_ellipsize(pango::EllipsizeMode::Middle);
    row.append(&icon);
    row.append(&name);
    row.append(&fixed_label(COL_SIZE_CHARS));
    row.append(&fixed_label(COL_DATE_CHARS));
    row
}

struct RowParts {
    icon: crate::icons::FileIcon,
    name: gtk::Label,
    size: gtk::Label,
    date: gtk::Label,
}

fn parts(row: &gtk::Box) -> RowParts {
    let icon = row
        .first_child()
        .and_downcast::<crate::icons::FileIcon>()
        .unwrap();
    let name = icon.next_sibling().and_downcast::<gtk::Label>().unwrap();
    let size = name.next_sibling().and_downcast::<gtk::Label>().unwrap();
    let date = size.next_sibling().and_downcast::<gtk::Label>().unwrap();
    RowParts {
        icon,
        name,
        size,
        date,
    }
}

thread_local! {
    static NOW: RefCell<Option<(std::time::Instant, glib::DateTime)>> = const { RefCell::new(None) };
}

/// Local "now", refreshed at most once a second (binds are hot).
fn now() -> glib::DateTime {
    NOW.with(|n| {
        let mut n = n.borrow_mut();
        match &*n {
            Some((t, dt)) if t.elapsed().as_secs() < 1 => dt.clone(),
            _ => {
                let dt = glib::DateTime::now_local().expect("local time");
                *n = Some((std::time::Instant::now(), dt.clone()));
                dt
            }
        }
    })
}

fn fill(row: &gtk::Box, model: &PaneModel, position: u32) {
    let d = model.data();
    let Some(&entry) = d.order.get(position as usize) else {
        return;
    };
    let p = parts(row);
    let name = d.name(entry);
    let m = d.metas.get(entry as usize);
    let (kind, link, dir) = entry_icon(&d, entry);
    p.icon.set(kind, link);
    p.name.set_text(&format::name(name));
    // Hidden entries (dot names) are dimmed: name and icon.
    let o = hidden_opacity(name);
    p.name.set_opacity(o);
    p.icon.set_opacity(o);
    match m.status {
        MetaStatus::Ok => {
            p.size.set_text(&if dir {
                "—".into()
            } else {
                format::size(m.size)
            });
            p.date.set_text(&format::date(m.mtime, &now()));
        }
        MetaStatus::Pending | MetaStatus::Failed => {
            p.size.set_text("");
            p.date.set_text("");
        }
    }
}

impl PaneModel {
    /// The position a bound row widget shows (a few dozen are bound).
    pub fn bound_position(&self, row: &gtk::Widget) -> Option<u32> {
        self.imp()
            .bound
            .borrow()
            .iter()
            .find(|(_, w)| {
                w.upgrade()
                    .is_some_and(|r| r.upcast_ref::<gtk::Widget>() == row)
            })
            .map(|(&p, _)| p)
    }
}

/// The icon of an entry, whether it is a link, and whether it shows as a
/// folder (a folder, or a link to one). Links keep the shape of what they
/// point to.
pub fn entry_icon(d: &PaneData, entry: u32) -> (crate::icons::Kind, crate::icons::Link, bool) {
    use crate::icons::{Kind as Icon, Link};
    use tudi_core::listing::meta::LinkTarget;
    let name = d.name(entry);
    let m = d.metas.get(entry as usize);
    let is_link = d.listing.as_ref().map(|l| l.kind(entry as usize)) == Some(Kind::Symlink);
    let link = match (is_link, m.link) {
        (false, _) => Link::No,
        (true, LinkTarget::Broken) => Link::Broken,
        (true, _) => Link::Yes,
    };
    let dir = d.is_dir(entry) || (is_link && m.link == LinkTarget::Dir);
    // Executable regular files without an extension (binaries, scripts in
    // bin/) get an "executable" icon. Files with an extension keep their
    // type icon: some filesystems (exFAT, NTFS) mark every file executable.
    let executable = m.status == MetaStatus::Ok
        && (m.mode & 0o170000 == 0o100000 && m.mode & 0o111 != 0
            || is_link && m.link == LinkTarget::Executable)
        && !name[1..].contains(&b'.');
    let kind = if dir {
        Icon::Folder
    } else if executable {
        Icon::Executable
    } else {
        Icon::File(crate::icons::category(name))
    };
    (kind, link, dir)
}

/// Opacity of a name and its icon: hidden (dot) names are dimmed.
pub fn hidden_opacity(name: &[u8]) -> f64 {
    if name.first() == Some(&b'.') {
        0.55
    } else {
        1.0
    }
}

/// Entries whose rows were bound while their metadata was pending: the
/// visible rows, fetched first.
pub type Wanted = std::rc::Rc<RefCell<Vec<u32>>>;

/// Where bound rows queue entries whose details are still pending, and
/// what to call when the queue stops being empty.
pub struct WantedQueue {
    pub items: Wanted,
    pub kick: Rc<dyn Fn()>,
}

/// Build the details `ListView`.
/// Right-click handler: the row position (or `None` for empty space), the
/// widget clicked, and the click coordinates in it.
pub type MenuFn = Rc<dyn Fn(Option<u32>, &gtk::Widget, f64, f64, gtk::gdk::ModifierType)>;

/// Files dropped on a row: its position, the paths, the modifiers held.
pub type RowDropFn = Rc<dyn Fn(u32, Vec<std::path::PathBuf>, gtk::gdk::ModifierType) -> bool>;

pub fn build_view(
    model: &PaneModel,
    selection: &gtk::MultiSelection,
    wanted: WantedQueue,
    columns: &Rc<Columns>,
    hidden: &Hidden,
    on_menu: MenuFn,
    on_drop: RowDropFn,
) -> gtk::ListView {
    let factory = gtk::SignalListItemFactory::new();
    let row_menu = on_menu.clone();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = row_widget();
        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_SECONDARY);
        let (f, wi, wr) = (row_menu.clone(), item.downgrade(), row.downgrade());
        click.connect_pressed(move |g, _, x, y| {
            if let (Some(item), Some(row)) = (wi.upgrade(), wr.upgrade()) {
                g.set_state(gtk::EventSequenceState::Claimed);
                f(
                    Some(item.position()),
                    row.upcast_ref(),
                    x,
                    y,
                    g.current_event_state(),
                );
            }
        });
        row.add_controller(click);
        let (f, wi) = (on_drop.clone(), item.downgrade());
        row.add_css_class("tudi-drop-row");
        row.add_controller(crate::drop::file_drop_target(Rc::new(
            move |files, mods| {
                wi.upgrade()
                    .is_some_and(|item| f(item.position(), files, mods))
            },
        )));
        item.set_child(Some(&row));
        crate::bench::ROW_WORK.with(|r| {
            let mut w = r.get();
            w.setups += 1;
            r.set(w);
        });
    });
    let (m, w, cols, hid) = (model.clone(), wanted.items, columns.clone(), hidden.clone());
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = item.child().and_downcast::<gtk::Box>().unwrap();
        let pos = item.item().and_downcast::<PaneRow>().unwrap().position();
        let t0 = std::time::Instant::now();
        // Unchanged widths are no-ops (GTK setters compare first).
        apply_row_widths(&row, &cols, &hid);
        fill(&row, &m, pos);
        crate::bench::ROW_WORK.with(|r| {
            let mut w = r.get();
            w.binds += 1;
            w.bind_us += t0.elapsed().as_micros() as u64;
            r.set(w);
        });
        {
            let d = m.data();
            if let Some(&entry) = d.order.get(pos as usize)
                && d.metas.get(entry as usize).status == MetaStatus::Pending
            {
                let first = {
                    let mut w = w.borrow_mut();
                    w.push(entry);
                    w.len() == 1
                };
                if first {
                    (wanted.kick)();
                }
            }
        }
        m.imp().bound.borrow_mut().insert(pos, row.downgrade());
    });
    let m = model.clone();
    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(obj) = item.item().and_downcast::<PaneRow>() else {
            return;
        };
        let row = item.child().and_downcast::<gtk::Box>().unwrap();
        let mut bound = m.imp().bound.borrow_mut();
        if bound
            .get(&obj.position())
            .and_then(|w| w.upgrade())
            .as_ref()
            == Some(&row)
        {
            bound.remove(&obj.position());
        }
    });
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    view.add_css_class("tudi-details");
    // Right-click outside the rows. In the capture phase: GtkListView's own
    // gestures take a press on its empty area before a bubble-phase gesture
    // sees it. A press inside a row is left to the row's gesture.
    let click = gtk::GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed(move |g, _, x, y| {
        let Some(w) = g.widget() else { return };
        let on_row = std::iter::successors(w.pick(x, y, gtk::PickFlags::DEFAULT), |c| c.parent())
            .take_while(|c| c != &w)
            .any(|c| c.has_css_class(ROW_CLASS));
        if !on_row {
            g.set_state(gtk::EventSequenceState::Claimed);
            on_menu(None, &w, x, y, g.current_event_state());
        }
    });
    view.add_controller(click);
    view
}

/// Column header row matching the row layout. Between the buttons are
/// drag handles: the one left of a column sets that column's width
/// (dragging left widens it; the name column takes the rest); a
/// double-click fits the column to its content (at most
/// [`COL_AUTO_MAX`]). The widths are saved with the window state.
pub fn build_header(model: &PaneModel, columns: &Rc<Columns>, hidden: &Hidden) -> Header {
    // No spacing: the handles fill the gaps the rows have between columns.
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.add_css_class("tudi-column-header");
    // Widths in characters, like the row labels, so the columns stay
    // aligned at any zoom level.
    let mk = |label: &str, xalign: f32, chars: i32| {
        let l = gtk::Label::new(Some(label));
        l.set_xalign(xalign);
        if chars > 0 {
            l.set_width_chars(chars);
        }
        let b = gtk::Button::builder().child(&l).build();
        b.add_css_class("flat");
        b
    };
    let name = mk(&tr("Name"), 0.0, 0);
    name.set_hexpand(true);
    let size = mk(&tr("Size"), 1.0, COL_SIZE_CHARS);
    let date = mk(&tr("Modified"), 1.0, COL_DATE_CHARS);
    size.add_css_class("tudi-col");
    date.add_css_class("tudi-col");
    let label_of = |b: &gtk::Button| b.child().and_downcast::<gtk::Label>().unwrap();
    let (size_label, date_label) = (label_of(&size), label_of(&date));
    apply_width(&size_label, columns.size.get(), COL_SIZE_CHARS);
    apply_width(&date_label, columns.date.get(), COL_DATE_CHARS);
    let mk_handle = || {
        let h = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        h.set_size_request(8, -1);
        h.add_css_class("tudi-col-handle");
        h.set_cursor_from_name(Some("col-resize"));
        h
    };
    let (size_handle, date_handle) = (mk_handle(), mk_handle());
    // Re-apply widths and hidden columns to the header and the bound rows.
    let refresh: Rc<dyn Fn()> = {
        let (m, cols, hid) = (model.clone(), columns.clone(), hidden.clone());
        let (sl, dl) = (size_label.clone(), date_label.clone());
        let (sb, db) = (size.clone(), date.clone());
        let (sh, dh) = (size_handle.clone(), date_handle.clone());
        Rc::new(move || {
            apply_width(&sl, cols.size.get(), COL_SIZE_CHARS);
            apply_width(&dl, cols.date.get(), COL_DATE_CHARS);
            db.set_visible(hid.get() < 1);
            dh.set_visible(hid.get() < 1);
            sb.set_visible(hid.get() < 2);
            sh.set_visible(hid.get() < 2);
            // Only bound rows (on screen, a few dozen); the others get the
            // widths when bound.
            for row in m.imp().bound.borrow().values().filter_map(|w| w.upgrade()) {
                apply_row_widths(&row, &cols, &hid);
            }
        })
    };
    // Hide columns that do not fit `width` (the list's width; the last
    // one is kept so a drag can re-check).
    let last_width = Rc::new(Cell::new(0));
    let fit: Rc<dyn Fn(i32)> = {
        let (cols, hid, r, lw) = (
            columns.clone(),
            hidden.clone(),
            refresh.clone(),
            last_width.clone(),
        );
        let (sl, dl) = (size_label.clone(), date_label.clone());
        Rc::new(move |width| {
            if width <= 0 {
                return;
            }
            lw.set(width);
            let s = column_px(&sl, cols.size.get(), COL_SIZE_CHARS);
            let d = column_px(&dl, cols.date.get(), COL_DATE_CHARS);
            let n = columns_to_hide(width, ROW_FIXED, s, d);
            if hid.get() != n {
                hid.set(n);
                r();
            }
        })
    };
    // After a drag or a fit: widths changed, re-check what fits.
    let refit: Rc<dyn Fn()> = {
        let (f, lw) = (fit.clone(), last_width.clone());
        Rc::new(move || f(lw.get()))
    };
    let wire = |h: &gtk::Box, column: gtk::Button, is_size: bool| {
        let drag = gtk::GestureDrag::new();
        // The handle moves with the column edge, so its own coordinates are
        // not a fixed frame: measure the pointer in the window's.
        let in_window = |w: &gtk::Widget, x: f64| {
            let root = w.root()?;
            w.compute_point(&root, &gtk::graphene::Point::new(x as f32, 0.0))
                .map(|p| f64::from(p.x()))
        };
        // (column width, pointer x in the window) at the press.
        let start = Rc::new(Cell::new((0, 0.0)));
        let (st, col) = (start.clone(), column.clone());
        drag.connect_drag_begin(move |g, x, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            let Some(w) = g.widget() else { return };
            // The label's width: the button has no horizontal padding.
            st.set((col.width(), in_window(&w, x).unwrap_or(0.0)));
        });
        let (st, cols, r) = (start.clone(), columns.clone(), refresh.clone());
        drag.connect_drag_update(move |g, dx, _| {
            let (Some(w), Some((sx, _))) = (g.widget(), g.start_point()) else {
                return;
            };
            let Some(now) = in_window(&w, sx + dx) else {
                return;
            };
            let (width, x0) = st.get();
            let px = (width - (now - x0).round() as i32).clamp(COL_MIN, COL_MAX);
            let c = if is_size { &cols.size } else { &cols.date };
            if c.get() != Some(px) {
                c.set(Some(px));
                r();
            }
        });
        // Double-click (like Excel): fit the column to its widest text
        // (header and the rows on screen), within limits. Detected here,
        // not with a click gesture: the drag claims every press, which
        // would cancel it. A release without movement is a click; two
        // within the double-click time are a double-click.
        let fit_column = {
            let (cols, r, m, rf) = (
                columns.clone(),
                refresh.clone(),
                model.clone(),
                refit.clone(),
            );
            let header_label = label_of(&column);
            move || {
                let text_px =
                    |l: &gtk::Label| l.create_pango_layout(Some(&l.text())).pixel_size().0;
                let mut widest = text_px(&header_label);
                for row in m.imp().bound.borrow().values().filter_map(|w| w.upgrade()) {
                    let p = parts(&row);
                    widest = widest.max(text_px(if is_size { &p.size } else { &p.date }));
                }
                // Room for the right-aligned text not to touch the line.
                let px = (widest + 8).clamp(COL_MIN, COL_AUTO_MAX);
                let c = if is_size { &cols.size } else { &cols.date };
                c.set(Some(px));
                r();
                rf();
            }
        };
        let last_click = Rc::new(Cell::new(None::<std::time::Instant>));
        let rf = refit.clone();
        drag.connect_drag_end(move |g, dx, dy| {
            if dx.abs() > 2.0 || dy.abs() > 2.0 {
                last_click.set(None);
                rf();
                return;
            }
            let ms = g
                .widget()
                .map(|w| w.settings().gtk_double_click_time())
                .unwrap_or(400);
            let now = std::time::Instant::now();
            let double = last_click
                .get()
                .is_some_and(|t| now.duration_since(t).as_millis() <= ms as u128);
            if double {
                last_click.set(None);
                fit_column();
            } else {
                last_click.set(Some(now));
            }
        });
        h.add_controller(drag);
    };
    wire(&size_handle, size.clone(), true);
    wire(&date_handle, date.clone(), false);
    header.append(&name);
    header.append(&size_handle);
    header.append(&size);
    header.append(&date_handle);
    header.append(&date);
    Header {
        widget: header,
        buttons: [name, size, date],
        fit,
    }
}

#[cfg(test)]
mod column_tests {
    use super::{NAME_MIN, columns_to_hide};

    #[test]
    fn columns_hide_from_the_right() {
        let (fixed, s, d) = (60, 80, 100);
        let all = fixed + NAME_MIN + s + d + 16;
        assert_eq!(columns_to_hide(all, fixed, s, d), 0);
        assert_eq!(columns_to_hide(all - 1, fixed, s, d), 1);
        assert_eq!(columns_to_hide(fixed + NAME_MIN + s + 8, fixed, s, d), 1);
        assert_eq!(columns_to_hide(fixed + NAME_MIN + s + 7, fixed, s, d), 2);
        assert_eq!(columns_to_hide(10, fixed, s, d), 2);
    }
}
