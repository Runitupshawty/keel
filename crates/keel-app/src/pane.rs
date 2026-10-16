//! A file pane: tab strip, navigation bar with breadcrumb / editable path, filter box,
//! and the active tab's details or grid view.

use crate::a11y::Named;
use crate::i18n::tr;
use crate::keys::Action;
use crate::tab::{Nav, Tab};
use crate::theme::Theme;
use crate::view_grid::Thumbs;
use crate::{view_details, view_grid};
use egui::{Align, Key, Layout, Modifiers, Sense};
use keel_vfs::VPath;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ViewMode {
    #[default]
    Details,
    Grid,
    // --- Task 23 ---
    /// Miller columns (`view_columns`).
    Columns,
    // --- Task 32 ---
    /// Square photo / video tiles from sidecars (`view_media`).
    Media,
    // --- Task 46 ---
    /// Folders and files by size with share bars (`view_details` with `Tab::sizes_view`).
    Sizes,
    // --- Task 66 ---
    /// A big preview of the selected item over a strip of thumbnails (`view_gallery`).
    Gallery,
}

pub struct Pane {
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub view: ViewMode,
    /// Editable path box text while editing (Ctrl+L or click on the breadcrumb's empty area).
    pub path_edit: Option<String>,
    pub focus_path: bool,
    pub focus_filter: bool,
}

/// What the views need besides the tab itself.
pub struct ViewCx<'a> {
    pub theme: &'a Theme,
    pub show_hidden: bool,
    pub thumbs: &'a mut Thumbs,
    /// Highlight as the keyboard target (dual mode only).
    pub active: bool,
    /// Remote connection / remote search note above the listing.
    pub banner: Option<String>,
    // --- Task 23 ---
    /// Columns view: the preview panel, for the active pane while the panel is closed.
    pub preview: Option<&'a mut crate::preview_panel::PreviewPanel>,
    /// Columns view widths (setting; 0 = default).
    pub column_widths: &'a mut Vec<f32>,
    // --- Task 29 ---
    pub library: &'a crate::library::LibraryUi,
    /// The Overview's storage cards.
    pub drives: &'a [crate::sidebar::Drive],
    /// The platform search backend's name (the search tab's backend picker).
    pub searcher: Option<&'static str>,
    /// Details view: the Tags column (the library setting; Task 66: the header menu
    /// toggles it).
    pub tags_column: &'a mut bool,
    /// Task 66: the list view's columns, dates and Group by (setting `[list]`).
    pub list: &'a mut crate::list_view::ListOptions,
    // --- Task 32 ---
    pub media: &'a mut crate::media::Media,
    /// Task 46: folder totals walked this session.
    pub sizes: &'a crate::sizes::Sizes,
    /// This pane has the keys: its cursor row takes the keyboard focus (`a11y::item`).
    pub keys: bool,
    /// Task 66: Icon view options and per-folder view memory (settings `[views]`).
    pub views: &'a mut crate::view_prefs::ViewPrefs,
}

impl Pane {
    pub fn new(dir: VPath) -> Self {
        Self {
            tabs: vec![Tab::new(dir)],
            active: 0,
            view: ViewMode::Details,
            path_edit: None,
            focus_path: false,
            focus_filter: false,
        }
    }

    /// The active tab; in the columns view, its keyboard column (Task 23), so actions
    /// work on the folder shown there.
    pub fn tab(&self) -> &Tab {
        let tab = &self.tabs[self.active];
        match self.view {
            ViewMode::Columns => crate::view_columns::focused(tab),
            _ => tab,
        }
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        let a = self.active;
        if self.view == ViewMode::Columns {
            if let Some(i) = crate::view_columns::focused_index(&self.tabs[a]) {
                return &mut self.tabs[a].columns.cols[i];
            }
        }
        &mut self.tabs[a]
    }

    /// Never closes the last tab.
    pub fn close_tab(&mut self, i: usize) {
        if self.tabs.len() > 1 && i < self.tabs.len() {
            self.tabs.remove(i);
            if self.active > i || self.active == self.tabs.len() {
                self.active = self.active.saturating_sub(1);
            }
        }
    }

    /// Moves tab `from` to `to`; the active tab stays active (tracked by index: two tabs
    /// on one folder, or a search tab and its folder, are normal).
    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        let a = self.active;
        self.active = if a == from {
            to
        } else if from < a && a <= to {
            a - 1
        } else if to <= a && a < from {
            a + 1
        } else {
            a
        };
    }

    pub fn edit_path(&mut self) {
        self.path_edit = Some(self.tab().dir.display());
        self.focus_path = true;
    }
}

/// Typed path: `scheme://...`, an absolute local path, `~` (the home folder, in local
/// panes), `X:` (that drive's root on Windows) and `X:dir` (taken as `X:\dir`, not the
/// drive's current folder), or a path relative to `base` (the pane's folder; `..` and `.`
/// work, and on Windows `\dir` means the root of `base`'s drive).
pub fn parse_path(text: &str, base: &VPath) -> Option<VPath> {
    let text = text.trim().trim_matches('"');
    if text.is_empty() {
        return None;
    }
    if text.contains("://") {
        return VPath::parse(text).ok();
    }
    let local = base.scheme == "file";
    let windows = cfg!(windows) && local;
    let seps: &[char] = if windows { &['/', '\\'] } else { &['/'] };
    let home;
    let text = match text.strip_prefix('~') {
        Some(rest) if local && (rest.is_empty() || rest.starts_with(seps)) => {
            match directories::BaseDirs::new() {
                Some(dirs) => {
                    home = format!("{}{rest}", dirs.home_dir().display());
                    home.as_str()
                }
                None => text,
            }
        }
        _ => text,
    };
    let bytes = text.as_bytes();
    if windows && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = text[2..].trim_start_matches(seps).replace('/', "\\");
        return Some(VPath::local(format!("{}\\{rest}", &text[..2])));
    }
    if std::path::Path::new(text).is_absolute() && local {
        return Some(VPath::local(text));
    }
    let mut dir = base.clone();
    if text.starts_with(seps) {
        // Root of this location (drive root on Windows, `/` elsewhere).
        while let Some(parent) = dir.parent() {
            dir = parent;
        }
    }
    for part in text.split(seps).filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            dir = dir.parent().unwrap_or(dir);
        } else {
            dir = dir.join(part);
        }
    }
    Some(dir)
}

