//! "Open With": the applications that can open the selection, which one is
//! the default, and a chooser that can change the default (ADR-044).
//!
//! The content type is guessed from the name only (no file is read on the
//! main thread). The application database is GIO's: it reads the
//! `.desktop` files and `mimeapps.list` once, which [`warm_up`] does on a
//! thread at startup, and afterwards answers from memory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::browser::Browser;
use crate::i18n::{fill, tr};

/// More distinct types than this in one selection: no "Open With" list
/// (the intersection would be slow to compute and almost always empty).
const MAX_TYPES: usize = 8;

/// The content type of folders.
pub const FOLDER: &str = "inode/directory";

/// How long to wait for a file's real type before going by its name (a
/// dead network mount never answers).
const SNIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// What the chooser does with the application picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Open the files; `always`: the "Always use for …" check starts on.
    Open { always: bool },
    /// Only make it the default.
    SetDefault,
}

/// Load GIO's application database off the main thread.
pub fn warm_up() {
    std::thread::spawn(|| {
        let _ = gio::AppInfo::all();
    });
}

/// The content type of an item, from its name alone.
pub fn content_type(name: &[u8], is_dir: bool) -> String {
    if is_dir {
        return FOLDER.to_string();
    }
    let name = String::from_utf8_lossy(name);
    gio::content_type_guess(Some(name.as_ref()), None::<&[u8]>)
        .0
        .to_string()
}