/// The drop rule shared by drops and the drag tooltip: an in-app drag (`from` = its pane)
/// moves with Shift or within its own pane; drops from other apps always copy.
pub fn drop_moves(from: Option<usize>, to: usize, shift: bool) -> bool {
    from.is_some_and(|pane| shift || pane == to)
}

pub fn ui(ui: &mut egui::Ui, idx: usize, pane: &mut Pane, cx: &mut ViewCx, out: &mut Vec<Action>) {
    ui.style_mut().interaction.selectable_labels = false;
    if cx.active {
        let r = ui.max_rect();
        ui.painter().hline(
            r.x_range(),
            r.top(),
            egui::Stroke::new(2.0_f32, cx.theme.accent()),
        );
    }
    ui.add_space(3.0);
    // The tab row, with the pane's search box at its right end: folder tabs a search can
    // keep to (local folders and remote hosts; not the trash, archives or library views).
    let tab = pane.tab();
    let searchable = tab.kind == crate::tab::TabKind::Dir
        && !tab.is_trash()
        && tab.dir.split_archive().is_none()
        && (tab.dir.to_local_path().is_some() || crate::remotes::is_network(&tab.dir));
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if searchable {
                search_box(ui, out);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                tab_strip(ui, idx, pane, out)
            });
        });
    });
    if pane.tabs[pane.active].kind == crate::tab::TabKind::Overview {
        crate::library_ui::overview(ui, cx, out);
        return;
    }
    if pane.tabs[pane.active].kind == crate::tab::TabKind::Journal {
        let active = pane.active;
        crate::journal_ui::ui(ui, &mut pane.tabs[active].journal, out);
        return;
    }
    let search = pane.tab().is_search();
    if search {
        crate::search_tab::bar(ui, pane, cx.searcher, cx.library, out);
    } else {
        nav_bar(ui, pane, out);
        filter_bar(ui, pane, out);
    }
    crate::library_ui::assign_bar(ui, idx, pane.tab(), cx.library, out); // Task 58
    let tab_idx = pane.active;
    let tab = &mut pane.tabs[tab_idx];
    tab.sizes_view = pane.view == ViewMode::Sizes && !search;
    crate::list_view::prepare(ui.ctx(), tab, pane.view, search, cx); // Task 66
    if let Some(banner) = &cx.banner {
        ui.horizontal(|ui| {
            if tab.loading {
                crate::anim::spinner(ui);
            }
            ui.weak(banner);
        });
    }
    if let Some(err) = tab.error.clone() {
        ui.horizontal(|ui| {
            if ui.small_button("×").tip(tr("pane.dismiss_error")).clicked() {
                tab.error = None;
            }
            ui.colored_label(ui.visuals().error_fg_color, err);
        });
    }
    if tab.loading && tab.listed_dir.is_none() {
        ui.centered_and_justified(crate::anim::spinner);
        return;
    }
    match pane.view {
        // Search rows need the Folder column.
        _ if search => view_details::ui(ui, (idx, tab_idx), tab, cx, out),
        ViewMode::Details | ViewMode::Sizes => view_details::ui(ui, (idx, tab_idx), tab, cx, out),
        ViewMode::Grid => view_grid::ui(ui, (idx, tab_idx), tab, cx, out),
        ViewMode::Columns => crate::view_columns::ui(ui, (idx, tab_idx), tab, cx, out),
        ViewMode::Media => crate::view_media::ui(ui, (idx, tab_idx), tab, cx, out),
        ViewMode::Gallery => crate::view_gallery::ui(ui, (idx, tab_idx), tab, cx, out),
    }
}

fn tab_strip(ui: &mut egui::Ui, idx: usize, pane: &mut Pane, out: &mut Vec<Action>) {
    let (mut select, mut close, mut moved) = (None, None, None);
    egui::ScrollArea::horizontal()
        .id_salt(("tabs", idx))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, tab) in pane.tabs.iter().enumerate() {
                    let drag = drag_source(ui, ui.id().with(("tab", i)), (idx, i), |ui| {
                        ui.selectable_label(i == pane.active, tab.title())
                            .on_hover_text(
                                crate::devices::node_location(&tab.dir)
                                    .unwrap_or_else(|| tab.dir.display()),
                            )
                    });
                    let label = drag.inner;
                    if label.clicked() {
                        select = Some(i);
                    }
                    if label.middle_clicked() {
                        close = Some(i);
                    }
                    if let Some(from) = drag.response.dnd_release_payload::<(usize, usize)>() {
                        if from.0 == idx {
                            moved = Some((from.1, i));
                        }
                    }
                    if pane.tabs.len() > 1
                        && ui
                            .add(egui::Button::new("×").frame(false).small())
                            .named(&tr("pane.close_tab_named").replace("{name}", &tab.title()))
                            .on_hover_text(tr("pane.close_tab_tip"))
                            .clicked()
                    {
                        close = Some(i);
                    }
                }
                if ui
                    .add(egui::Button::new("+").frame(false))
                    .tip(tr("pane.new_tab_tip"))
                    .clicked()
                {
                    out.push(Action::NewTab);
                }
            });
        });
    if let Some(i) = select {
        pane.active = i;
    }
    if let Some((from, to)) = moved {
        pane.move_tab(from, to);
    }
    if let Some(i) = close {
        pane.close_tab(i);
    }
}

/// `Ui::dnd_drag_source` without its own Tab stop: the dragged tab follows the pointer, the
/// keyboard reaches only the tab itself.
fn drag_source<R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    payload: (usize, usize),
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    if ui.ctx().is_being_dragged(id) {
        egui::DragAndDrop::set_payload(ui.ctx(), payload);
        let layer = egui::LayerId::new(egui::Order::Tooltip, id);
        let r = ui.scope_builder(egui::UiBuilder::new().layer_id(layer), add);
        if let Some(at) = ui.ctx().pointer_interact_pos() {
            let delta = at - r.response.rect.center();
            ui.ctx()
                .transform_layer_shapes(layer, egui::emath::TSTransform::from_translation(delta));
        }
        r
    } else {
        let r = ui.scope(add);
        let drag =
            (ui.interact(r.response.rect, id, Sense::DRAG)).on_hover_cursor(egui::CursorIcon::Grab);
        egui::InnerResponse::new(r.inner, drag | r.response)
    }
}

fn nav_bar(ui: &mut egui::Ui, pane: &mut Pane, out: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        // The tab itself (history), not its keyboard column.
        let tab = &pane.tabs[pane.active];
        let nav = |ui: &mut egui::Ui, enabled: bool, text: &str, tip: &str| {
            ui.add_enabled(enabled, egui::Button::new(text).frame(false))
                .tip(tip)
                .clicked()
        };
        // Task 65: what the Finder style's toolbar shows is not repeated here.
        let toolbar = |item| crate::toolbar::shows(ui.ctx(), item);
        let (arrows, views) = (
            !toolbar(crate::toolbar::Item::Navigation),
            !toolbar(crate::toolbar::Item::Views),
        );
        let back = !tab.history.is_empty() || !tab.columns.cols.is_empty();
        if arrows && nav(ui, back, "⏴", tr("pane.back_tip")) {
            out.push(Action::Back);
        }
        if arrows && nav(ui, !tab.future.is_empty(), "⏵", tr("pane.forward_tip")) {
            out.push(Action::Forward);
        }
        if nav(ui, tab.dir.parent().is_some(), "⏶", tr("pane.up_tip")) {
            out.push(Action::Up);
        }
        if nav(ui, true, "⟳", tr("pane.refresh_tip")) {
            out.push(Action::Refresh);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for (mode, text, tip) in [
                (ViewMode::Sizes, "pane.sizes", "pane.sizes_tip"),
                (ViewMode::Media, "pane.media", "pane.media_tip"),
                (ViewMode::Gallery, "pane.gallery", "pane.gallery_tip"),
                (ViewMode::Columns, "pane.columns", "pane.columns_tip"),
                (ViewMode::Grid, "pane.grid", "pane.grid_tip"),
                (ViewMode::Details, "pane.details", "pane.details_tip"),
            ]
            .into_iter()
            .filter(|_| views)
            {
                if ui
                    .selectable_label(pane.view == mode, tr(text))
                    .on_hover_text(tr(tip))
                    .clicked()
                {
                    pane.view = mode;
                }
            }
            if pane.tab().loading {
                crate::anim::spinner(ui);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                path_box(ui, pane, out)
            });
        });
    });
}

/// The pane's search box: its first character opens a search tab under this folder
/// (`Action::SearchIn`), which takes the typing over; the box itself stays empty. An IME
/// composition stays in the box until it is committed.
fn search_box(ui: &mut egui::Ui, out: &mut Vec<Action>) {
    let id = ui.id().with("pane-search");
    let (mut text, mut composing): (String, bool) = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    let r = ui
        .add(
            egui::TextEdit::singleline(&mut text)
                .desired_width(160.0)
                .hint_text(tr("pane.search_hint")),
        )
        .named(tr("pane.search_name"));
    ui.input(|i| {
        for e in &i.events {
            if let egui::Event::Ime(ime) = e {
                composing = matches!(ime, egui::ImeEvent::Preedit(t) if !t.is_empty());
            }
        }
    });
    if r.lost_focus() {
        (text, composing) = Default::default();
    }
    if !text.is_empty() && !composing {
        out.push(Action::SearchIn(std::mem::take(&mut text)));
    }
    ui.data_mut(|d| d.insert_temp(id, (text, composing)));
}

fn path_box(ui: &mut egui::Ui, pane: &mut Pane, out: &mut Vec<Action>) {
    if let Some(text) = &mut pane.path_edit {
        let r = ui.add(
            egui::TextEdit::singleline(text)
                .desired_width(f32::INFINITY)
                .hint_text(tr("pane.path_hint")),
        );
        if std::mem::take(&mut pane.focus_path) {
            r.request_focus();
            // Select all, so typing replaces the shown path.
            let mut state = egui::TextEdit::load_state(ui.ctx(), r.id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(text.chars().count()),
                )));
            state.store(ui.ctx(), r.id);
        }
        if r.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Enter)) {
                if let Some(to) = parse_path(text, &pane.tabs[pane.active].dir) {
                    out.push(Action::OpenPath(to));
                }
            }
            pane.path_edit = None;
        }
        return;
    }
    let mut crumbs = Vec::new();
    let mut cur = Some(pane.tab().dir.clone());
    while let Some(dir) = cur {
        cur = dir.parent();
        crumbs.push(dir);
    }
    crumbs.reverse();
    let parts: Vec<(VPath, String)> = (crumbs.into_iter().enumerate())
        .map(|(i, dir)| {
            let label = crumb_label(&dir, i);
            (dir, label)
        })
        .collect();
    // Whole parts from the right, as many as fit; the rest behind "…". Nothing is drawn
    // outside the space left of the view buttons, however narrow the pane.
    let avail = ui.available_width().max(0.0);
    let gap = 2.0;
    let font = egui::TextStyle::Button.resolve(ui.style());
    let pad = 2.0 * ui.spacing().button_padding.x;
    let text_w = |t: &str| {
        ui.fonts(|f| {
            (f.layout_no_wrap(t.to_owned(), font.clone(), egui::Color32::WHITE))
                .size()
                .x
        })
    };
    let sep = text_w("›") + 2.0 * gap;
    let more = text_w("…") + pad + sep;
    let widths: Vec<f32> = parts.iter().map(|(_, l)| text_w(l) + pad).collect();
    let mut first = parts.len() - 1;
    let mut used = widths[first];
    while first > 0 {
        let wider = used + sep + widths[first - 1];
        let reserve = if first > 1 { more } else { 0.0 };
        if wider + reserve > avail {
            break;
        }
        used = wider;
        first -= 1;
    }
    // No room for even a shortened current folder: every part is behind "…".
    if used > avail && avail < more + pad + text_w("abc…") {
        first = parts.len();
    }
    let h = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        egui::vec2(avail, h),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
            ui.spacing_mut().item_spacing.x = gap;
            if first > 0 {
                ui.menu_button("…", |ui| {
                    // The nearest parent first; a deep path scrolls (the menu never does).
                    let max = 0.6 * ui.ctx().screen_rect().height();
                    egui::ScrollArea::vertical().max_height(max).show(ui, |ui| {
                        for (dir, label) in parts[..first].iter().rev() {
                            if ui.button(label.as_str()).clicked() {
                                out.push(Action::Navigate(dir.clone()));
                                ui.close_menu();
                            }
                        }
                    });
                })
                .response
                .tip(tr("pane.rest_of_path"));
                if first < parts.len() {
                    ui.weak("›");
                }
            }
            let last = parts.len() - 1;
            for (i, (dir, label)) in parts.iter().enumerate().skip(first) {
                if i > first {
                    ui.weak("›");
                }
                // The current folder alone may still be too long: it ends in "…".
                let button = egui::Button::new(label.as_str()).frame(false);
                let button = if i == last { button.truncate() } else { button };
                let mut r = ui.add(button);
                if let Some(full) = crate::devices::node_location(dir) {
                    r = r.on_hover_text(full);
                }
                if r.clicked() {
                    out.push(Action::Navigate(dir.clone()));
                } else if r.middle_clicked() {
                    out.push(Action::NewTabAt(dir.clone()));
                }
            }
            let size = egui::vec2(ui.available_width().max(0.0), h);
            let empty = ui.allocate_response(size, Sense::click());
            if empty
                .named(tr("pane.type_path"))
                .on_hover_text(tr("pane.click_to_type_path"))
                .clicked()
            {
                pane.edit_path();
            }
        },
    );
}