/// The content type GIO goes by when it opens the file: name and content.
/// Reads the file, so never on the main thread.
pub fn sniff(path: &Path) -> Option<String> {
    gio::File::for_path(path)
        .query_info(
            "standard::content-type",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?
        .content_type()
        .map(|t| t.to_string())
}

/// The types a default is set for. The name alone can be wrong (a text
/// file without an extension), and then the default would go to a type
/// the file is not opened by: look at one file of each guessed type on a
/// thread, and keep the guesses if that takes too long.
async fn real_types(paths: &[PathBuf], guessed: BTreeSet<String>) -> BTreeSet<String> {
    if guessed.len() > MAX_TYPES || guessed.contains(FOLDER) {
        return guessed;
    }
    let mut seen = BTreeSet::new();
    let sample: Vec<PathBuf> = paths
        .iter()
        .filter(|p| {
            let name = p.file_name().unwrap_or_default();
            seen.insert(content_type(name.as_encoded_bytes(), false))
        })
        .cloned()
        .collect();
    let job = gio::spawn_blocking(move || {
        sample
            .iter()
            .map(|p| sniff(p))
            .collect::<Option<BTreeSet<String>>>()
    });
    match glib::future_with_timeout(SNIFF_TIMEOUT, job).await {
        Ok(Ok(Some(types))) if !types.is_empty() => types,
        _ => guessed,
    }
}

/// The applications for a selection, default first.
pub struct Choice {
    pub types: Vec<String>,
    pub apps: Vec<gio::AppInfo>,
    /// Index into `apps` of the default, if every type has the same one.
    pub default: Option<usize>,
}

/// Combine the per-type lists (application ids): keep the apps that every
/// type offers, in the first type's order, and put the shared default
/// first. A default that differs between types is no default.
fn merge(lists: &[Vec<String>], defaults: &[Option<String>]) -> (Vec<String>, Option<usize>) {
    let Some((first, rest)) = lists.split_first() else {
        return (Vec::new(), None);
    };
    let mut seen = BTreeSet::new();
    let mut ids: Vec<String> = first
        .iter()
        .filter(|id| rest.iter().all(|l| l.contains(id)))
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect();
    let shared = defaults
        .first()
        .cloned()
        .flatten()
        .filter(|d| defaults.iter().all(|x| x.as_ref() == Some(d)));
    let default = shared.and_then(|d| {
        let at = ids.iter().position(|id| *id == d)?;
        let id = ids.remove(at);
        ids.insert(0, id);
        Some(0)
    });
    (ids, default)
}

fn id(app: &gio::AppInfo) -> String {
    app.id().map(|s| s.to_string()).unwrap_or_default()
}

/// The applications GIO knows for these types (recommended ones first).
pub fn choice(types: BTreeSet<String>) -> Option<Choice> {
    if types.is_empty() || types.len() > MAX_TYPES {
        return None;
    }
    let types: Vec<String> = types.into_iter().collect();
    let mut by_id = std::collections::HashMap::new();
    let mut lists = Vec::new();
    let mut defaults = Vec::new();
    for t in &types {
        let mut list = Vec::new();
        for a in gio::AppInfo::recommended_for_type(t)
            .into_iter()
            .chain(gio::AppInfo::all_for_type(t))
        {
            let i = id(&a);
            if !i.is_empty() {
                list.push(i.clone());
                by_id.entry(i).or_insert(a);
            }
        }
        lists.push(list);
        let d = gio::AppInfo::default_for_type(t, false);
        if let Some(d) = &d {
            by_id.entry(id(d)).or_insert_with(|| d.clone());
        }
        defaults.push(d.map(|d| id(&d)));
    }
    // A default the type lists leave out (set by hand in mimeapps.list) is
    // still offered.
    if let Some(Some(d)) = defaults.first()
        && defaults.iter().all(|x| x.as_ref() == Some(d))
    {
        for l in &mut lists {
            if !l.contains(d) {
                l.insert(0, d.clone());
            }
        }
    }
    let (ids, default) = merge(&lists, &defaults);
    // Two desktop files with one name (a distribution's and a vendor's
    // copy of Chrome) would look like the same entry twice: keep the first.
    let mut names = BTreeSet::new();
    let apps = ids
        .iter()
        .filter_map(|i| by_id.get(i).cloned())
        .filter(|a| names.insert(a.display_name().to_string()))
        .collect();
    Some(Choice {
        types,
        apps,
        default,
    })
}

/// A readable name for a content type ("PDF document").
pub fn describe(t: &str) -> String {
    gio::content_type_get_description(t).to_string()
}

/// What "Always use for …" covers: the extension all the files share
/// (GIO's type descriptions follow the system language, not tudi's), else
/// the type's description.
pub fn what(paths: &[PathBuf], types: &[String]) -> String {
    let ext = |p: &PathBuf| p.extension().map(|e| e.to_string_lossy().to_lowercase());
    match (types, paths.first().and_then(ext)) {
        (_, Some(e))
            if !types.iter().any(|t| t == FOLDER)
                && paths.iter().all(|p| ext(p).as_ref() == Some(&e)) =>
        {
            fill(&tr(".{} files"), &[&e])
        }
        ([t], _) => describe(t),
        _ => tr("these files"),
    }
}

/// The menu label of an application.
pub fn label(app: &gio::AppInfo, is_default: bool) -> String {
    let name = app.display_name().to_string();
    if is_default {
        fill(&tr("{} (default)"), &[&name])
    } else {
        name
    }
}

/// Find an installed application by id.
pub fn app_by_id(id: &str) -> Option<gio::AppInfo> {
    gio::AppInfo::all()
        .into_iter()
        .find(|a| a.id().is_some_and(|i| i == id))
}

/// Open `paths` with `app`, asynchronously.
pub fn launch(app: &gio::AppInfo, paths: &[PathBuf], window: &adw::ApplicationWindow) {
    let uris: Vec<String> = paths
        .iter()
        .map(|p| gio::File::for_path(p).uri().to_string())
        .collect();
    let ctx = gtk::prelude::WidgetExt::display(window).app_launch_context();
    crate::renderer::clean_context(&ctx);
    let app = app.clone();
    glib::spawn_future_local(async move {
        let refs: Vec<&str> = uris.iter().map(String::as_str).collect();
        if let Err(e) = app.launch_uris_future(&refs, Some(&ctx)).await {
            tracing::warn!("cannot open with {}: {e}", app.display_name());
        }
    });
}

/// Make `app` the default for every type in `types`.
pub fn set_default(app: &gio::AppInfo, types: &[String]) -> Result<(), glib::Error> {
    for t in types {
        app.set_as_default_for_type(t)?;
    }
    Ok(())
}

/// [`set_default`] with a toast that says how it went.
fn set_default_toast(b: &Browser, app: &gio::AppInfo, types: &[String], what: &str) {
    match set_default(app, types) {
        Ok(()) => b.toast(&fill(&tr("{} now opens {}"), &[&app.display_name(), &what])),
        Err(e) => b.toast(&fill(&tr("Cannot set the default: {}"), &[&e])),
    }
}

/// Make `app` the default for these files (`guessed`: their types by name).
pub fn make_default(
    b: &Rc<Browser>,
    app: &gio::AppInfo,
    paths: &[PathBuf],
    guessed: BTreeSet<String>,
) {
    let (b, app, paths) = (b.clone(), app.clone(), paths.to_vec());
    glib::spawn_future_local(async move {
        let types: Vec<String> = real_types(&paths, guessed).await.into_iter().collect();
        set_default_toast(&b, &app, &types, &what(&paths, &types));
    });
}

/// Find the files' types, then show the chooser.
pub fn choose(b: &Rc<Browser>, paths: Vec<PathBuf>, guessed: BTreeSet<String>, mode: Mode) {
    let b = b.clone();
    glib::spawn_future_local(async move {
        match choice(real_types(&paths, guessed).await) {
            Some(c) => show_chooser(&b, paths, c, mode),
            None => b.toast(&tr("Too many file types selected")),
        }
    });
}

/// The chooser: every application, those for this type first. Opens the
/// selection with the chosen one and, if asked, makes it the default.
fn show_chooser(b: &Rc<Browser>, paths: Vec<PathBuf>, choice: Choice, mode: Mode) {
    let only_default = mode == Mode::SetDefault;
    let what = what(&paths, &choice.types);
    let dialog = adw::Dialog::builder()
        .title(if only_default {
            fill(&tr("Default for {}"), &[&what])
        } else {
            tr("Open With")
        })
        .content_width(420)
        .content_height(520)
        .build();
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let cancel = gtk::Button::with_label(&tr("Cancel"));
    let open = gtk::Button::with_label(&if only_default {
        tr("Set as Default")
    } else {
        tr("Open")
    });
    open.add_css_class("suggested-action");
    open.set_sensitive(false);
    header.pack_start(&cancel);
    header.pack_end(&open);
    toolbar.add_top_bar(&header);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    body.set_margin_top(6);
    body.set_margin_bottom(12);
    let search = gtk::SearchEntry::new();
    body.append(&search);
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::Single);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    body.append(&scroll);
    let always = gtk::CheckButton::with_label(&fill(&tr("Always use for {}"), &[&what]));
    always.set_active(only_default || mode == Mode::Open { always: true });
    always.set_visible(!only_default);
    body.append(&always);
    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));

    // The type's own applications, then every other visible one.
    let mut apps: Vec<(gio::AppInfo, bool)> = Vec::new();
    let (mut seen, mut names) = (BTreeSet::new(), BTreeSet::new());
    for (i, a) in choice.apps.iter().enumerate() {
        seen.insert(id(a));
        names.insert(a.display_name().to_string());
        apps.push((a.clone(), choice.default == Some(i)));
    }
    let mut others: Vec<gio::AppInfo> = gio::AppInfo::all()
        .into_iter()
        .filter(|a| a.should_show() && seen.insert(id(a)))
        .filter(|a| names.insert(a.display_name().to_string()))
        .collect();
    others.sort_by_cached_key(|a| a.display_name().to_lowercase());
    apps.extend(others.into_iter().map(|a| (a, false)));
    let own = choice.apps.len();

    let names: Vec<String> = apps
        .iter()
        .map(|(a, _)| a.display_name().to_lowercase())
        .collect();
    for (i, (a, is_default)) in apps.iter().enumerate() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(8);
        row.set_margin_end(8);
        let img = match a.icon() {
            Some(icon) => gtk::Image::from_gicon(&icon),
            None => gtk::Image::from_icon_name("application-x-executable"),
        };
        img.set_pixel_size(24);
        row.append(&img);
        let name = gtk::Label::new(Some(&a.display_name()));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        row.append(&name);
        if *is_default {
            let tag = gtk::Label::new(Some(&tr("Default")));
            tag.add_css_class("dim-label");
            row.append(&tag);
        }
        let r = gtk::ListBoxRow::new();
        r.set_child(Some(&row));
        // A gap between the type's applications and the rest.
        if i == own && own > 0 {
            r.set_margin_top(12);
        }
        list.append(&r);
    }
    if let Some(r) = list.row_at_index(choice.default.map_or(0, |d| d as i32)) {
        list.select_row(Some(&r));
        open.set_sensitive(true);
    }
    let names = Rc::new(names);
    {
        let names = names.clone();
        let search2 = search.clone();
        list.set_filter_func(move |r| {
            let q = search2.text().to_lowercase();
            q.is_empty() || names[r.index() as usize].contains(q.trim())
        });
    }
    {
        let list = list.clone();
        search.connect_search_changed(move |_| list.invalidate_filter());
    }
    {
        let open = open.clone();
        list.connect_row_selected(move |_, r| open.set_sensitive(r.is_some()));
    }

    let apps = Rc::new(apps);
    let types = choice.types;
    let go = {
        let b = Rc::downgrade(b);
        let dialog = dialog.clone();
        let list = list.clone();
        move || {
            let (Some(b), Some(r)) = (b.upgrade(), list.selected_row()) else {
                return;
            };
            let Some((app, _)) = apps.get(r.index() as usize) else {
                return;
            };
            if always.is_active() {
                set_default_toast(&b, app, &types, &what);
            }
            if !only_default {
                launch(app, &paths, &b.window);
            }
            dialog.close();
        }
    };
    let go = Rc::new(go);
    {
        let go = go.clone();
        open.connect_clicked(move |_| go());
    }
    list.connect_row_activated(move |_, _| go());
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    dialog.present(Some(&b.window));
    search.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_default_comes_first() {
        let (ids, d) = merge(
            &[v(&["a.desktop", "b.desktop", "c.desktop"])],
            &[Some("b.desktop".into())],
        );
        assert_eq!(ids, v(&["b.desktop", "a.desktop", "c.desktop"]));
        assert_eq!(d, Some(0));
    }

    #[test]
    fn mixed_types_keep_shared_apps_and_only_a_shared_default() {
        let lists = [v(&["a", "b", "c", "a"]), v(&["c", "a"])];
        let (ids, d) = merge(&lists, &[Some("a".into()), Some("c".into())]);
        assert_eq!(ids, v(&["a", "c"]));
        assert_eq!(d, None);
        let (ids, d) = merge(&lists, &[Some("c".into()), Some("c".into())]);
        assert_eq!(ids, v(&["c", "a"]));
        assert_eq!(d, Some(0));
    }

    #[test]
    fn always_use_names_the_shared_extension() {
        let p = |s: &str| PathBuf::from(s);
        let pdf = v(&["application/pdf"]);
        assert_eq!(what(&[p("/a/x.PDF"), p("/b/y.pdf")], &pdf), ".pdf files");
        let both = v(&["image/jpeg", "image/png"]);
        assert_eq!(what(&[p("x.jpg"), p("y.png")], &both), "these files");
        // A folder named like a file is still a folder.
        let dir = v(&[FOLDER]);
        assert_ne!(what(&[p("conf.d")], &dir), ".d files");
    }

    #[test]
    fn content_decides_when_the_name_says_nothing() {
        let dir = std::env::temp_dir().join(format!("tudi-sniff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("plainwords");
        std::fs::write(&f, "just some words\n").unwrap();
        assert_eq!(
            content_type(b"plainwords", false),
            "application/octet-stream"
        );
        assert_eq!(sniff(&f).as_deref(), Some("text/plain"));
        assert_eq!(sniff(&dir.join("gone")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_default_and_no_types() {
        let (ids, d) = merge(&[v(&["x"])], &[None]);
        assert_eq!((ids, d), (v(&["x"]), None));
        assert_eq!(merge(&[], &[]), (Vec::new(), None));
    }
}