/// The text of path bar part `i` (0: the root) for `dir`.
pub(crate) fn crumb_label(dir: &VPath, i: usize) -> String {
    // A device's name and a shared source's label, not their ids.
    if let Some(node) = crate::devices::node_crumb(dir) {
        return node;
    }
    match dir.name() {
        name if i > 0 && !name.is_empty() => name.to_owned(),
        // Task 29: a library source root reads as its label.
        _ if dir.scheme == keel_vfs::library::SCHEME => crate::library::label_of(&dir.authority)
            .map(|l| tr("pane.library_crumb").replace("{name}", &l))
            .unwrap_or_else(|| dir.display()),
        // The Recycle Bin / Trash by its name, as in its tab, not `trash:///`.
        _ if dir.scheme == keel_vfs::trashbin::SCHEME => keel_vfs::trashbin::label().to_owned(),
        _ => dir.display(),
    }
}

fn filter_bar(ui: &mut egui::Ui, pane: &mut Pane, out: &mut Vec<Action>) {
    if !pane.tab().filter_open {
        return;
    }
    let focus = std::mem::take(&mut pane.focus_filter);
    let tab = pane.tab_mut();
    ui.horizontal(|ui| {
        ui.label(tr("pane.filter"));
        let id = ui.id().with("filter");
        // List keys keep working while typing a filter.
        if ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                for (key, nav) in [
                    (Key::ArrowUp, Nav::Prev),
                    (Key::ArrowDown, Nav::Next),
                    (Key::PageUp, Nav::PageUp),
                    (Key::PageDown, Nav::PageDown),
                ] {
                    if i.consume_key(Modifiers::NONE, key) {
                        out.push(Action::Move(nav, i.modifiers.shift));
                    }
                }
            });
        }
        let r = ui.add(
            egui::TextEdit::singleline(&mut tab.filter)
                .id(id)
                .desired_width(220.0)
                .hint_text(tr("pane.filter_hint")),
        );
        if focus {
            r.request_focus();
            // Put the caret after the character that opened the filter.
            if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
                let end = egui::text::CCursor::new(tab.filter.chars().count());
                state
                    .cursor
                    .set_char_range(Some(egui::text::CCursorRange::one(end)));
                state.store(ui.ctx(), id);
            }
        }
        let close = ui.small_button("×").tip(tr("pane.clear_filter")).clicked();
        if close || (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape))) {
            tab.filter.clear();
            tab.filter_open = false;
        } else if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && tab.cursor.is_none()
        {
            out.push(Action::Move(Nav::Home, false));
        }
    });
}

/// Context menu shared by both views. `entry`: opened on this entry, not empty space;
/// search result rows add Open location; archive files add the extract items.
pub fn context_menu(
    ui: &mut egui::Ui,
    tab: &Tab,
    entry: Option<&keel_vfs::Entry>,
    out: &mut Vec<Action>,
) {
    if tab.is_trash() {
        return crate::trash_ui::context_menu(ui, entry, out);
    }
    let on_item = entry.is_some();
    // Shift+right-click on an item opens the Windows menu itself, as in Explorer.
    #[cfg(windows)]
    if on_item
        && ui.input(|i| i.modifiers.shift && i.pointer.secondary_clicked())
        && crate::shell_menu::targets(tab).is_ok()
    {
        out.push(Action::ShellMenu {
            extended: true,
            keyboard: false,
        });
        ui.close_menu();
        return;
    }
    let search = tab.is_search();
    let mut item = |ui: &mut egui::Ui, text: &str, shortcut: &str, action: Action| {
        let keys = crate::keymap::shortcut(ui.ctx(), &action, shortcut);
        let button = egui::Button::new(text).shortcut_text(keys);
        if ui.add(button).clicked() {
            out.push(action);
            ui.close_menu();
        }
    };
    if search {
        if on_item {
            item(ui, tr("menu.omit"), "", Action::OmitResults(false));
            item(
                ui,
                tr("menu.omit_temporarily"),
                "",
                Action::OmitResults(true),
            );
        }
        item(ui, tr("menu.manage_omissions"), "", Action::ManageOmissions);
        item(ui, tr("menu.show_omitted"), "", Action::ShowOmitted);
        ui.separator();
    }
    if on_item {
        item(ui, tr("menu.open"), "Enter", Action::Enter);
        let recent: crate::settings::OpenWith = ui
            .ctx()
            .data(|d| d.get_temp(egui::Id::new("keel-open-with")))
            .unwrap_or_default();
        let apps = entry.map_or(&[][..], |e| recent.recent(&e.ext));
        if apps.is_empty() {
            item(ui, tr("menu.open_with"), "Ctrl+Shift+O", Action::OpenWith);
        } else {
            ui.menu_button(tr("menu.open_with_menu"), |ui| {
                for app in apps.iter().take(5) {
                    let label = crate::platform::app_label(app);
                    item(ui, &label, "", Action::OpenWithRecent(app.clone()));
                }
                ui.separator();
                item(ui, tr("menu.choose_app"), "Ctrl+Shift+O", Action::OpenWith);
            });
        }
        if search {
            item(
                ui,
                tr("menu.open_location"),
                "Ctrl+Enter",
                Action::OpenLocation,
            );
        }
        let collections: Option<Vec<keel_core::Collection>> =
            ui.ctx().data(|d| d.get_temp(collections_id())).flatten();
        if let Some(collections) = collections {
            use crate::library::LibCmd;
            ui.menu_button(tr("pane.add_to_collection"), |ui| {
                for c in &collections {
                    let add = Action::Library(LibCmd::AddToCollection(c.id));
                    item(ui, &c.name, "", add);
                }
                if !collections.is_empty() {
                    ui.separator();
                }
                let new = Action::Library(LibCmd::NewCollection { add: true });
                item(ui, tr("sidebar_collections.new"), "", new);
            });
            if tab.collection().is_some() {
                let remove = Action::Library(LibCmd::RemoveFromCollection);
                item(ui, tr("pane.remove_from_collection"), "", remove);
            }
        }
        if let Some(e) = entry.filter(|e| crate::jobs::is_archive_file(e)) {
            ui.separator();
            item(ui, tr("menu.extract_here"), "", Action::ExtractHere);
            let folder = tr("menu.extract_to_folder_named")
                .replace("{name}", crate::jobs::archive_stem(&e.name));
            item(ui, &folder, "", Action::ExtractToFolder);
            item(ui, tr("menu.extract_to"), "", Action::ExtractTo);
            item(ui, tr("menu.extract_to_other"), "", Action::ExtractToOther);
        }
        if entry.is_some_and(|e| {
            e.kind != keel_vfs::Kind::Dir && crate::image_convert::supported(&e.path)
        }) {
            item(ui, tr("menu.convert_image"), "", Action::ConvertImage);
        }
        if entry.is_some_and(|e| {
            e.kind != keel_vfs::Kind::Dir && crate::video_convert::supported(&e.path)
        }) {
            item(ui, tr("menu.convert_media"), "", Action::ConvertVideo);
        }
        if entry.is_some() && {
            let targets = tab.targets();
            targets.len() >= 2
                && targets.iter().all(|e| {
                    e.kind != keel_vfs::Kind::Dir && crate::video_convert::supported(&e.path)
                })
        } {
            item(ui, tr("menu.join_media"), "", Action::JoinMedia);
        }
        if entry.is_some() && {
            let targets = tab.targets();
            targets.len() >= 2 && targets.iter().all(|e| crate::pdf_merge::is_pdf(&e.path))
        } {
            item(ui, tr("menu.merge_pdfs"), "", Action::MergePdfs);
        }
        if entry.is_some() && {
            let targets = tab.targets();
            !targets.is_empty()
                && targets.iter().all(|e| {
                    e.kind != keel_vfs::Kind::Dir && crate::image_convert::supported(&e.path)
                })
        } {
            item(ui, tr("menu.images_to_pdf"), "", Action::ImagesToPdf);
        }
        if entry.is_some() && {
            let targets = tab.targets();
            targets.len() == 1 && crate::pdf_merge::is_pdf(&targets[0].path)
        } {
            item(ui, tr("menu.split_pdf"), "", Action::SplitPdf);
            item(ui, tr("menu.rotate_pages"), "", Action::RotatePdfPages);
            item(ui, tr("menu.remove_pages"), "", Action::RemovePdfPages);
            item(ui, tr("menu.extract_pages"), "", Action::ExtractPdfPages);
            item(ui, tr("menu.number_pages"), "", Action::NumberPdfPages);
            item(ui, tr("menu.stamp_pages"), "", Action::StampPdfPages);
            item(ui, tr("menu.insert_pages"), "", Action::InsertPdfPages);
            item(ui, tr("menu.pdf_to_images"), "", Action::PdfToImages);
            item(ui, tr("menu.pdf_to_text"), "", Action::PdfToText);
        }
        ui.separator();
        item(ui, tr("menu.copy"), "Ctrl+C", Action::Copy);
        item(ui, tr("menu.cut"), "Ctrl+X", Action::Cut);
    }
    item(ui, tr("menu.paste"), "Ctrl+V", Action::Paste);
    let folder = entry.map_or_else(
        || Some(tab.dir.clone()),
        |e| (e.kind == keel_vfs::Kind::Dir).then(|| e.path.clone()),
    );
    if let Some(a) = folder.and_then(|d| crate::mount_ui::folder_action(&d)) {
        item(ui, tr("menu.mount_folder"), "", a);
    }
    item(ui, tr("menu.copy_path"), "", Action::CopyPath);
    if on_item {
        item(ui, tr("menu.copy_name"), "", Action::CopyName);
    }
    if let Some(e) = entry.filter(|e| crate::clouds::can_link(ui.ctx(), e)) {
        item(
            ui,
            tr("menu.copy_link"),
            "",
            Action::CopyLink(e.path.clone()),
        );
    }
    // Task 56: Folder color, Folder icon (a file: File icon).
    let mut styled = Vec::new();
    if let Some(e) = entry {
        ui.separator();
        let dir = e.kind == keel_vfs::Kind::Dir;
        crate::folder_style::menu(ui, &e.path, dir, &mut styled);
    }
    if on_item {
        ui.separator();
        if let Some(e) = entry.filter(|e| e.kind == keel_vfs::Kind::Dir) {
            let pin = crate::sidebar_prefs::SidebarCmd::PinFolder(e.path.clone());
            item(ui, tr("menu.add_to_sidebar"), "", Action::Sidebar(pin));
        }
        item(ui, tr("menu.rename"), "F2", Action::Rename);
        item(ui, tr("menu.bulk_rename"), "Ctrl+F2", Action::BulkRename);
        item(ui, tr("menu.delete"), "Del", Action::Delete);
        // Task 85: never on a key, never the menu's own Delete.
        if tab.dir.to_local_path().is_some() {
            ui.menu_button(tr("menu.more_delete"), |ui| {
                let now = Action::System(crate::system_cleanup::SysCmd::DeletePermanently);
                item(ui, tr("menu.delete_permanently"), "", now);
            });
        }
        // Task 60: folder operations, as library plans (local folders and library views).
        if tab.dir.to_local_path().is_some() || tab.dir.scheme == "library" {
            use crate::folder_ops::Kind;
            let op = |k| Action::Library(crate::library::LibCmd::FolderOp(k));
            ui.menu_button(tr("menu.folder_operations"), |ui| {
                if entry.is_some_and(|e| e.kind == keel_vfs::Kind::Dir) {
                    item(ui, tr("menu.merge_into"), "", op(Kind::Merge));
                    item(ui, tr("menu.flatten"), "", op(Kind::Flatten));
                    item(ui, tr("menu.organize_by"), "", op(Kind::Organize));
                    item(ui, tr("menu.remove_empty"), "", op(Kind::RemoveEmpty));
                    item(ui, tr("menu.folder_dates"), "", op(Kind::FolderDates));
                }
                item(ui, tr("menu.attributes"), "", op(Kind::Attributes));
                item(ui, tr("menu.create_link"), "", op(Kind::Link));
            });
        }
        ui.separator();
        item(
            ui,
            tr("menu.send_spacedrop"),
            "",
            Action::Devices(crate::devices::DevCmd::SendSelection),
        );
        // Zips are made in local folders only (not inside an archive or on a remote).
        if tab.dir.to_local_path().is_some() {
            let add = tr("menu.add_to_named").replace("{name}", &crate::jobs::zip_name(tab));
            item(ui, &add, "", Action::AddToZip);
            item(ui, tr("menu.compress_to_zip"), "", Action::CompressToZip);
            // Task 85: NTFS and WOF compression.
            if cfg!(windows) {
                item(ui, tr("menu.compress_ntfs"), "", Action::Compress);
            }
        }
        if let Some((archive, _)) = crate::jobs::add_target(&tab.targets()) {
            item(
                ui,
                &tr("menu.add_to_archive_named").replace("{name}", &archive.name),
                "",
                Action::AddToArchive,
            );
        }
    }
    ui.separator();
    item(ui, tr("menu.new_folder"), "Ctrl+Shift+N", Action::NewFolder);
    item(ui, tr("menu.new_file"), "", Action::NewFile);
    ui.separator();
    item(ui, tr("menu.select_all"), "Ctrl+A", Action::SelectAll);
    item(ui, tr("menu.invert_selection"), "", Action::InvertSelection);
    // Task 77: the shown rows as an EFU, CSV, TXT, M3U or JSON file.
    let export = Action::FileList(crate::filelist_ui::FileListCmd::Export);
    item(
        ui,
        if search {
            tr("menu.export_results")
        } else {
            tr("menu.export_list")
        },
        "",
        export,
    );
    // A file list tab: edit the list and write it back.
    if tab.filelist.is_some() {
        let remove = Action::FileList(crate::filelist_ui::FileListCmd::RemoveSelected);
        ui.add_enabled_ui(!tab.selected.is_empty(), |ui| {
            item(ui, tr("menu.remove_from_list"), "", remove);
        });
        let add = Action::FileList(crate::filelist_ui::FileListCmd::AddFiles);
        item(ui, tr("menu.add_to_list"), "", add);
        let import = Action::FileList(crate::filelist_ui::FileListCmd::Import);
        item(ui, tr("menu.import_list"), "", import);
        let missing = Action::FileList(crate::filelist_ui::FileListCmd::RemoveMissing);
        item(ui, tr("menu.remove_missing"), "", missing);
        let dups = Action::FileList(crate::filelist_ui::FileListCmd::RemoveDuplicates);
        item(ui, tr("menu.remove_duplicates"), "", dups);
        let update = Action::FileList(crate::filelist_ui::FileListCmd::Update);
        item(ui, tr("menu.update_list"), "", update);
        let columns = tab.filelist.as_ref().map(|l| l.list().columns.clone());
        if let Some(columns) = columns.filter(|c| !c.is_empty()) {
            ui.menu_button(tr("menu.remove_column"), |ui| {
                for (i, name) in columns.iter().enumerate() {
                    let cmd = crate::filelist_ui::FileListCmd::RemoveColumn(i);
                    item(ui, name, "", Action::FileList(cmd));
                }
            });
            ui.menu_button(tr("menu.rename_column"), |ui| {
                for (i, name) in columns.iter().enumerate() {
                    let cmd = crate::filelist_ui::FileListCmd::RenameColumn(i);
                    item(ui, name, "", Action::FileList(cmd));
                }
            });
            ui.menu_button(tr("menu.edit_value"), |ui| {
                for (i, name) in columns.iter().enumerate() {
                    let cmd = crate::filelist_ui::FileListCmd::EditValue(i);
                    item(ui, name, "", Action::FileList(cmd));
                }
            });
            if columns.len() >= 2 {
                for (key, right) in [
                    ("menu.move_column_left", false),
                    ("menu.move_column_right", true),
                ] {
                    ui.menu_button(tr(key), |ui| {
                        for (i, name) in columns.iter().enumerate() {
                            if (right && i + 1 < columns.len()) || (!right && i > 0) {
                                let cmd = crate::filelist_ui::FileListCmd::MoveColumn(i, right);
                                item(ui, name, "", Action::FileList(cmd));
                            }
                        }
                    });
                }
            }
        }
        let add_column = Action::FileList(crate::filelist_ui::FileListCmd::AddColumn);
        item(ui, tr("menu.add_column"), "", add_column);
        let save = Action::FileList(crate::filelist_ui::FileListCmd::Save);
        item(ui, tr("menu.save_list"), "", save);
    }
    ui.separator();
    item(ui, tr("menu.reveal"), "", Action::RevealInSystem);
    item(ui, tr("menu.open_terminal"), "", Action::OpenTerminal);
    // Task 85: user-defined cleanups (Settings → Cleanups), for the item or the folder.
    if tab.dir.to_local_path().is_some() {
        let cleanups: Vec<crate::cleanups::UserCleanup> = ui
            .ctx()
            .data(|d| d.get_temp(egui::Id::new(crate::cleanups::MENU_ID)))
            .unwrap_or_default();
        let fits = |c: &crate::cleanups::UserCleanup| match entry {
            Some(e) if e.kind == keel_vfs::Kind::Dir => c.folders || c.drives,
            Some(_) => c.files,
            None => c.folders || c.drives,
        };
        ui.menu_button(tr("menu.cleanups"), |ui| {
            for (i, c) in cleanups.iter().enumerate().filter(|(_, c)| fits(c)) {
                item(ui, &c.title, "", Action::RunCleanup(i));
            }
            if !cleanups.is_empty() {
                ui.separator();
            }
            item(ui, tr("menu.edit_cleanups"), "", Action::CleanupSettings);
        });
    }
    if !search {
        item(
            ui,
            tr("menu.calculate_sizes"),
            "",
            Action::CalculateSizes { fresh: true },
        );
    }
    item(ui, tr("menu.get_info"), "", Action::Properties);
    #[cfg(windows)]
    if on_item {
        ui.separator();
        let shell = Action::ShellMenu {
            extended: false,
            keyboard: false,
        };
        match crate::shell_menu::targets(tab) {
            Ok(_) => item(ui, tr("menu.more_options"), "Shift+F10", shell),
            Err(why) => {
                // Shown, not a tooltip: egui shows none on a disabled menu item.
                let keys = crate::keymap::shortcut(ui.ctx(), &shell, "Shift+F10");
                let b = egui::Button::new(tr("menu.more_options")).shortcut_text(keys);
                ui.add_enabled(false, b);
                ui.add(egui::Label::new(egui::RichText::new(why).small().weak()).wrap());
            }
        }
    }
    out.extend(styled);
    // Task 67: the color dots toggle Finder-colored tags on the selection; then Tags….
    if on_item {
        ui.separator();
        crate::tag_dots::menu_row(ui, &tab.targets(), out);
    }
}

/// Keeps the inline rename box focused. The frame it takes the focus the name's stem is
/// selected (a folder's whole name), so typing replaces the name and keeps the extension,
/// as in Explorer and Finder.
pub fn rename_focus(r: &egui::Response, text: &str, dir: bool) {
    if r.has_focus() {
        return;
    }
    r.request_focus();
    let end = match text.rfind('.') {
        Some(i) if i > 0 && !dir => text[..i].chars().count(),
        _ => text.chars().count(),
    };
    let mut state = egui::TextEdit::load_state(&r.ctx, r.id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(0),
            egui::text::CCursor::new(end),
        )));
    state.store(&r.ctx, r.id);
}

/// Shared row/tile click handling: select, double-click opens, middle-click new tab.
pub fn handle_click(
    r: &egui::Response,
    tab: &mut Tab,
    entry: &keel_vfs::Entry,
    out: &mut Vec<Action>,
) {
    let mods = r.ctx.input(|i| i.modifiers);
    if r.hovered() {
        crate::hover::stash(&r.ctx, entry);
    }
    if r.double_clicked() {
        tab.click(&entry.name, false, false);
        out.push(Action::Enter);
    } else if r.clicked() {
        tab.click(&entry.name, mods.command, mods.shift);
    } else if r.secondary_clicked() && !tab.selected.contains(&entry.name) {
        tab.click(&entry.name, false, false);
    } else if r.middle_clicked() && entry.kind == keel_vfs::Kind::Dir {
        out.push(Action::NewTabAt(entry.path.clone()));
    }
}

/// A row or tile for screen readers (`a11y::item`): its name, size (or "folder") and
/// modified date; the cursor row of the pane with the keys holds the keyboard focus.
pub fn a11y_item(ui: &egui::Ui, r: &egui::Response, tab: &Tab, e: &keel_vfs::Entry, keys: bool) {
    let size = if e.kind == keel_vfs::Kind::Dir {
        "folder".to_owned()
    } else {
        view_details::size_text(e)
    };
    let date = view_details::date_text(e);
    let parts = [tab.shown_name(e), size.as_str(), date.as_str()];
    let label: Vec<&str> = parts.into_iter().filter(|s| !s.is_empty()).collect();
    let at_cursor = tab.cursor.as_deref() == Some(e.name.as_str());
    if at_cursor {
        // Where Shift+F10 opens the Windows menu.
        ui.ctx()
            .data_mut(|d| d.insert_temp(crate::shell_menu::row_id(tab), r.rect));
    }
    let cursor = keys && at_cursor;
    crate::a11y::item(
        ui,
        r,
        &label.join(", "),
        tab.selected.contains(&e.name),
        cursor,
    );
}

/// In-app drag payload: entries dragged out of pane `pane` showing folder `dir`.
pub struct DragPayload {
    pub pane: usize,
    pub dir: VPath,
    pub paths: Vec<VPath>,
}

impl DragPayload {
    /// Dropping this on the archive `archive`: add to it (entries from inside an archive
    /// are not files on disk, so they extract nowhere and the drop is ignored).
    pub fn add_action(&self, archive: VPath) -> Action {
        match crate::jobs::ArchiveSrc::picked(&self.dir, &self.paths) {
            Some(_) => Action::Drop {
                paths: Vec::new(),
                from: None,
                dst: archive,
            },
            None => Action::AddTo {
                archive,
                src: self.paths.clone(),
            },
        }
    }
    /// Dropping this on `dst`: entries dragged out of an archive extract, others copy/move.
    pub fn action(&self, dst: VPath) -> Action {
        match crate::jobs::ArchiveSrc::picked(&self.dir, &self.paths) {
            Some(src) => Action::Extract { src, dst },
            None => Action::Drop {
                paths: self.paths.clone(),
                from: Some((self.pane, self.dir.clone())),
                dst,
            },
        }
    }
}

/// Where the context menu finds the library's collections (None: the library is closed).
pub fn collections_id() -> egui::Id {
    egui::Id::new("keel-collections")
}

/// Dropping `drag` in pane `pane` showing a collection, before `before` (None: the end):
/// the collection's own items reorder. None for any other drop.
pub fn collection_drop(
    drag: &DragPayload,
    pane: usize,
    tab: &Tab,
    before: Option<&VPath>,
) -> Option<Action> {
    let id = tab.collection()?;
    (drag.pane == pane && drag.dir == tab.dir).then(|| {
        Action::Library(crate::library::LibCmd::MoveInCollection {
            id,
            paths: drag.paths.clone(),
            before: before.cloned(),
        })
    })
}

/// Shared row/tile drag handling: a drag starts with the row's selection (selecting the
/// row first if needed); folders accept drops. In a collection's tab every row accepts
/// its own items: they move before it.
pub fn drag_and_drop(
    r: &egui::Response,
    pane: usize,
    tab: &mut Tab,
    entry: &keel_vfs::Entry,
    out: &mut Vec<Action>,
) {
    if r.drag_started() {
        if !tab.selected.contains(&entry.name) {
            tab.click(&entry.name, false, false);
        }
        let paths = tab.targets().iter().map(|e| e.path.clone()).collect();
        r.dnd_set_drag_payload(DragPayload {
            pane,
            dir: tab.dir.clone(),
            paths,
        });
    }
    if tab.collection().is_some() {
        if let Some(p) = r.dnd_hover_payload::<DragPayload>() {
            if p.pane == pane && !p.paths.contains(&entry.path) {
                // A line above the row: where the items go.
                let stroke = r.ctx.style().visuals.selection.stroke;
                let y = r.rect.top();
                r.ctx
                    .layer_painter(egui::LayerId::new(egui::Order::Foreground, r.id))
                    .hline(r.rect.x_range(), y, stroke);
            }
        }
        if let Some(p) = r.dnd_release_payload::<DragPayload>() {
            if !p.paths.contains(&entry.path) {
                out.extend(collection_drop(&p, pane, tab, Some(&entry.path)));
            }
        }
        return;
    }
    // A file list tab only adds rows: every row takes a drop as one on the list itself.
    if tab.filelist.is_some() {
        if let Some(p) = r.dnd_release_payload::<DragPayload>() {
            out.push(p.action(tab.dir.clone()));
        }
        return;
    }
    let archive = crate::jobs::is_addable_archive(entry);
    if entry.kind != keel_vfs::Kind::Dir && !archive {
        return;
    }
    if let Some(p) = r.dnd_hover_payload::<DragPayload>() {
        if !p.paths.contains(&entry.path) {
            let stroke = r.ctx.style().visuals.selection.stroke;
            r.ctx
                .layer_painter(egui::LayerId::new(egui::Order::Foreground, r.id))
                .rect_stroke(r.rect, 3.0, stroke, egui::StrokeKind::Inside);
            // Phase 14 Task 67: resting here opens the folder.
            if !archive {
                crate::spring::hovered(&r.ctx, pane, &entry.path);
            }
        }
    }
    if let Some(p) = r.dnd_release_payload::<DragPayload>() {
        if !p.paths.contains(&entry.path) {
            out.push(if archive {
                p.add_action(entry.path.clone())
            } else {
                p.action(entry.path.clone())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QA walkthrough 2026-10-10: the Recycle Bin's path bar said "trash:///".
    #[test]
    fn the_trash_root_crumb_is_its_name() {
        let label = crumb_label(&keel_vfs::trashbin::root(), 0);
        assert_eq!(label, keel_vfs::trashbin::label());
        let local = VPath::local(std::env::temp_dir().join("x"));
        assert_eq!(crumb_label(&local, 2), "x");
    }

    #[test]
    fn tabs_close_and_reorder_keep_the_active_tab() {
        let dir = |p: &str| VPath::parse(&format!("mem://t{p}")).unwrap();
        let mut pane = Pane::new(dir("/a"));
        pane.tabs.push(Tab::new(dir("/b")));
        pane.tabs.push(Tab::new(dir("/c")));
        pane.active = 2;
        pane.move_tab(0, 2);
        assert_eq!(pane.tab().dir, dir("/c"));
        pane.close_tab(pane.active);
        pane.close_tab(0);
        pane.close_tab(0);
        assert_eq!(pane.tabs.len(), 1);
        assert_eq!(pane.tab().dir, dir("/a"));
    }

    /// Polish backlog: two tabs on one folder; moving the other one keeps the active one.
    #[test]
    fn move_tab_tracks_the_active_tab_by_index() {
        let d = VPath::parse("mem://t/same").unwrap();
        let mut pane = Pane::new(d.clone());
        pane.tabs.push(Tab::new(d.clone()));
        pane.tabs.push(Tab::new(d.clone()));
        pane.tabs[1].filter = "active".into();
        pane.active = 1;
        let active = |p: &Pane| p.tab().filter.as_str().to_owned();
        for (from, to) in [(0, 2), (2, 0), (1, 2), (0, 1), (2, 1)] {
            pane.move_tab(from, to);
            assert_eq!(active(&pane), "active", "move {from} -> {to}");
        }
        // A search tab and a folder tab on the same folder.
        let mut pane = Pane::new(d.clone());
        pane.tabs.push(Tab::search(d.clone()));
        pane.active = 0;
        pane.move_tab(1, 0);
        assert!(!pane.tab().is_search());
    }

    #[test]
    fn typed_paths_resolve_against_the_pane_folder() {
        let base = VPath::local(std::env::temp_dir().join("keel-base").join("sub"));
        let parent = base.parent().unwrap();
        assert_eq!(parse_path("x/y", &base), Some(base.join("x").join("y")));
        assert_eq!(parse_path("..", &base), Some(parent.clone()));
        assert_eq!(parse_path("../other", &base), Some(parent.join("other")));
        assert_eq!(parse_path(" \"./z\" ", &base), Some(base.join("z")));
        assert_eq!(parse_path("", &base), None);
        let remote = VPath::parse("sftp://host/home/me").unwrap();
        assert_eq!(
            parse_path("docs", &remote),
            Some(VPath::parse("sftp://host/home/me/docs").unwrap())
        );
        assert_eq!(
            parse_path("sftp://other/x", &remote),
            Some(VPath::parse("sftp://other/x").unwrap())
        );
        if cfg!(windows) {
            assert_eq!(parse_path("d:", &base), Some(VPath::local("d:\\")));
            assert_eq!(
                parse_path(r"C:\Windows", &base),
                Some(VPath::local(r"C:\Windows"))
            );
            let drive_root = {
                let mut d = base.clone();
                while let Some(p) = d.parent() {
                    d = p;
                }
                d
            };
            assert_eq!(parse_path(r"\Users", &base), Some(drive_root.join("Users")));
            // `X:dir` is `X:\dir`.
            assert_eq!(
                parse_path("d:Users", &base),
                Some(VPath::local(r"d:\Users"))
            );
            assert_eq!(parse_path("D:/x", &base), Some(VPath::local(r"D:\x")));
        } else {
            assert_eq!(parse_path("/etc", &base), Some(VPath::local("/etc")));
        }
        let home = VPath::local(directories::BaseDirs::new().unwrap().home_dir());
        assert_eq!(parse_path("~", &base), Some(home.clone()));
        assert_eq!(parse_path("~/docs", &base), Some(home.join("docs")));
        assert_eq!(parse_path("~x", &base), Some(base.join("~x")), "not ~user");
        assert_eq!(
            parse_path("~", &remote),
            Some(VPath::parse("sftp://host/home/me/~").unwrap()),
            "remote panes have no local home"
        );
    }

    #[test]
    fn drop_rule_moves_within_a_pane_or_with_shift() {
        assert!(drop_moves(Some(0), 0, false));
        assert!(!drop_moves(Some(0), 1, false));
        assert!(drop_moves(Some(0), 1, true));
        assert!(!drop_moves(None, 0, true), "drops from other apps copy");
    }
}
