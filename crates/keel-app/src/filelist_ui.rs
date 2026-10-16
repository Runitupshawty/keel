//! File lists in the app (Task 77): open an EFU, TXT, CSV, TSV or M3U list as a search tab
//! (File list tabs search the list's entries, not the disk: `keel_search::filelist`),
//! export the shown rows of any tab (Export dialog), and `keel filelist create|export`.

use crate::cli::{ExportArgs, FilelistCmd};
use crate::i18n::tr;
use crate::keys::Action;
use crate::state::{AppState, Msg};
use crate::tab::{Tab, TabKind};
use crate::worker;
use keel_search::filelist::{
    self, create, export, filetime_from_system, read_file, split_wildcards, CreateOptions,
    ExportOptions, FileList, Format, Limits, ListKind, ATTR_DIRECTORY, ATTR_HIDDEN,
};
use keel_search::{FileListSearcher, Query, Searcher};
use keel_vfs::{Entry, Kind, VPath};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// A file list tab answers this many rows per query (a search tab: `search_tab::MAX_HITS`).
pub const LIST_HITS: u32 = 100_000;

/// The extensions File → Open file list offers.
pub const OPEN_EXTENSIONS: &[&str] = &["efu", "txt", "csv", "tsv", "m3u", "m3u8"];

#[derive(Clone, Debug, PartialEq)]
pub enum FileListCmd {
    /// Open this file list as a tab (None: pick one first).
    Open(Option<PathBuf>),
    /// The Export dialog for the active tab's rows.
    Export,
    /// The dialog answered: pick where to save, then write.
    ExportTo {
        opts: ExportOptions,
        selection: bool,
    },
    /// Drop the active file list tab's selected rows from its list.
    RemoveSelected,
    /// Write the active file list tab's whole list back to its file.
    Save,
    /// Pick files and append them to the active file list tab's list.
    AddFiles,
    /// Pick another list file and merge its rows into the active file list tab's list.
    Import,
    /// Drop the active file list tab's rows whose local file no longer exists.
    RemoveMissing,
    /// Drop the later rows of the active file list tab's list that repeat an earlier path.
    RemoveDuplicates,
    /// Read the active file list tab's rows' sizes, dates and attributes from disk again.
    Update,
    /// Drop the active file list tab's extra column at this index from the list.
    RemoveColumn(usize),
    /// Ask for a new name for the active file list tab's extra column at this index.
    RenameColumn(usize),
    /// Name the extra column at this index of this list (refused unless it is still the
    /// active tab's).
    SetColumnName(ListRef, usize, String),
    /// Swap the active file list tab's extra column at this index with its right (true) or
    /// left (false) neighbour.
    MoveColumn(usize, bool),
    /// Ask for the name of a new, empty extra column for the active file list tab's list.
    AddColumn,
    /// Append an empty extra column with this name to this list (refused unless it is still
    /// the active tab's).
    NewColumn(ListRef, String),
    /// Ask for the value of the active file list tab's extra column at this index for its
    /// selected rows.
    EditValue(usize),
    /// Set the extra column at this index of this list (refused unless it is still the active
    /// tab's) to this value in the tab's selected rows.
    SetValue(ListRef, usize, String),
}

/// A tab's list, compared by identity: a column dialog acts only on the list it was opened
/// for, not on whichever list is active when it is confirmed.
#[derive(Clone)]
pub struct ListRef(pub Arc<FileListSearcher>);

impl std::fmt::Debug for ListRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ListRef")
    }
}

impl PartialEq for ListRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Whether `list` is still `tab`'s list.
fn is_tab_list(tab: &Tab, list: &ListRef) -> bool {
    tab.filelist
        .as_ref()
        .is_some_and(|l| Arc::ptr_eq(l, &list.0))
}

/// A writer that fails once a line passes `max` bytes (line breaks not counted), so Save
/// never writes a row the list reader would refuse.
// shortcut: counts physical lines, not a quoted multi-line record's total; values hold no
// line breaks (set_value refuses them), so a record is one line.
struct LineLimit<'a> {
    w: &'a mut dyn std::io::Write,
    max: usize,
    line: usize,
}

impl std::io::Write for LineLimit<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.w.write(buf)?;
        for &b in &buf[..n] {
            match b {
                b'\n' => self.line = 0,
                b'\r' => {}
                _ => self.line += 1,
            }
            if self.line > self.max {
                return Err(std::io::Error::other(format!(
                    "a row is longer than {} bytes, so the list could not be opened again",
                    self.max
                )));
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

pub enum FileListMsg {
    /// A list was read (pane to open it in).
    Loaded {
        pane: usize,
        path: PathBuf,
        result: Result<Arc<FileListSearcher>, String>,
    },
    /// An export finished: the file and how many rows, or why not.
    Exported(Result<(PathBuf, usize), String>),
    /// A list was written back to its file (`list`: what was written).
    Saved {
        pane: usize,
        path: PathBuf,
        list: Arc<FileListSearcher>,
        result: Result<(), String>,
    },
    /// Picked files were read for a list (`list`, `path`: the tab's list and its file when
    /// they were picked; `failed`: paths whose metadata could not be read).
    Add {
        pane: usize,
        list: Arc<FileListSearcher>,
        path: PathBuf,
        entries: Vec<filelist::Entry>,
        failed: usize,
    },
    /// Another list was read for Import and merged into `list` (the tab's list when it was
    /// picked; `name`: the imported file's name). Ok: the merge and why the imported file
    /// could not be read in full, if so.
    Imported {
        pane: usize,
        list: Arc<FileListSearcher>,
        name: String,
        result: Result<(Merged, Option<String>), ImportError>,
    },
    /// The rows of `list` whose file is gone (their display forms, as `remove_selected`
    /// compares).
    Missing {
        pane: usize,
        list: Arc<FileListSearcher>,
        missing: Vec<String>,
    },
    /// `list`'s entries read again from disk (`changed`: rows whose values changed;
    /// `missing`: local files that could not be read, their rows kept as they were).
    Updated {
        pane: usize,
        list: Arc<FileListSearcher>,
        entries: Vec<filelist::Entry>,
        changed: usize,
        missing: usize,
    },
    /// A column edit of `list` (the tab's list when it was asked) made on a worker: the
    /// edited list and its filled toast, or the i18n key of why not.
    Edited {
        pane: usize,
        list: Arc<FileListSearcher>,
        result: Result<(FileList, String), &'static str>,
    },
}

/// Why an Import added nothing.
#[derive(Debug)]
pub enum ImportError {
    /// The file could not be read.
    Read(String),
    /// The merged list would have more rows than this (`Limits::max_rows`).
    TooMany(usize),
}

/// `list`'s rows with new ones appended (`merge_rows`).
#[derive(Debug)]
pub struct Merged {
    /// The list's entries then the added ones (empty when nothing was added).
    pub entries: Vec<filelist::Entry>,
    pub added: usize,
    /// Rows left out because the list (or an earlier new row) already has their file.
    pub dups: usize,
    /// The merged list's lossy reason: the list's own, else why Save would drop or change
    /// an added row.
    pub lossy: Option<String>,
}

/// The Export dialog.
pub struct ExportDialog {
    pub format: Format,
    pub header: bool,
    pub bom: bool,
    /// Only the selected rows (offered when something is selected).
    pub selection: bool,
    pub selected: usize,
    pub shown: usize,
}

/// A row of a tab as a file list entry (attributes: folder, hidden).
fn list_entry(e: &Entry) -> filelist::Entry {
    let is_dir = e.kind == Kind::Dir;
    let mut attributes = if is_dir { ATTR_DIRECTORY } else { 0 };
    if e.hidden {
        attributes |= ATTR_HIDDEN;
    }
    filelist::Entry {
        path: e.path.display(),
        is_dir,
        size: (!is_dir).then_some(e.size),
        modified: e.modified.and_then(filetime_from_system),
        created: None,
        attributes: Some(attributes),
        extra: Vec::new(),
    }
}

/// The attribute bits `disk_entry` reads from disk; a list's other bits are kept by Update.
#[cfg(windows)]
const DISK_ATTRIBUTES: u32 = u32::MAX;
#[cfg(not(windows))]
const DISK_ATTRIBUTES: u32 = ATTR_DIRECTORY | ATTR_HIDDEN | filelist::ATTR_READONLY;

/// `path` on disk as a file list entry (links followed, as a listing would), or None when
/// its metadata cannot be read. Attributes as `keel filelist create` writes them: all of
/// them on Windows; read-only and hidden (a dot name) elsewhere.
fn disk_entry(path: &Path) -> Option<filelist::Entry> {
    let meta = std::fs::metadata(path).ok()?;
    let is_dir = meta.is_dir();
    #[cfg(windows)]
    let attributes = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & !ATTR_DIRECTORY
    };
    #[cfg(not(windows))]
    let attributes = {
        let hidden = path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'));
        let mut a = if hidden { ATTR_HIDDEN } else { 0 };
        if meta.permissions().readonly() {
            a |= filelist::ATTR_READONLY;
        }
        a
    };
    let attributes = attributes | if is_dir { ATTR_DIRECTORY } else { 0 };
    Some(filelist::Entry {
        path: VPath::local(path).display(),
        is_dir,
        size: (!is_dir).then_some(meta.len()),
        modified: meta.modified().ok().and_then(filetime_from_system),
        created: meta.created().ok().and_then(filetime_from_system),
        attributes: Some(attributes),
        extra: Vec::new(),
    })
}

/// `paths` as file list entries, and how many could not be read (a path that is not
/// UTF-8 counts: a list holds text, so it could not name the file again).
fn disk_entries(paths: &[PathBuf]) -> (Vec<filelist::Entry>, usize) {
    let entries: Vec<_> = (paths.iter())
        .filter(|p| p.to_str().is_some())
        .filter_map(|p| disk_entry(p))
        .collect();
    let failed = paths.len() - entries.len();
    (entries, failed)
}

/// The rows of `tab` to export: the selected ones (in the order shown) when `selection`,
/// else every shown row.
pub fn rows(tab: &Tab, selection: bool) -> FileList {
    let entries = tab.entries();
    let entries = (tab.visible_cached().iter())
        .map(|&i| &entries[i])
        .filter(|e| !selection || tab.selected.contains(&e.name))
        .map(list_entry)
        .collect();
    FileList {
        entries,
        ..FileList::default()
    }
}

/// The rows of `tab` to export: in a file list tab, the list's own entries for those rows
/// (extra columns, created dates, attributes and unknown sizes kept), else `rows`.
pub fn export_rows(tab: &Tab, selection: bool) -> FileList {
    let Some(list) = &tab.filelist else {
        return rows(tab, selection);
    };
    let list = list.list();
    let mut by_path = std::collections::HashMap::new();
    for e in &list.entries {
        by_path.entry(VPath::local(&e.path).display()).or_insert(e);
    }
    let entries = (rows(tab, selection).entries.iter())
        .filter_map(|r| by_path.get(&r.path).map(|&e| e.clone()))
        .collect();
    FileList {
        entries,
        columns: list.columns.clone(),
        ..FileList::default()
    }
}

/// The Export dialog's body; answers `ExportTo`.
pub fn dialog_ui(ui: &mut egui::Ui, d: &mut ExportDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("filelist_ui.export_heading"));
    ui.add_space(4.0);
    egui::ComboBox::from_label(tr("filelist_ui.format"))
        .selected_text(d.format.label())
        .show_ui(ui, |ui| {
            for f in Format::ALL {
                ui.selectable_value(&mut d.format, f, f.label());
            }
        });
    let header = match d.format {
        Format::Csv | Format::Tsv => Some(tr("filelist_ui.column_names")),
        Format::M3u | Format::M3u8 => Some(tr("filelist_ui.extm3u")),
        _ => None,
    };
    if let Some(text) = header {
        ui.checkbox(&mut d.header, text);
    }
    ui.checkbox(&mut d.bom, tr("filelist_ui.bom"));
    ui.add_enabled_ui(d.selected > 0, |ui| {
        ui.checkbox(
            &mut d.selection,
            tr("filelist_ui.selected_only")
                .replace("{selected}", &d.selected.to_string())
                .replace("{shown}", &d.shown.to_string()),
        );
    });
    ui.add_space(8.0);
    let mut out = None;
    ui.horizontal(|ui| {
        let save = ui.button(tr("filelist_ui.save_as"));
        crate::a11y::first_focus(&save);
        if save.clicked() {
            out = Some(Action::FileList(FileListCmd::ExportTo {
                opts: ExportOptions {
                    format: d.format,
                    header: d.header,
                    bom: d.bom,
                },
                selection: d.selection && d.selected > 0,
            }));
        }
        *cancel |= ui.button(tr("filelist_ui.cancel")).clicked();
    });
    out
}

/// A picker's (title, "File lists", "All files") in the UI thread's language: the picker
/// runs on a worker, which speaks English.
fn picker_texts(title: &'static str) -> (&'static str, &'static str, &'static str) {
    (
        tr(title),
        tr("filelist_ui.lists_filter"),
        tr("filelist_ui.all_files_filter"),
    )
}

/// `paths` read from disk on this (worker) thread and sent to pane `p` as rows for `list`.
fn send_added(
    p: usize,
    list: Arc<FileListSearcher>,
    path: PathBuf,
    paths: &[PathBuf],
    tx: &crossbeam_channel::Sender<Msg>,
    ctx: &egui::Context,
) {
    let (entries, failed) = disk_entries(paths);
    let msg = FileListMsg::Add {
        pane: p,
        list,
        path,
        entries,
        failed,
    };
    worker::send(tx, ctx, Msg::FileList(msg));
}

impl AppState {
    /// Adds `paths` as rows of pane `p`'s file list, like Add files… (dropped files).
    pub fn add_paths(&mut self, p: usize, paths: Vec<PathBuf>) {
        let Some(list) = self.tab(p).filelist.clone() else {
            return self.toasts.error(tr("menu.not_a_list"));
        };
        let path = self.tab(p).filelist_path.clone().unwrap_or_default();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        if !worker::spawn("keel-filelist-add", move || {
            send_added(p, list, path, &paths, &tx, &ctx)
        }) {
            self.toasts.error(tr("menu.add_failed"));
        }
    }

    pub fn filelist_cmd(&mut self, p: usize, cmd: FileListCmd) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        match cmd {
            FileListCmd::Open(None) => {
                let (title, lists, all) = picker_texts("filelist_ui.open_title");
                worker::spawn("keel-filelist-pick", move || {
                    let picked = crate::platform::file_dialog(title, |d| {
                        d.add_filter(lists, OPEN_EXTENSIONS)
                            .add_filter(all, &["*"])
                            .pick_file()
                    });
                    if let Some(path) = picked {
                        load(p, path, &tx, &ctx);
                    }
                });
            }
            FileListCmd::Open(Some(path)) => {
                worker::spawn("keel-filelist-read", move || load(p, path, &tx, &ctx));
            }
            FileListCmd::Export => {
                let tab = self.tab(p);
                let shown = tab.visible_cached().len();
                let selected = rows(tab, true).entries.len();
                self.dialog = Some(crate::dialogs::Dialog::ExportList(Box::new(ExportDialog {
                    format: Format::Efu,
                    header: true,
                    bom: false,
                    selection: selected > 0 && selected < shown,
                    selected,
                    shown,
                })));
            }
            FileListCmd::ExportTo { opts, selection } => {
                let list = export_rows(self.tab(p), selection);
                let name = match self.tab(p).filelist.as_ref() {
                    Some(s) => Path::new(s.label()).with_extension(opts.format.extension()),
                    None => PathBuf::from(format!("Results.{}", opts.format.extension())),
                };
                let dir = self.tab(p).dir.to_local_path();
                let title = tr("filelist_ui.export_title");
                worker::spawn("keel-filelist-export", move || {
                    let picked = crate::platform::file_dialog(title, |mut dialog| {
                        dialog = dialog
                            .set_file_name(name.to_string_lossy())
                            .add_filter(opts.format.label(), &[opts.format.extension()]);
                        if let Some(dir) = dir {
                            dialog = dialog.set_directory(dir);
                        }
                        dialog.save_file()
                    });
                    let Some(path) = picked else {
                        return;
                    };
                    let result = write_list(&list, &opts, &path)
                        .map(|()| (path, list.entries.len()))
                        .map_err(|e| format!("{e:#}"));
                    worker::send(&tx, &ctx, Msg::FileList(FileListMsg::Exported(result)));
                });
            }
            FileListCmd::RemoveSelected => match remove_selected(self.tab_mut(p)) {
                Ok(n) => self
                    .toasts
                    .info(tr("menu.removed_rows").replace("{n}", &n.to_string())),
                Err(key) => self.toasts.error(tr(key)),
            },
            FileListCmd::Save => {
                let tab = self.tab(p);
                let (Some(list), Some(path)) = (tab.filelist.clone(), tab.filelist_path.clone())
                else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                if tab.filelist_saving {
                    return self.toasts.info(tr("menu.save_in_progress"));
                }
                if let Some(why) = &list.list().lossy {
                    return self
                        .toasts
                        .error(tr("menu.save_lossy").replace("{why}", why));
                }
                if list.list().columns.len() > MAX_EXTRA_COLUMNS {
                    let max = MAX_EXTRA_COLUMNS.to_string();
                    return self
                        .toasts
                        .error(tr("menu.save_too_wide").replace("{max}", &max));
                }
                let opts = save_options(list.list().kind, &path);
                self.tab_mut(p).filelist_saving = true;
                let started = worker::spawn("keel-filelist-save", move || {
                    let max = Limits::default().max_line;
                    let result = keel_vfs::du::export::atomic_write(&path, |w| {
                        let mut w = LineLimit { w, max, line: 0 };
                        Ok(export(list.list(), &opts, &mut w)?)
                    })
                    .map_err(|e| format!("{e:#}"));
                    let msg = FileListMsg::Saved {
                        pane: p,
                        path,
                        list,
                        result,
                    };
                    worker::send(&tx, &ctx, Msg::FileList(msg));
                });
                if !started {
                    self.tab_mut(p).filelist_saving = false;
                    self.toasts.error(tr("menu.save_failed"));
                }
            }
            FileListCmd::AddFiles => {
                let tab = self.tab(p);
                let Some(list) = tab.filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let path = tab.filelist_path.clone().unwrap_or_default();
                let dir = path.parent().map(Path::to_path_buf);
                let title = tr("filelist_ui.add_title");
                worker::spawn("keel-filelist-add", move || {
                    let picked = crate::platform::file_dialog(title, |mut d| {
                        if let Some(dir) = dir {
                            d = d.set_directory(dir);
                        }
                        d.pick_files()
                    });
                    if let Some(paths) = picked {
                        send_added(p, list, path, &paths, &tx, &ctx);
                    }
                });
            }
            FileListCmd::Import => {
                let tab = self.tab(p);
                let Some(list) = tab.filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let dir = tab.filelist_path.as_deref().and_then(Path::parent);
                let dir = dir.map(Path::to_path_buf);
                let (title, lists, all) = picker_texts("filelist_ui.import_title");
                worker::spawn("keel-filelist-import", move || {
                    let picked = crate::platform::file_dialog(title, |mut d| {
                        if let Some(dir) = dir {
                            d = d.set_directory(dir);
                        }
                        d.add_filter(lists, OPEN_EXTENSIONS)
                            .add_filter(all, &["*"])
                            .pick_file()
                    });
                    let Some(path) = picked else {
                        return;
                    };
                    let name = path.file_name().unwrap_or(path.as_os_str());
                    let name = name.to_string_lossy().into_owned();
                    let limits = Limits::default();
                    // Map and merge here too: a large import must not stall the UI thread.
                    let result = (read_file(&path, &limits))
                        .map_err(|e| ImportError::Read(format!("{e:#}")))
                        .and_then(|imported| {
                            let why = imported.lossy.clone();
                            let entries = map_columns(&list.list().columns, imported);
                            let merged = merge_rows(list.list(), entries, limits.max_rows);
                            Ok((merged.map_err(ImportError::TooMany)?, why))
                        });
                    let msg = FileListMsg::Imported {
                        pane: p,
                        list,
                        name,
                        result,
                    };
                    worker::send(&tx, &ctx, Msg::FileList(msg));
                });
            }
            FileListCmd::RemoveMissing => {
                let Some(list) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                worker::spawn("keel-filelist-missing", move || {
                    let missing = missing_paths(list.list());
                    let msg = FileListMsg::Missing {
                        pane: p,
                        list,
                        missing,
                    };
                    worker::send(&tx, &ctx, Msg::FileList(msg));
                });
            }
            FileListCmd::RemoveDuplicates => match remove_duplicates(self.tab_mut(p)) {
                Ok(0) => self.toasts.info(tr("menu.no_duplicates")),
                Ok(n) => self
                    .toasts
                    .info(tr("menu.removed_duplicates").replace("{n}", &n.to_string())),
                Err(key) => self.toasts.error(tr(key)),
            },
            FileListCmd::RemoveColumn(i) => {
                let Some(old) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let Some(name) = old.list().columns.get(i).cloned() else {
                    return self.toasts.error(tr("menu.no_such_column"));
                };
                let toast = tr("menu.removed_column").replace("{name}", &name);
                self.edit_list(p, old, move |l| Ok((drop_column(l, i), toast)));
            }
            FileListCmd::MoveColumn(i, right) => {
                let Some(old) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let columns = &old.list().columns;
                let j = if right {
                    i.checked_add(1)
                } else {
                    i.checked_sub(1)
                };
                if i >= columns.len() || j.is_none_or(|j| j >= columns.len()) {
                    return self.toasts.error(tr("menu.no_such_column"));
                }
                let toast = tr("menu.moved_column").replace("{name}", &columns[i]);
                self.edit_list(p, old, move |l| {
                    move_column(l, i, right).map(|l| (l, toast))
                });
            }
            FileListCmd::RenameColumn(i) => {
                let Some(list) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let columns = list.list().columns.clone();
                let Some(text) = columns.get(i).cloned() else {
                    return self.toasts.error(tr("menu.no_such_column"));
                };
                self.dialog = Some(crate::dialogs::Dialog::ColumnName {
                    list,
                    index: i,
                    columns,
                    text,
                    add: false,
                    focus: true,
                });
            }
            FileListCmd::AddColumn => {
                let Some(list) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                if let Some(key) = add_column_refusal(list.list()) {
                    return self.toasts.error(tr(key));
                }
                let columns = list.list().columns.clone();
                self.dialog = Some(crate::dialogs::Dialog::ColumnName {
                    list,
                    index: columns.len(),
                    columns,
                    text: String::new(),
                    add: true,
                    focus: true,
                });
            }
            FileListCmd::NewColumn(list, name) => {
                if !is_tab_list(self.tab(p), &list) {
                    return self.toasts.error(tr("menu.list_changed"));
                }
                let old = list.0;
                let columns = &old.list().columns;
                let refusal = add_column_refusal(old.list())
                    .or_else(|| column_name_error(columns, columns.len(), &name));
                if let Some(key) = refusal {
                    return self.toasts.error(tr(key));
                }
                let toast = tr("menu.added_column").replace("{name}", name.trim());
                self.edit_list(p, old, move |l| add_column(l, &name).map(|l| (l, toast)));
            }
            FileListCmd::EditValue(i) => {
                let Some(old) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let list = old.list();
                let Some(name) = list.columns.get(i).cloned() else {
                    return self.toasts.error(tr("menu.no_such_column"));
                };
                let rows = selected_paths(self.tab(p));
                if rows.is_empty() {
                    return self.toasts.error(tr("menu.value_nothing_selected"));
                }
                let mut values = (selected_entries(list, &rows))
                    .map(|e| e.extra.get(i).map_or("", String::as_str));
                let first = values.next().unwrap_or("");
                // Rows that differ start the field empty.
                let text = if values.all(|v| v == first) {
                    first.to_owned()
                } else {
                    String::new()
                };
                self.dialog = Some(crate::dialogs::Dialog::ColumnValue {
                    list: old.clone(),
                    index: i,
                    name,
                    text,
                    focus: true,
                });
            }
            FileListCmd::SetValue(list, i, value) => {
                if !is_tab_list(self.tab(p), &list) {
                    return self.toasts.error(tr("menu.list_changed"));
                }
                let old = list.0;
                let rows = selected_paths(self.tab(p));
                if rows.is_empty() {
                    return self.toasts.error(tr("menu.value_nothing_selected"));
                }
                if let Some(key) = value_refusal(old.list(), i, &value) {
                    return self.toasts.error(tr(key));
                }
                let toast = tr("menu.set_value").replace("{name}", &old.list().columns[i]);
                self.edit_list(p, old, move |l| {
                    let (l, n) = set_value(l, &rows, i, &value)?;
                    Ok((l, toast.replace("{n}", &n.to_string())))
                });
            }
            FileListCmd::SetColumnName(list, i, name) => {
                if !is_tab_list(self.tab(p), &list) {
                    return self.toasts.error(tr("menu.list_changed"));
                }
                let old = list.0;
                let Some(was) = old.list().columns.get(i).cloned() else {
                    return self.toasts.error(tr("menu.no_such_column"));
                };
                if was == name.trim() {
                    return;
                }
                if let Some(key) = column_name_error(&old.list().columns, i, &name) {
                    return self.toasts.error(tr(key));
                }
                let toast = tr("menu.renamed_column")
                    .replace("{old}", &was)
                    .replace("{new}", name.trim());
                self.edit_list(p, old, move |l| {
                    rename_column(l, i, &name).map(|l| (l, toast))
                });
            }
            FileListCmd::Update => {
                let Some(list) = self.tab(p).filelist.clone() else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                worker::spawn("keel-filelist-update", move || {
                    let (entries, changed, missing) = reread(list.list());
                    let msg = FileListMsg::Updated {
                        pane: p,
                        list,
                        entries,
                        changed,
                        missing,
                    };
                    worker::send(&tx, &ctx, Msg::FileList(msg));
                });
            }
        }
    }

    pub fn filelist_msg(&mut self, msg: FileListMsg) {
        match msg {
            FileListMsg::Loaded { pane, path, result } => match result {
                Ok(searcher) => self.open_list_tab(pane, &path, searcher),
                Err(e) => (self.toasts).error(tr("filelist_ui.load_failed").replace("{error}", &e)),
            },
            FileListMsg::Exported(Ok((path, n))) => self.toasts.info(
                tr(if n == 1 {
                    "filelist_ui.exported_one"
                } else {
                    "filelist_ui.exported"
                })
                .replace("{n}", &n.to_string())
                .replace("{path}", &path.display().to_string()),
            ),
            FileListMsg::Exported(Err(e)) => {
                (self.toasts).error(tr("filelist_ui.export_failed").replace("{error}", &e))
            }
            FileListMsg::Saved {
                pane,
                path,
                list,
                result: Ok(()),
            } => {
                // The file now holds `list`: clean only where that is the tab's list; a
                // tab edited since (or saved again, an older save finishing last) stays marked.
                let mut current = false;
                for tab in self.list_tabs(pane, &path) {
                    let same = tab.filelist.as_ref().is_some_and(|l| Arc::ptr_eq(l, &list));
                    tab.filelist_edited = !same;
                    tab.filelist_saving = false;
                    current |= same;
                }
                if current {
                    let name = path.file_name().unwrap_or(path.as_os_str());
                    self.toasts
                        .info(tr("menu.saved_list").replace("{name}", &name.to_string_lossy()));
                }
            }
            FileListMsg::Saved {
                pane,
                path,
                result: Err(e),
                ..
            } => {
                for tab in self.list_tabs(pane, &path) {
                    tab.filelist_saving = false;
                }
                self.toasts.error(format!("{}: {e}", path.display()))
            }
            FileListMsg::Add {
                pane,
                list,
                path,
                entries,
                failed,
            } => {
                // The list may have changed since (another add, an edit): add to its tab anyway.
                let tab = if self.list_tab(pane, &list).is_some() {
                    self.list_tab(pane, &list)
                } else {
                    self.list_tabs(pane, &path).next()
                };
                let Some(tab) = tab else {
                    return self.toasts.error(tr("menu.not_a_list"));
                };
                let n = match add_rows(tab, entries) {
                    Ok(n) => n.to_string(),
                    Err(max) => return self.toasts.error(too_many_rows(max)),
                };
                let text = if failed > 0 {
                    tr("menu.added_rows_failed").replace("{failed}", &failed.to_string())
                } else {
                    tr("menu.added_rows").to_owned()
                };
                self.toasts.info(text.replace("{n}", &n));
            }
            FileListMsg::Imported {
                pane,
                list,
                name,
                result,
            } => {
                let (merged, lossy) = match result {
                    Ok(ok) => ok,
                    Err(ImportError::Read(e)) => {
                        return self
                            .toasts
                            .error(tr("menu.import_failed").replace("{error}", &e))
                    }
                    Err(ImportError::TooMany(max)) => return self.toasts.error(too_many_rows(max)),
                };
                let Some(tab) = self.list_tab(pane, &list) else {
                    return self.toasts.info(tr("menu.import_dropped"));
                };
                let (n, dups) = (merged.added, merged.dups);
                apply_merged(tab, merged);
                let mut text = tr("menu.imported_rows")
                    .replace("{n}", &n.to_string())
                    .replace("{name}", &name);
                if dups > 0 {
                    text += &tr("menu.imported_dups").replace("{dup}", &dups.to_string());
                }
                if let Some(why) = lossy {
                    text += &tr("menu.imported_lossy").replace("{why}", &why);
                }
                self.toasts.info(text);
            }
            FileListMsg::Missing {
                pane,
                list,
                missing,
            } => {
                let Some(tab) = self.list_tab(pane, &list) else {
                    return self.toasts.info(tr("menu.missing_dropped"));
                };
                let gone: std::collections::HashSet<String> = missing.into_iter().collect();
                let n = if gone.is_empty() {
                    0
                } else {
                    drop_rows(tab, &gone)
                };
                if n == 0 {
                    self.toasts.info(tr("menu.none_missing"));
                } else {
                    self.toasts
                        .info(tr("menu.removed_missing").replace("{n}", &n.to_string()));
                }
            }
            FileListMsg::Updated {
                pane,
                list,
                entries,
                changed,
                missing,
            } => {
                let Some(tab) = self.list_tab(pane, &list) else {
                    return self.toasts.info(tr("menu.update_dropped"));
                };
                if changed > 0 {
                    set_entries(tab, entries);
                }
                let mut text = tr("menu.updated_rows").replace("{n}", &changed.to_string());
                if missing > 0 {
                    text += &tr("menu.updated_missing").replace("{missing}", &missing.to_string());
                }
                self.toasts.info(text);
            }
            FileListMsg::Edited { pane, list, result } => {
                let Some(tab) = self.list_tab(pane, &list) else {
                    return self.toasts.error(tr("menu.list_changed"));
                };
                match result {
                    Ok((list, toast)) => {
                        replace_list(tab, list);
                        self.toasts.info(toast);
                    }
                    Err(key) => self.toasts.error(tr(key)),
                }
            }
        }
    }

    /// Runs `edit` (the edited list and its toast) on `list`, pane `p`'s list, on a worker:
    /// it walks every row, and a list can have millions. Applied by `FileListMsg::Edited`.
    fn edit_list(
        &mut self,
        p: usize,
        list: Arc<FileListSearcher>,
        edit: impl FnOnce(&FileList) -> Result<(FileList, String), &'static str> + Send + 'static,
    ) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        if !worker::spawn("keel-filelist-edit", move || {
            let result = edit(list.list());
            let msg = FileListMsg::Edited {
                pane: p,
                list,
                result,
            };
            worker::send(&tx, &ctx, Msg::FileList(msg));
        }) {
            self.toasts.error(tr("menu.edit_failed"));
        }
    }

    /// The tab of `pane` whose file list is still `list` (not edited since).
    fn list_tab(&mut self, pane: usize, list: &Arc<FileListSearcher>) -> Option<&mut Tab> {
        let tabs = self.panes.get_mut(pane).map(|p| p.tabs.iter_mut());
        (tabs.into_iter().flatten())
            .find(|t| t.filelist.as_ref().is_some_and(|l| Arc::ptr_eq(l, list)))
    }

    /// The file list tabs of `pane` opened from `path`.
    fn list_tabs<'a>(
        &'a mut self,
        pane: usize,
        path: &'a Path,
    ) -> impl Iterator<Item = &'a mut Tab> {
        let tabs = self.panes.get_mut(pane).map(|p| p.tabs.iter_mut());
        (tabs.into_iter().flatten()).filter(move |t| t.filelist_path.as_deref() == Some(path))
    }

    /// A search tab over `searcher`'s entries, listing all of them at once.
    pub fn open_list_tab(&mut self, p: usize, path: &Path, searcher: Arc<FileListSearcher>) {
        let dir = path
            .parent()
            .map_or_else(|| self.tab(p).dir.clone(), VPath::local);
        let mut tab = Tab::search(dir);
        tab.filelist = Some(searcher);
        tab.filelist_path = Some(path.to_path_buf());
        if let TabKind::Search { due, .. } = &mut tab.kind {
            *due = Some(Instant::now());
        }
        let pane = &mut self.panes[p];
        pane.tabs.push(tab);
        pane.active = pane.tabs.len() - 1;
        pane.focus_filter = true;
        self.ctx.request_repaint();
    }
}

/// Drops `tab`'s selected rows from its file list and searches it again: how many went,
/// or the i18n key of why not.
fn remove_selected(tab: &mut Tab) -> Result<usize, &'static str> {
    if tab.filelist.is_none() {
        return Err("menu.not_a_list");
    }
    let gone = selected_paths(tab);
    if gone.is_empty() {
        return Err("menu.nothing_selected");
    }
    let n = drop_rows(tab, &gone);
    tab.selected.clear();
    Ok(n)
}

/// The paths (display form) of `tab`'s selected rows.
fn selected_paths(tab: &Tab) -> HashSet<String> {
    rows(tab, true)
        .entries
        .into_iter()
        .map(|e| e.path)
        .collect()
}

/// The entries of `list` whose path (display form, as `drop_rows`) is in `rows`.
fn selected_entries<'a>(
    list: &'a FileList,
    rows: &'a HashSet<String>,
) -> impl Iterator<Item = &'a filelist::Entry> {
    (list.entries.iter()).filter(|e| rows.contains(&VPath::local(&e.path).display()))
}

/// Why extra column `i` of `list` cannot be set to `value` (an i18n key), if so: no such
/// column, a line break (no list format keeps one on every reader) or, in a TSV list, a tab.
fn value_refusal(list: &FileList, i: usize, value: &str) -> Option<&'static str> {
    if i >= list.columns.len() {
        Some("menu.no_such_column")
    } else if value.contains(['\r', '\n']) {
        Some("menu.value_newline")
    } else if list.kind == Some(ListKind::Tsv) && value.contains('\t') {
        Some("menu.value_tab")
    } else {
        None
    }
}

/// `list` with extra column `i` set to `value` (kept as typed) in the rows whose path is in
/// `rows`, and how many rows those were; short rows are padded. Refuses as `value_refusal`.
fn set_value(
    list: &FileList,
    rows: &HashSet<String>,
    i: usize,
    value: &str,
) -> Result<(FileList, usize), &'static str> {
    if let Some(key) = value_refusal(list, i, value) {
        return Err(key);
    }
    let mut changed = 0;
    let entries = (list.entries.iter())
        .map(|e| {
            let mut e = e.clone();
            if rows.contains(&VPath::local(&e.path).display()) {
                e.extra.resize(e.extra.len().max(i + 1), String::new());
                e.extra[i] = value.to_owned();
                changed += 1;
            }
            e
        })
        .collect();
    let list = FileList {
        columns: list.columns.clone(),
        entries,
        kind: list.kind,
        lossy: list.lossy.clone(),
    };
    Ok((list, changed))
}

/// Drops the rows of `tab`'s file list whose path (display form) is in `gone` and searches
/// it again: how many went.
fn drop_rows(tab: &mut Tab, gone: &HashSet<String>) -> usize {
    let Some(old) = tab.filelist.clone() else {
        return 0;
    };
    let list = old.list();
    // The same path form a row gets (`filter` matches hits this way too).
    let entries: Vec<_> = (list.entries.iter())
        .filter(|e| !gone.contains(&VPath::local(&e.path).display()))
        .cloned()
        .collect();
    let n = list.entries.len() - entries.len();
    set_entries(tab, entries);
    n
}

/// Replaces the entries of `tab`'s file list (columns, kind and lossiness kept), marks it
/// edited and searches it again.
fn set_entries(tab: &mut Tab, entries: Vec<filelist::Entry>) {
    let lossy = (tab.filelist.as_ref()).and_then(|l| l.list().lossy.clone());
    set_list(tab, entries, lossy);
}

/// As `set_entries`, with `lossy` as the list's lossy reason.
fn set_list(tab: &mut Tab, entries: Vec<filelist::Entry>, lossy: Option<String>) {
    let Some(old) = tab.filelist.clone() else {
        return;
    };
    let list = old.list();
    let list = FileList {
        columns: list.columns.clone(),
        entries,
        kind: list.kind,
        lossy,
    };
    replace_list(tab, list);
}

/// Replaces `tab`'s file list with `list`, marks it edited and searches it again.
fn replace_list(tab: &mut Tab, list: FileList) {
    let Some(old) = tab.filelist.clone() else {
        return;
    };
    tab.filelist = Some(Arc::new(
        FileListSearcher::new(old.label(), list).with_cap(LIST_HITS),
    ));
    tab.filelist_edited = true;
    if let TabKind::Search { due, .. } = &mut tab.kind {
        *due = Some(Instant::now());
    }
}

/// `list` without its extra column `i` (and each row's value for it); kind and lossiness kept.
fn drop_column(list: &FileList, i: usize) -> FileList {
    let mut columns = list.columns.clone();
    if i < columns.len() {
        columns.remove(i);
    }
    let entries = (list.entries.iter())
        .map(|e| {
            let mut e = e.clone();
            if i < e.extra.len() {
                e.extra.remove(i);
            }
            e
        })
        .collect();
    FileList {
        columns,
        entries,
        kind: list.kind,
        lossy: list.lossy.clone(),
    }
}

/// `list` with its extra column `i` swapped with its right (`right`) or left neighbour, in the
/// header and every row; kind and lossiness kept.
fn move_column(list: &FileList, i: usize, right: bool) -> Result<FileList, &'static str> {
    let j = if right {
        i.checked_add(1)
    } else {
        i.checked_sub(1)
    };
    let Some(j) = j.filter(|&j| i < list.columns.len() && j < list.columns.len()) else {
        return Err("menu.no_such_column");
    };
    let mut columns = list.columns.clone();
    columns.swap(i, j);
    let entries = (list.entries.iter())
        .map(|e| {
            let mut e = e.clone();
            // A short row holding one of the two values is padded so it moves with its column.
            if e.extra.len() > i.min(j) {
                e.extra
                    .resize(e.extra.len().max(i.max(j) + 1), String::new());
                e.extra.swap(i, j);
            }
            e
        })
        .collect();
    Ok(FileList {
        columns,
        entries,
        kind: list.kind,
        lossy: list.lossy.clone(),
    })
}

/// Header names keel-search's file list reader takes as a row's own value (path, name, size,
/// dates, attributes), not an extra column: a column renamed to one would lose its values on
/// the next read.
const KNOWN_COLUMNS: [&str; 10] = [
    "Filename",
    "Size",
    "Date Modified",
    "Date Created",
    "Attributes",
    "Path",
    "Full Path",
    "FullPath",
    "Full Path Name",
    "Name",
];

/// Why `name` cannot be the new name of extra column `i` of `columns` (an i18n key), if so;
/// `i == columns.len()` is a new column.
pub fn column_name_error(columns: &[String], i: usize, name: &str) -> Option<&'static str> {
    let name = name.trim();
    let taken = |(j, c): (usize, &String)| j != i && c.trim().eq_ignore_ascii_case(name);
    if i > columns.len() {
        Some("menu.no_such_column")
    } else if name.is_empty() {
        Some("menu.column_name_empty")
    } else if name.chars().any(char::is_control) {
        Some("menu.column_name_control")
    } else if KNOWN_COLUMNS.iter().any(|k| k.eq_ignore_ascii_case(name)) {
        Some("menu.column_name_known")
    } else if columns.iter().enumerate().any(taken) {
        Some("menu.column_name_taken")
    } else {
        None
    }
}

/// `list` with its extra column `i` named `name` (trimmed); rows, kind and lossiness kept.
fn rename_column(list: &FileList, i: usize, name: &str) -> Result<FileList, &'static str> {
    if i >= list.columns.len() {
        return Err("menu.no_such_column");
    }
    if let Some(key) = column_name_error(&list.columns, i, name) {
        return Err(key);
    }
    let mut columns = list.columns.clone();
    columns[i] = name.trim().to_owned();
    Ok(FileList {
        columns,
        entries: list.entries.clone(),
        kind: list.kind,
        lossy: list.lossy.clone(),
    })
}

/// The most extra columns a saved list can have: the five EFU columns (Filename, Size, Date
/// Modified, Date Created, Attributes) come first, and the reader refuses a header wider than
/// `MAX_COLUMNS`.
const MAX_EXTRA_COLUMNS: usize = filelist::MAX_COLUMNS - 5;

/// Why `list` cannot take another extra column (an i18n key), if so: text and M3U lists keep
/// no columns, and the reader refuses a header wider than `MAX_COLUMNS`.
fn add_column_refusal(list: &FileList) -> Option<&'static str> {
    if matches!(list.kind, Some(ListKind::Txt | ListKind::M3u)) {
        Some("menu.add_column_format")
    } else if list.columns.len() >= MAX_EXTRA_COLUMNS {
        Some("menu.add_column_full")
    } else {
        None
    }
}

/// `list` with a new, empty extra column named `name` (trimmed) after the others; kind and
/// lossiness kept.
fn add_column(list: &FileList, name: &str) -> Result<FileList, &'static str> {
    if let Some(key) = add_column_refusal(list) {
        return Err(key);
    }
    let n = list.columns.len();
    if let Some(key) = column_name_error(&list.columns, n, name) {
        return Err(key);
    }
    let mut columns = list.columns.clone();
    columns.push(name.trim().to_owned());
    let entries = (list.entries.iter())
        .map(|e| {
            let mut e = e.clone();
            // Short rows are padded so the new value lands at index n.
            e.extra.resize(n + 1, String::new());
            e
        })
        .collect();
    Ok(FileList {
        columns,
        entries,
        kind: list.kind,
        lossy: list.lossy.clone(),
    })
}

/// The key two rows share when they name the same file: the display form, ignoring case
/// on Windows (as `keel_search::is_under`). macOS compares exactly: its volumes can be
/// case-sensitive.
fn same_file_key(path: &str) -> String {
    let key = VPath::local(path).display();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// Drops the rows of `tab`'s file list whose path an earlier row has (the first row per
/// path is kept) and searches it again: how many went, or the i18n key of why not. Nothing
/// changes when no row repeats.
fn remove_duplicates(tab: &mut Tab) -> Result<usize, &'static str> {
    let Some(list) = tab.filelist.clone() else {
        return Err("menu.not_a_list");
    };
    let mut seen = std::collections::HashSet::new();
    let entries: Vec<_> = (list.list().entries.iter())
        .filter(|e| seen.insert(same_file_key(&e.path)))
        .cloned()
        .collect();
    let n = list.list().entries.len() - entries.len();
    if n > 0 {
        set_entries(tab, entries);
    }
    Ok(n)
}

/// `list`'s entries with size, dates, attributes and the folder flag read again from disk
/// (as `disk_entry` reads them; path and extra values kept), how many rows changed, and how
/// many local files could not be read (their rows are kept as they were). A path that is
/// not local and absolute is kept and not counted, as `missing_paths` does.
fn reread(list: &FileList) -> (Vec<filelist::Entry>, usize, usize) {
    let (mut changed, mut missing) = (0, 0);
    let entries = (list.entries.iter())
        .map(|old| {
            let path = VPath::local(&old.path);
            let Some(local) = path.to_local_path().filter(|p| p.is_absolute()) else {
                return old.clone();
            };
            let Some(disk) = disk_entry(&local) else {
                missing += 1;
                return old.clone();
            };
            let bits = disk.attributes.unwrap_or(0);
            let attributes = match old.attributes {
                // Bits disk cannot tell (archive, system… off Windows) stay as listed.
                Some(a) => Some((a & !DISK_ATTRIBUTES) | bits),
                // A list without attributes (TXT, M3U) gains them only when one is set.
                None => (bits != 0).then_some(bits),
            };
            let new = filelist::Entry {
                path: old.path.clone(),
                is_dir: disk.is_dir,
                // A folder has no size on disk: keep one the list holds (Everything's).
                size: disk.size.or(old.size.filter(|_| old.is_dir)),
                modified: disk.modified,
                // A file system without creation times keeps the listed one.
                created: disk.created.or(old.created),
                attributes,
                extra: old.extra.clone(),
            };
            changed += usize::from(new != *old);
            new
        })
        .collect();
    (entries, changed, missing)
}

/// `imported`'s entries with their extra values moved to `columns` (matched by header
/// name, ignoring case and spaces around it): a column `columns` lacks is dropped, one the
/// import lacks is empty.
fn map_columns(columns: &[String], imported: FileList) -> Vec<filelist::Entry> {
    let key = |c: &str| c.trim().to_lowercase();
    let from: Vec<Option<usize>> = (columns.iter())
        .map(|c| (imported.columns.iter()).position(|i| key(i) == key(c)))
        .collect();
    (imported.entries.into_iter())
        .map(|mut e| {
            e.extra = (from.iter())
                .map(|i| i.and_then(|i| e.extra.get(i).cloned()).unwrap_or_default())
                .collect();
            e
        })
        .collect()
}

/// The display forms of `list`'s entries whose local file is gone (a dangling link is
/// still there; a path that is not local, or cannot be checked, is kept).
fn missing_paths(list: &FileList) -> Vec<String> {
    (list.entries.iter())
        .filter_map(|e| {
            let path = VPath::local(&e.path);
            let local = path.to_local_path().filter(|p| p.is_absolute())?;
            let gone = std::fs::symlink_metadata(&local)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            gone.then(|| path.display())
        })
        .collect()
}

/// Appends `entries` whose file (`same_file_key`) is not in `tab`'s file list yet and
/// searches it again: how many were added, or Err(the row limit) when the list would pass
/// it (nothing changes).
fn add_rows(tab: &mut Tab, entries: Vec<filelist::Entry>) -> Result<usize, usize> {
    let Some(old) = tab.filelist.clone() else {
        return Ok(0);
    };
    let merged = merge_rows(old.list(), entries, Limits::default().max_rows)?;
    let n = merged.added;
    apply_merged(tab, merged);
    Ok(n)
}

/// Puts `merged` in `tab`'s file list (nothing changes when no row was added).
fn apply_merged(tab: &mut Tab, merged: Merged) {
    if merged.added > 0 {
        set_list(tab, merged.entries, merged.lossy);
    }
}

/// The error toast for a list that would pass `max` rows.
fn too_many_rows(max: usize) -> String {
    tr("menu.too_many_rows").replace("{max}", &max.to_string())
}

/// Why Save would drop or change a row added to a text or M3U list.
const LOSSY_ADDED: &str = "it has added rows whose values or paths a text or M3U list cannot keep";

/// `list`'s entries with `entries` appended whose file (`same_file_key`) is not listed yet
/// (the first of repeats kept; extra values padded to `list`'s columns), or Err(`max_rows`)
/// when the list would have more rows than that (`read_file` could not open it again).
fn merge_rows(
    list: &FileList,
    entries: Vec<filelist::Entry>,
    max_rows: usize,
) -> Result<Merged, usize> {
    let mut seen: std::collections::HashSet<String> = (list.entries.iter())
        .map(|e| same_file_key(&e.path))
        .collect();
    let total = entries.len();
    let width = list.columns.len();
    let new: Vec<_> = (entries.into_iter())
        .filter(|e| seen.insert(same_file_key(&e.path)))
        .map(|mut e| {
            e.extra.resize(width, String::new());
            e
        })
        .collect();
    let added = new.len();
    if list.entries.len() + added > max_rows {
        return Err(max_rows);
    }
    let lossy = (list.lossy.clone())
        .or_else(|| (!new.iter().all(|e| kept(list.kind, e))).then(|| LOSSY_ADDED.to_owned()));
    let mut all = Vec::new();
    if added > 0 {
        all.reserve(list.entries.len() + added);
        all.extend_from_slice(&list.entries);
        all.extend(new);
    }
    Ok(Merged {
        entries: all,
        added,
        dups: total - added,
        lossy,
    })
}

/// Whether Save writes `e` in a list of `kind` so that it reads back as it is. Only TXT and
/// M3U lose anything: they hold the path alone, one per line (a line break drops it), read
/// back trimmed and unquoted, with `#` lines as M3U comments.
fn kept(kind: Option<ListKind>, e: &filelist::Entry) -> bool {
    if !matches!(kind, Some(ListKind::Txt | ListKind::M3u)) {
        return true;
    }
    let p = e.path.as_str();
    let path_kept = !p.is_empty()
        && p.trim() == p
        && !p.contains(['\r', '\n'])
        && !(p.len() > 1 && p.starts_with('"') && p.ends_with('"'))
        && !(kind == Some(ListKind::M3u) && p.starts_with('#'));
    path_kept
        && !e.is_dir
        && e.size.is_none()
        && e.modified.is_none()
        && e.created.is_none()
        && e.attributes.unwrap_or(0) == 0
        && e.extra.iter().all(String::is_empty)
}

/// Reads `path` on this (worker) thread and sends the tab's searcher.
fn load(pane: usize, path: PathBuf, tx: &crossbeam_channel::Sender<Msg>, ctx: &egui::Context) {
    let label = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let result = read_file(&path, &Limits::default())
        .map(|list| Arc::new(FileListSearcher::new(label, list).with_cap(LIST_HITS)))
        .map_err(|e| format!("{e:#}"));
    worker::send(
        tx,
        ctx,
        Msg::FileList(FileListMsg::Loaded { pane, path, result }),
    );
}

/// Writes `list` to `path` (through a temporary file next to it, so a failed write leaves
/// no half file under the name).
fn write_list(list: &FileList, opts: &ExportOptions, path: &Path) -> anyhow::Result<()> {
    let (tmp, mut file) = temp_file(path)?;
    let written = (|| -> anyhow::Result<()> {
        export(list, opts, &mut file)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = written.and_then(|()| Ok(std::fs::rename(&tmp, path)?)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// A new temporary file next to `path` (`<path>.part`, else `<path>.<pid>.part`,
/// `<path>.<pid>-N.part`), never one that already exists.
fn temp_file(path: &Path) -> anyhow::Result<(PathBuf, std::fs::File)> {
    let pid = std::process::id();
    for n in 0..100 {
        let suffix = match n {
            0 => ".part".to_owned(),
            1 => format!(".{pid}.part"),
            n => format!(".{pid}-{n}.part"),
        };
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(suffix);
        let tmp = PathBuf::from(tmp);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("no free temporary name next to {}", path.display())
}

/// How Save writes a list back to `path`: in the kind it was read as (M3U as `.m3u8` when
/// the name says so), else in the format the name's extension gives.
fn save_options(kind: Option<ListKind>, path: &Path) -> ExportOptions {
    let by_name =
        options(&ExportArgs::default(), path).unwrap_or_else(|_| ExportOptions::new(Format::Efu));
    let format = match kind {
        None => return by_name,
        Some(ListKind::Efu) => Format::Efu,
        Some(ListKind::Csv) => Format::Csv,
        Some(ListKind::Tsv) => Format::Tsv,
        Some(ListKind::Txt) => Format::Txt,
        Some(ListKind::M3u) if by_name.format == Format::M3u8 => Format::M3u8,
        Some(ListKind::M3u) => Format::M3u,
    };
    ExportOptions::new(format)
}

// ---------------------------------------------------------------------------------------
// `keel filelist create|export`

fn options(format: &ExportArgs, output: &Path) -> Result<ExportOptions, String> {
    let named = match &format.format {
        Some(f) => Some(Format::parse(f).ok_or_else(|| {
            format!("unknown format {f:?}: efu, csv, tsv, txt, m3u, m3u8 or json")
        })?),
        None => None,
    };
    let by_ext = output
        .extension()
        .and_then(|e| e.to_str())
        .and_then(Format::parse);
    Ok(ExportOptions {
        format: named.or(by_ext).unwrap_or(Format::Efu),
        header: !format.no_header,
        bom: format.bom,
    })
}

/// Runs `keel filelist …`: 0 ok, 1 failed, 2 usage. `-o -` writes to stdout.
pub fn command(cmd: FilelistCmd, json: bool) -> i32 {
    use crate::commands::{FAILED, OK, USAGE};
    let (list, output, format) = match cmd {
        FilelistCmd::Create {
            folder,
            output,
            include_files,
            exclude_files,
            include_folders,
            exclude_folders,
            no_subfolders,
            no_folders,
            no_files,
            format,
        } => {
            let wild = |w: Option<String>| w.as_deref().map(split_wildcards).unwrap_or_default();
            let opts = CreateOptions {
                include_files: wild(include_files),
                exclude_files: wild(exclude_files),
                include_folders: wild(include_folders),
                exclude_folders: wild(exclude_folders),
                no_subfolders,
                no_folders,
                no_files,
            };
            match create(&folder, &opts, &Limits::default()) {
                Ok(list) => (list, output, format),
                Err(e) => return fail(json, &format!("{e:#}"), FAILED),
            }
        }
        FilelistCmd::Export {
            list,
            output,
            query,
            format,
        } => {
            let read = match read_file(&list, &Limits::default()) {
                Ok(read) => read,
                Err(e) => return fail(json, &format!("{e:#}"), FAILED),
            };
            match query {
                None => (read, output, format),
                Some(text) => match filter(read, &text) {
                    Ok(list) => (list, output, format),
                    Err(e) => return fail(json, &e, USAGE),
                },
            }
        }
    };
    let opts = match options(&format, &output) {
        Ok(opts) => opts,
        Err(e) => return fail(json, &e, USAGE),
    };
    let written = if output.as_os_str() == "-" {
        export(&list, &opts, &mut std::io::stdout().lock()).map_err(anyhow::Error::from)
    } else {
        write_list(&list, &opts, &output)
    };
    if let Err(e) = written {
        return fail(json, &format!("{}: {e:#}", output.display()), FAILED);
    }
    if output.as_os_str() != "-" {
        let n = list.entries.len();
        if json {
            let v = serde_json::json!({
                "file": output.display().to_string(),
                "format": opts.format.extension(),
                "entries": n,
            });
            println!("{v}");
        } else {
            println!("{n} entries written to {}", output.display());
        }
    }
    OK
}

/// The entries of `list` matching `text` (the search tab's syntax), in list order.
fn filter(list: FileList, text: &str) -> Result<FileList, String> {
    let columns = list.columns.clone();
    let searcher = FileListSearcher::new("", list).with_cap(u32::MAX);
    let q = Query {
        text: text.to_owned(),
        ..Query::default()
    };
    let hits = searcher.query(&q).map_err(|e| format!("query: {e:#}"))?;
    let wanted: std::collections::HashSet<String> = hits.iter().map(|h| h.path.display()).collect();
    let entries = (searcher.list().entries.iter())
        .filter(|e| wanted.contains(&VPath::local(&e.path).display()))
        .cloned()
        .collect();
    Ok(FileList {
        columns,
        entries,
        ..FileList::default()
    })
}

fn fail(json: bool, text: &str, code: i32) -> i32 {
    if json {
        println!("{}", serde_json::json!({ "error": text }));
    } else {
        eprintln!("keel: {text}");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir()
                .join(format!("keel-app-filelist-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn export_args(format: Option<&str>) -> ExportArgs {
        ExportArgs {
            format: format.map(str::to_owned),
            no_header: false,
            bom: false,
        }
    }

    #[test]
    fn create_and_export_commands() {
        let d = Dir::new("cmd");
        let src = d.0.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.mp3"), b"123").unwrap();
        std::fs::write(src.join("sub").join("b.txt"), b"1").unwrap();
        let efu = d.0.join("out.efu");
        let code = command(
            FilelistCmd::Create {
                folder: src.clone(),
                output: efu.clone(),
                include_files: None,
                exclude_files: Some("*.txt".into()),
                include_folders: None,
                exclude_folders: None,
                no_subfolders: false,
                no_folders: false,
                no_files: false,
                format: export_args(None),
            },
            false,
        );
        assert_eq!(code, 0);
        let list = read_file(&efu, &Limits::default()).unwrap();
        let names: Vec<&str> = list.entries.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["a.mp3", "sub"]);
        assert!(!d.0.join("out.efu.part").exists());

        // Export with a query, format from the name.
        let csv = d.0.join("mp3.csv");
        let code = command(
            FilelistCmd::Export {
                list: efu.clone(),
                output: csv.clone(),
                query: Some("*.mp3".into()),
                format: export_args(None),
            },
            true,
        );
        assert_eq!(code, 0);
        let text = std::fs::read_to_string(&csv).unwrap();
        assert!(text.starts_with("Filename,Size,Date Modified"), "{text}");
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("a.mp3\",3,"));

        // An unknown format is a usage error; a missing list fails.
        let bad = FilelistCmd::Export {
            list: efu.clone(),
            output: d.0.join("x.out"),
            query: None,
            format: export_args(Some("xls")),
        };
        assert_eq!(command(bad, true), 2);
        let missing = FilelistCmd::Export {
            list: d.0.join("missing.efu"),
            output: d.0.join("y.efu"),
            query: None,
            format: export_args(None),
        };
        assert_eq!(command(missing, false), 1);
        // No extension, no --format: EFU.
        let opts = options(&export_args(None), Path::new("list")).unwrap();
        assert_eq!(opts.format, Format::Efu);
        let opts = options(&export_args(Some("JSON")), Path::new("list.csv")).unwrap();
        assert_eq!(opts.format, Format::Json);
    }

    fn state() -> AppState {
        let dir = VPath::local(std::env::temp_dir());
        AppState::new(
            egui::Context::default(),
            Arc::new(keel_vfs::Router::new()),
            dir,
        )
    }

    fn loaded(state: &mut AppState) {
        let msg = loop {
            match state.rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                m @ Msg::FileList(_) => break m,
                other => state.apply(other),
            }
        };
        state.apply(msg);
    }

    fn searched(state: &mut AppState) {
        state.tick();
        let msg = loop {
            match state.rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                m @ Msg::Search { .. } => break m,
                other => state.apply(other),
            }
        };
        state.apply(msg);
    }

    #[test]
    fn a_file_list_opens_as_a_search_tab_and_exports() {
        let d = Dir::new("tab");
        let efu = d.0.join("music.efu");
        std::fs::write(
            &efu,
            "Filename,Size,Attributes\n/nowhere/Music,,16\n/nowhere/Music/song.mp3,100,32\n/nowhere/notes.txt,5,32\n",
        )
        .unwrap();
        let mut state = state();
        state.run(0, Action::FileList(FileListCmd::Open(Some(efu.clone()))));
        loaded(&mut state);
        let tab = state.tab(0);
        assert!(tab.is_search());
        assert_eq!(tab.title(), "music.efu");
        assert_eq!(tab.dir, VPath::local(&d.0));
        assert!(tab.error.is_none());
        // Everything at first (the paths need not exist: nothing is read from disk).
        searched(&mut state);
        assert_eq!(state.tab_mut(0).visible(false).len(), 3);
        // Then a query over the list.
        if let TabKind::Search { query, due, .. } = &mut state.tab_mut(0).kind {
            *query = "*.mp3".into();
            *due = Some(Instant::now());
        }
        searched(&mut state);
        assert_eq!(state.tab(0).title(), "music.efu: *.mp3");
        let tab = state.tab_mut(0);
        assert_eq!(tab.visible(false).len(), 1);
        let row = tab.entries()[tab.visible_cached()[0]].clone();
        assert_eq!((row.path.name(), row.size), ("song.mp3", 100));

        // Export the shown rows.
        let list = rows(state.tab(0), false);
        assert_eq!(list.entries.len(), 1);
        let out = d.0.join("out.m3u8");
        let opts = ExportOptions {
            format: Format::M3u8,
            header: true,
            bom: false,
        };
        write_list(&list, &opts, &out).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.starts_with("#EXTM3U"));
        assert!(text.contains("song.mp3"));

        // The dialog offers "selection only" once something is selected.
        state.run(0, Action::FileList(FileListCmd::Export));
        let Some(crate::dialogs::Dialog::ExportList(dialog)) = &state.dialog else {
            panic!("export dialog");
        };
        assert_eq!((dialog.shown, dialog.selected), (1, 0));
    }

    /// A 3-row EFU opened as a tab and listed in full.
    fn opened(d: &Dir) -> (AppState, PathBuf) {
        let efu = d.0.join("music.efu");
        std::fs::write(
            &efu,
            "Filename,Size,Attributes\n/nowhere/Music,,16\n/nowhere/Music/song.mp3,100,32\n/nowhere/notes.txt,5,32\n",
        )
        .unwrap();
        let mut state = state();
        state.run(0, Action::FileList(FileListCmd::Open(Some(efu.clone()))));
        loaded(&mut state);
        searched(&mut state);
        assert_eq!(state.tab_mut(0).visible(false).len(), 3);
        (state, efu)
    }

    fn remove_notes(state: &mut AppState) {
        let tab = state.tab_mut(0);
        // A search row's name is its full path.
        let row = tab.entries().iter().find(|e| e.path.name() == "notes.txt");
        let name = row.unwrap().name.clone();
        tab.selected.insert(name);
        state.run(0, Action::FileList(FileListCmd::RemoveSelected));
        searched(state);
    }

    fn saved(state: &mut AppState) {
        state.run(0, Action::FileList(FileListCmd::Save));
        loaded(state);
    }

    #[test]
    fn removing_rows_drops_them_from_the_list_and_marks_it_edited() {
        let d = Dir::new("remove");
        let (mut state, _) = opened(&d);
        // Nothing selected: nothing goes.
        state.run(0, Action::FileList(FileListCmd::RemoveSelected));
        assert!(!state.tab(0).filelist_edited);
        remove_notes(&mut state);
        let tab = state.tab_mut(0);
        assert_eq!(tab.visible(false).len(), 2);
        assert!(tab.filelist_edited);
        assert!(tab.selected.is_empty());
        assert_eq!(tab.title(), "music.efu •");
        assert_eq!(tab.filelist.as_ref().unwrap().list().entries.len(), 2);
    }

    #[test]
    fn saving_writes_the_list_back_and_clears_edited() {
        let d = Dir::new("save");
        let (mut state, efu) = opened(&d);
        remove_notes(&mut state);
        saved(&mut state);
        let list = read_file(&efu, &Limits::default()).unwrap();
        let names: Vec<&str> = list.entries.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["Music", "song.mp3"]);
        assert!(!state.tab(0).filelist_edited);
        assert_eq!(state.tab(0).title(), "music.efu");
    }

    /// `names` written in `d` (plus one missing path) sent as a FileListMsg::Add for tab 0, then
    /// searched: the list's length after.
    fn add_files(state: &mut AppState, d: &Dir, names: &[&str]) -> usize {
        let paths: Vec<PathBuf> = names.iter().map(|n| d.0.join(n)).collect();
        for p in &paths {
            std::fs::write(p, b"12345").unwrap();
        }
        let mut paths = paths;
        paths.push(d.0.join("missing.bin"));
        let (entries, failed) = disk_entries(&paths);
        assert_eq!(failed, 1);
        let list = state.tab(0).filelist.clone().unwrap();
        let path = state.tab(0).filelist_path.clone().unwrap();
        state.apply(Msg::FileList(FileListMsg::Add {
            pane: 0,
            list,
            path,
            entries,
            failed,
        }));
        searched(state);
        state.tab(0).filelist.as_ref().unwrap().list().entries.len()
    }

    /// A `files.txt` list of one path opened as tab 0, and two files dropped on it from
    /// another folder (as from another app); the list's length after the add arrives.
    fn dropped(d: &Dir) -> (AppState, Vec<PathBuf>, usize) {
        let (mut state, _) = opened_text(d, "files.txt", "/nowhere/old.bin\n");
        let src = d.0.join("src");
        std::fs::create_dir(&src).unwrap();
        let paths: Vec<PathBuf> = ["a.bin", "b.bin"].iter().map(|n| src.join(n)).collect();
        for p in &paths {
            std::fs::write(p, b"12345").unwrap();
        }
        let dst = state.tab(0).dir.clone();
        let drop = Action::Drop {
            paths: paths.iter().map(VPath::local).collect(),
            from: None,
            dst,
        };
        state.run(0, drop);
        loaded(&mut state);
        searched(&mut state);
        let n = state.tab(0).filelist.as_ref().unwrap().list().entries.len();
        (state, paths, n)
    }

    #[test]
    fn dropping_files_on_a_file_list_tab_adds_them() {
        let d = Dir::new("drop");
        let (state, _, n) = dropped(&d);
        assert_eq!(n, 3);
        assert!(state.tab(0).filelist_edited);
        assert_eq!(last_toast(&state).0, "Added 2 rows to the list");
    }

    #[test]
    fn a_drop_on_a_file_list_tab_never_copies_files() {
        let d = Dir::new("drop-nocopy");
        let (mut state, paths, _) = dropped(&d);
        while let Ok(msg) = state.rx.recv_timeout(Duration::from_millis(300)) {
            let plan = matches!(msg, Msg::Planned { .. } | Msg::PlanFailed { .. });
            assert!(!plan, "a transfer was planned");
            state.apply(msg);
        }
        for p in &paths {
            assert!(!d.0.join(p.file_name().unwrap()).exists());
            assert!(p.exists());
        }
    }

    #[test]
    fn remote_drops_on_a_file_list_tab_are_refused() {
        let d = Dir::new("drop-remote");
        let (mut state, _) = opened_text(&d, "files.txt", "/nowhere/old.bin\n");
        let dst = state.tab(0).dir.clone();
        let remote = VPath::parse("sftp://host/home/a.bin").unwrap();
        state.run(
            0,
            Action::Drop {
                paths: vec![remote],
                from: None,
                dst,
            },
        );
        let (text, level) = last_toast(&state);
        assert_eq!(text, tr("menu.add_local_only"));
        assert_eq!(level, crate::toast::Level::Error);
        no_filelist_msg(&mut state);
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().entries.len(),
            1
        );
        assert!(!state.tab(0).filelist_edited);
    }

    /// Fails when a transfer is planned within 300 ms.
    fn no_plan(state: &mut AppState) {
        while let Ok(msg) = state.rx.recv_timeout(Duration::from_millis(300)) {
            let plan = matches!(msg, Msg::Planned { .. } | Msg::PlanFailed { .. });
            assert!(!plan, "a transfer was planned");
            state.apply(msg);
        }
    }

    #[test]
    fn drop_on_a_list_from_the_lists_own_folder_adds_rows() {
        let d = Dir::new("drop-same-dir");
        let path = d.0.join("files.txt");
        std::fs::write(&path, "/nowhere/old.bin\n").unwrap();
        let file = d.0.join("a.bin");
        std::fs::write(&file, b"12345").unwrap();
        let mut state = state();
        state.dual = true;
        let x = VPath::local(&d.0);
        state.run(0, Action::Navigate(x.clone()));
        state.run(1, Action::FileList(FileListCmd::Open(Some(path))));
        loaded(&mut state);
        assert_eq!(state.tab(1).dir, x);
        let drop = Action::Drop {
            paths: vec![VPath::local(&file)],
            from: Some((0, x.clone())),
            dst: x,
        };
        state.run(1, drop);
        loaded(&mut state);
        assert_eq!(
            state.tab(1).filelist.as_ref().unwrap().list().entries.len(),
            2
        );
        assert_eq!(last_toast(&state).0, "Added 1 rows to the list");
        no_plan(&mut state);
    }

    #[test]
    fn extract_drop_on_a_list_tab_is_refused() {
        let d = Dir::new("drop-extract");
        let (mut state, _) = opened(&d);
        let zip = VPath::local(d.0.join("a.zip"));
        let src = crate::jobs::ArchiveSrc {
            archive: zip,
            base: String::new(),
            entries: vec!["x.txt".into()],
        };
        let dst = state.tab(0).dir.clone();
        state.run(0, Action::Extract { src, dst });
        let (text, level) = last_toast(&state);
        assert_eq!(text, tr("menu.add_local_only"));
        assert_eq!(level, crate::toast::Level::Error);
        no_plan(&mut state);
        assert!(!d.0.join("x.txt").exists());
    }

    #[test]
    fn add_after_the_list_changed_still_adds_rows() {
        let d = Dir::new("add-stale");
        let (mut state, _) = opened(&d);
        let old = state.tab(0).filelist.clone().unwrap();
        assert_eq!(add_files(&mut state, &d, &["a.bin"]), 4);
        assert!(!Arc::ptr_eq(state.tab(0).filelist.as_ref().unwrap(), &old));
        let b = d.0.join("b.bin");
        std::fs::write(&b, b"1").unwrap();
        let (entries, failed) = disk_entries(&[b]);
        let path = state.tab(0).filelist_path.clone().unwrap();
        state.apply(Msg::FileList(FileListMsg::Add {
            pane: 0,
            list: old,
            path,
            entries,
            failed,
        }));
        assert_ne!(last_toast(&state).0, tr("menu.not_a_list"));
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().entries.len(),
            5
        );
    }

    #[test]
    fn adding_rows_appends_new_paths_and_marks_the_list_edited() {
        let d = Dir::new("add");
        let (mut state, _) = opened(&d);
        assert_eq!(add_files(&mut state, &d, &["a.bin", "b.bin"]), 5);
        let tab = state.tab_mut(0);
        assert!(tab.filelist_edited);
        assert_eq!(tab.visible(false).len(), 5);
        let row = tab.entries().iter().find(|e| e.path.name() == "a.bin");
        assert_eq!(row.unwrap().size, 5);
        let list = tab.filelist.as_ref().unwrap().list();
        let added = list.entries.iter().find(|e| e.name() == "b.bin").unwrap();
        assert!(!added.is_dir && added.modified.is_some());
    }

    #[test]
    fn adding_a_path_already_listed_keeps_one_row() {
        let d = Dir::new("add-dup");
        let (mut state, _) = opened(&d);
        assert_eq!(add_files(&mut state, &d, &["a.bin"]), 4);
        let (entries, _) = disk_entries(&[d.0.join("a.bin"), d.0.join("a.bin")]);
        assert_eq!(add_rows(state.tab_mut(0), entries), Ok(0));
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().entries.len(),
            4
        );
    }

    #[test]
    fn added_rows_get_empty_extra_columns() {
        let d = Dir::new("add-csv");
        let csv = d.0.join("list.csv");
        std::fs::write(&csv, "Filename,Size,Comment\n/nowhere/x.txt,1,hello\n").unwrap();
        let mut state = state();
        state.run(0, Action::FileList(FileListCmd::Open(Some(csv))));
        loaded(&mut state);
        searched(&mut state);
        assert_eq!(add_files(&mut state, &d, &["a.bin"]), 2);
        let list = state.tab(0).filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Comment"]);
        assert_eq!(list.entries[0].extra, ["hello"]);
        assert_eq!(list.entries[1].extra, [""]);
    }

    #[test]
    fn saving_after_adding_writes_the_new_rows() {
        let d = Dir::new("add-save");
        let (mut state, efu) = opened(&d);
        add_files(&mut state, &d, &["a.bin"]);
        saved(&mut state);
        let list = read_file(&efu, &Limits::default()).unwrap();
        let names: Vec<&str> = list.entries.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["Music", "song.mp3", "notes.txt", "a.bin"]);
        assert_eq!(list.entries[3].size, Some(5));
        assert!(!state.tab(0).filelist_edited);
    }

    /// `text` written as `name` in `d`, opened as tab 0 and listed in full.
    fn opened_text(d: &Dir, name: &str, text: &str) -> (AppState, PathBuf) {
        let path = d.0.join(name);
        std::fs::write(&path, text).unwrap();
        let mut state = state();
        state.run(0, Action::FileList(FileListCmd::Open(Some(path.clone()))));
        loaded(&mut state);
        searched(&mut state);
        (state, path)
    }

    /// Fails when a file list message (a save finishing) arrives within 300 ms.
    fn no_filelist_msg(state: &mut AppState) {
        while let Ok(msg) = state.rx.recv_timeout(Duration::from_millis(300)) {
            assert!(!matches!(msg, Msg::FileList(_)), "a save ran");
            state.apply(msg);
        }
    }

    /// Tab 0's list, as a column dialog opened on it carries it.
    fn own(state: &AppState) -> ListRef {
        ListRef(state.tab(0).filelist.clone().unwrap())
    }

    fn last_toast(state: &AppState) -> (String, crate::toast::Level) {
        let t = state.toasts.list.last().expect("a toast");
        (t.text.clone(), t.level)
    }

    #[test]
    fn save_refuses_a_lossy_list_and_leaves_the_file() {
        let d = Dir::new("lossy");
        let text = "#EXTM3U\n#EXTINF:12,Artist - Song\n/nowhere/song.mp3\n/nowhere/notes.txt\n";
        let (mut state, path) = opened_text(&d, "play.m3u", text);
        remove_notes(&mut state);
        state.run(0, Action::FileList(FileListCmd::Save));
        let (toast, level) = last_toast(&state);
        assert_eq!(level, crate::toast::Level::Error);
        assert!(toast.starts_with("Not saved: "), "{toast}");
        assert!(!state.tab(0).filelist_saving);
        assert!(state.tab(0).filelist_edited);
        // Nothing was written, now or later.
        no_filelist_msg(&mut state);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn save_keeps_a_plain_path_list_as_text() {
        let d = Dir::new("lst");
        let (mut state, path) =
            opened_text(&d, "files.lst", "/nowhere/song.mp3\n/nowhere/notes.txt\n");
        remove_notes(&mut state);
        saved(&mut state);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), ["/nowhere/song.mp3"]);
        assert!(!state.tab(0).filelist_edited);
    }

    #[test]
    fn a_second_save_while_one_runs_is_refused() {
        let d = Dir::new("save-twice");
        let (mut state, _) = opened(&d);
        remove_notes(&mut state);
        state.run(0, Action::FileList(FileListCmd::Save));
        assert!(state.tab(0).filelist_saving);
        state.run(0, Action::FileList(FileListCmd::Save));
        assert_eq!(
            last_toast(&state),
            (
                tr("menu.save_in_progress").to_owned(),
                crate::toast::Level::Info
            )
        );
        loaded(&mut state);
        assert!(!state.tab(0).filelist_saving);
        assert!(!state.tab(0).filelist_edited);
        // Only the one save ran.
        no_filelist_msg(&mut state);
    }

    #[test]
    fn an_older_save_finishing_last_keeps_the_tab_marked() {
        let d = Dir::new("save-race");
        let (mut state, efu) = opened(&d);
        let older = state.tab(0).filelist.clone().unwrap();
        remove_notes(&mut state);
        let newer = state.tab(0).filelist.clone().unwrap();
        let saved_msg = |list| {
            Msg::FileList(FileListMsg::Saved {
                pane: 0,
                path: efu.clone(),
                list,
                result: Ok(()),
            })
        };
        state.apply(saved_msg(newer));
        assert!(!state.tab(0).filelist_edited);
        let toasts = state.toasts.list.len();
        // The file now holds the older list: the tab is not saved any more.
        state.apply(saved_msg(older));
        assert!(state.tab(0).filelist_edited);
        assert_eq!(state.toasts.list.len(), toasts, "no Saved toast");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_count_as_failed_when_added() {
        use std::os::unix::ffi::OsStrExt;
        let d = Dir::new("non-utf8");
        let path = d.0.join(std::ffi::OsStr::from_bytes(b"bad\xff.bin"));
        // shortcut: APFS refuses names that are not UTF-8, so on macOS this only checks
        // that a missing one fails; Linux runs the real case.
        let _ = std::fs::write(&path, b"x");
        let (entries, failed) = disk_entries(&[path]);
        assert!(entries.is_empty());
        assert_eq!(failed, 1);
    }

    #[test]
    fn export_keeps_an_unrelated_part_file() {
        let d = Dir::new("part");
        let src = d.0.join("in.efu");
        std::fs::write(&src, "Filename\r\n\"C:\\a.txt\"\r\n").unwrap();
        let part = d.0.join("out.csv.part");
        std::fs::write(&part, "mine").unwrap();
        let out = d.0.join("out.csv");
        let code = command(
            FilelistCmd::Export {
                list: src,
                output: out.clone(),
                query: None,
                format: export_args(None),
            },
            false,
        );
        assert_eq!(code, 0);
        assert_eq!(std::fs::read_to_string(&part).unwrap(), "mine");
        assert!(std::fs::read_to_string(&out).unwrap().contains("a.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new("mode");
        let (mut state, efu) = opened(&d);
        std::fs::set_permissions(&efu, std::fs::Permissions::from_mode(0o644)).unwrap();
        remove_notes(&mut state);
        saved(&mut state);
        let mode = std::fs::metadata(&efu).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(
            read_file(&efu, &Limits::default()).unwrap().entries.len(),
            2
        );
    }

    #[test]
    fn a_bad_list_says_why() {
        let d = Dir::new("bad");
        let efu = d.0.join("bad.efu");
        std::fs::write(&efu, "Path,Size\n/a,1\n").unwrap();
        let mut state = state();
        let tabs = state.panes[0].tabs.len();
        state.run(0, Action::FileList(FileListCmd::Open(Some(efu))));
        loaded(&mut state);
        assert_eq!(state.panes[0].tabs.len(), tabs, "no tab");
    }

    #[test]
    fn rows_become_entries() {
        let e = Entry {
            path: VPath::local(std::env::temp_dir().join("x.txt")),
            name: "x.txt".into(),
            kind: Kind::File,
            size: 9,
            modified: Some(std::time::UNIX_EPOCH + Duration::from_secs(1)),
            hidden: true,
            is_link: false,
            encrypted: false,
            ext: "txt".into(),
        };
        let l = list_entry(&e);
        assert_eq!(l.size, Some(9));
        assert_eq!(l.attributes, Some(ATTR_HIDDEN));
        assert_eq!(l.modified, Some(116_444_736_010_000_000));
        assert!(l.path.ends_with("x.txt"));
    }

    /// `text` written as `name` in `d`, read and applied as an Import into the tab whose
    /// list is `list`.
    fn import(state: &mut AppState, d: &Dir, list: Arc<FileListSearcher>, name: &str, text: &str) {
        let path = d.0.join(name);
        std::fs::write(&path, text).unwrap();
        let imported = read_file(&path, &Limits::default()).unwrap();
        let why = imported.lossy.clone();
        let entries = map_columns(&list.list().columns, imported);
        let result = merge_rows(list.list(), entries, Limits::default().max_rows)
            .map(|m| (m, why))
            .map_err(ImportError::TooMany);
        state.apply(Msg::FileList(FileListMsg::Imported {
            pane: 0,
            list,
            name: name.into(),
            result,
        }));
    }

    #[test]
    fn importing_a_list_adds_new_rows_and_maps_columns_by_name() {
        let d = Dir::new("import");
        let csv = "Filename,Owner\n/nowhere/a.txt,ann\n/nowhere/b.txt,bob\n";
        let (mut state, _) = opened_text(&d, "owners.csv", csv);
        let list = state.tab(0).filelist.clone().unwrap();
        let efu = "Filename,Size,Comment,OWNER\n/nowhere/b.txt,2,x,zed\n/nowhere/c.txt,3,y,cat\n/nowhere/d.txt,4,z,dan\n/nowhere/c.txt,3,y,cat\n";
        import(&mut state, &d, list, "more.efu", efu);
        let (text, _) = last_toast(&state);
        assert_eq!(text, "Imported 2 rows from more.efu; 2 were already listed");
        searched(&mut state);
        let tab = state.tab_mut(0);
        assert!(tab.filelist_edited);
        assert_eq!(tab.visible(false).len(), 4);
        let list = tab.filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Owner"]);
        let rows: Vec<(&str, &[String])> = (list.entries.iter())
            .map(|e| (e.name(), e.extra.as_slice()))
            .collect();
        let owner = |s: &str| vec![s.to_owned()];
        assert_eq!(
            rows,
            [
                ("a.txt", owner("ann").as_slice()),
                ("b.txt", owner("bob").as_slice()),
                ("c.txt", owner("cat").as_slice()),
                ("d.txt", owner("dan").as_slice()),
            ]
        );
        assert_eq!(list.entries[2].size, Some(3));
    }

    #[test]
    fn importing_a_lossy_list_says_so_and_a_bad_one_says_why() {
        let d = Dir::new("import-lossy");
        let (mut state, _) = opened(&d);
        let list = state.tab(0).filelist.clone().unwrap();
        import(
            &mut state,
            &d,
            list.clone(),
            "odd.efu",
            "Filename,Size\n/nowhere/x.txt,lots\n",
        );
        let (text, _) = last_toast(&state);
        assert!(
            text.starts_with("Imported 1 rows from odd.efu; not everything"),
            "{text}"
        );
        let stale = state.tab(0).filelist.clone().unwrap();
        state.apply(Msg::FileList(FileListMsg::Imported {
            pane: 0,
            list: stale,
            name: "gone.efu".into(),
            result: Err(ImportError::Read("no such file".into())),
        }));
        let (text, level) = last_toast(&state);
        assert_eq!(text, "Import: no such file");
        assert_eq!(level, crate::toast::Level::Error);
    }

    fn row(path: &str) -> filelist::Entry {
        filelist::Entry {
            path: path.into(),
            ..filelist::Entry::default()
        }
    }

    fn list_of(kind: ListKind, paths: &[&str]) -> FileList {
        FileList {
            entries: paths.iter().map(|p| row(p)).collect(),
            kind: Some(kind),
            ..FileList::default()
        }
    }

    #[test]
    fn merge_rows_refuses_a_list_past_the_row_limit() {
        let d = Dir::new("import-cap");
        let (mut state, _) = opened_text(&d, "list.txt", "/nowhere/a.txt\n/nowhere/b.txt\n");
        let list = state.tab(0).filelist.clone().unwrap();
        let entries = vec![row("/nowhere/c.txt"), row("/nowhere/d.txt")];
        let result = merge_rows(list.list(), entries.clone(), 3);
        assert_eq!(result.unwrap_err(), 3);
        // Repeats do not count against the limit.
        let again = vec![row("/nowhere/a.txt"), row("/nowhere/c.txt")];
        assert_eq!(merge_rows(list.list(), again, 3).unwrap().added, 1);
        let result = merge_rows(list.list(), entries, 3)
            .map(|m| (m, None))
            .map_err(ImportError::TooMany);
        state.apply(Msg::FileList(FileListMsg::Imported {
            pane: 0,
            list: list.clone(),
            name: "more.txt".into(),
            result,
        }));
        let (text, level) = last_toast(&state);
        assert_eq!(
            text,
            "The list would have more than 3 rows; nothing was added"
        );
        assert_eq!(level, crate::toast::Level::Error);
        let tab = state.tab(0);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &list));
        assert!(!tab.filelist_edited);
    }

    #[test]
    fn importing_into_a_text_list_marks_rows_it_cannot_keep_as_lossy() {
        let d = Dir::new("import-txt");
        let text = "/nowhere/a.txt\n/nowhere/b.txt\n";
        let (mut state, path) = opened_text(&d, "list.txt", text);
        let list = state.tab(0).filelist.clone().unwrap();
        import(&mut state, &d, list, "paths.txt", "/nowhere/c.txt\n");
        assert_eq!(state.tab(0).filelist.as_ref().unwrap().list().lossy, None);
        let list = state.tab(0).filelist.clone().unwrap();
        import(
            &mut state,
            &d,
            list,
            "sized.efu",
            "Filename,Size\n/nowhere/d.txt,3\n",
        );
        let lossy = state.tab(0).filelist.as_ref().unwrap().list().lossy.clone();
        assert_eq!(lossy.as_deref(), Some(LOSSY_ADDED));
        state.run(0, Action::FileList(FileListCmd::Save));
        let (toast, level) = last_toast(&state);
        assert_eq!(level, crate::toast::Level::Error);
        let refused = tr("menu.save_lossy").replace("{why}", LOSSY_ADDED);
        assert_eq!(toast, refused);
        no_filelist_msg(&mut state);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // Paths a line list cannot hold as they are.
        let txt = list_of(ListKind::Txt, &["/nowhere/a.txt"]);
        let m3u = list_of(ListKind::M3u, &["/nowhere/a.txt"]);
        for (list, path) in [
            (&txt, "/nowhere/new\nline.txt"),
            (&txt, " /nowhere/spaced.txt"),
            (&m3u, "#nowhere.mp3"),
        ] {
            let merged = merge_rows(list, vec![row(path)], 10).unwrap();
            assert_eq!(merged.lossy.as_deref(), Some(LOSSY_ADDED), "{path:?}");
        }
        // A list's own reason stays first.
        let mut odd = txt.clone();
        odd.lossy = Some("first".into());
        let merged = merge_rows(&odd, vec![row("/a\nb")], 10).unwrap();
        assert_eq!(merged.lossy.as_deref(), Some("first"));
        // An M3U path with # inside, or a text list's, is kept.
        assert_eq!(
            merge_rows(&txt, vec![row("#x.txt")], 10).unwrap().lossy,
            None
        );
        assert_eq!(
            merge_rows(&m3u, vec![row("/a/#b.mp3")], 10).unwrap().lossy,
            None
        );
    }

    #[test]
    fn importing_into_an_efu_list_keeps_it_clean() {
        let d = Dir::new("import-efu");
        let (mut state, _) = opened(&d);
        let list = state.tab(0).filelist.clone().unwrap();
        import(
            &mut state,
            &d,
            list,
            "more.efu",
            "Filename,Size\n/nowhere/c.txt,3\n\"/nowhere/new\nline.txt\",4\n",
        );
        let list = state.tab(0).filelist.as_ref().unwrap().list();
        assert_eq!(list.lossy, None);
        assert_eq!(list.entries.len(), 5);
        assert_eq!(list.entries[3].size, Some(3));
        assert_eq!(list.entries[4].path, "/nowhere/new\nline.txt");
    }

    #[test]
    fn merge_rows_skips_paths_same_file_key_matches() {
        let list = list_of(ListKind::Efu, &["/nowhere/a.txt"]);
        let entries = vec![
            row("/nowhere/a.txt"),
            row("/nowhere/b.txt"),
            row("/nowhere/b.txt"),
            row("/nowhere/A.txt"),
        ];
        let merged = merge_rows(&list, entries, 10).unwrap();
        let keys: Vec<String> = (merged.entries.iter())
            .map(|e| same_file_key(&e.path))
            .collect();
        let unique: std::collections::HashSet<&String> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        // macOS and Linux compare exactly: A.txt is another file.
        let added = if cfg!(windows) { 1 } else { 2 };
        assert_eq!((merged.added, merged.dups), (added, 4 - added));
        assert_eq!(merged.entries.len(), 1 + added);
    }

    #[cfg(windows)]
    #[test]
    fn merge_rows_ignores_case_on_windows() {
        let list = list_of(ListKind::Efu, &[r"C:\Windows\notepad.exe"]);
        let merged = merge_rows(&list, vec![row(r"C:\WINDOWS\notepad.exe")], 10).unwrap();
        assert_eq!((merged.added, merged.dups), (0, 1));
    }

    #[test]
    fn importing_into_a_changed_list_is_dropped() {
        let d = Dir::new("import-stale");
        let (mut state, _) = opened(&d);
        let stale = state.tab(0).filelist.clone().unwrap();
        remove_notes(&mut state);
        import(
            &mut state,
            &d,
            stale,
            "more.efu",
            "Filename\n/nowhere/new.txt\n",
        );
        let list = state.tab(0).filelist.as_ref().unwrap().list();
        assert_eq!(list.entries.len(), 2);
        assert_eq!(
            last_toast(&state).0,
            "The list changed while it was read; nothing was imported"
        );
    }

    #[test]
    fn removing_missing_files_drops_only_gone_paths() {
        let d = Dir::new("missing");
        let (a, b, gone) = (d.0.join("a.txt"), d.0.join("b.txt"), d.0.join("gone.txt"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let mut paths = vec![a.clone(), b.clone(), gone.clone()];
        #[cfg(unix)]
        {
            let link = d.0.join("dangling");
            std::os::unix::fs::symlink(d.0.join("nothing"), &link).unwrap();
            paths.push(link);
        }
        let mut text: String = (paths.iter())
            .map(|p| format!("{}\n", p.display()))
            .collect();
        // Not a local absolute path: it cannot be checked, so it stays.
        text.push_str("relative/x.txt\n");
        let (mut state, _) = opened_text(&d, "list.txt", &text);
        std::fs::remove_file(&b).unwrap();

        let list = state.tab(0).filelist.clone().unwrap();
        let mut missing = missing_paths(list.list());
        missing.sort();
        let mut want = vec![VPath::local(&b).display(), VPath::local(&gone).display()];
        want.sort();
        assert_eq!(missing, want);

        state.run(0, Action::FileList(FileListCmd::RemoveMissing));
        loaded(&mut state);
        assert_eq!(
            last_toast(&state).0,
            "Removed 2 missing files from the list"
        );
        searched(&mut state);
        let tab = state.tab_mut(0);
        assert!(tab.filelist_edited);
        assert_eq!(tab.visible(false).len(), paths.len() - 1);
        let list = tab.filelist.as_ref().unwrap().list();
        let names: Vec<&str> = list.entries.iter().map(|e| e.name()).collect();
        assert!(names.contains(&"a.txt") && names.contains(&"x.txt"));
        assert!(!names.contains(&"b.txt") && !names.contains(&"gone.txt"));
        #[cfg(unix)]
        assert!(names.contains(&"dangling"));

        // Nothing else is gone.
        state.run(0, Action::FileList(FileListCmd::RemoveMissing));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Every listed file exists");
    }

    #[test]
    fn a_missing_check_for_an_old_list_is_dropped() {
        let d = Dir::new("missing-stale");
        let (mut state, _) = opened(&d);
        let stale = state.tab(0).filelist.clone().unwrap();
        let missing = vec![VPath::local("/nowhere/Music").display()];
        remove_notes(&mut state);
        state.apply(Msg::FileList(FileListMsg::Missing {
            pane: 0,
            list: stale,
            missing,
        }));
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().entries.len(),
            2
        );
        assert_eq!(
            last_toast(&state).0,
            "The list changed during the check; nothing was removed"
        );
    }

    #[test]
    fn remove_duplicates_keeps_the_first_row_per_path() {
        let d = Dir::new("dups");
        let text = "Filename,Size,Tag\n/nowhere/a.txt,1,first\n/nowhere/b.txt,2,b\n/nowhere/a.txt,1,second\n";
        let (mut state, path) = opened_text(&d, "dups.efu", text);
        state.run(0, Action::FileList(FileListCmd::RemoveDuplicates));
        assert_eq!(last_toast(&state).0, "Removed 1 duplicate rows");
        searched(&mut state);
        let tab = state.tab_mut(0);
        assert!(tab.filelist_edited);
        assert_eq!(tab.visible(false).len(), 2);
        let list = tab.filelist.as_ref().unwrap().list();
        let rows: Vec<(&str, &[String])> = (list.entries.iter())
            .map(|e| (e.name(), e.extra.as_slice()))
            .collect();
        assert_eq!(
            rows,
            [
                ("a.txt", &["first".to_owned()][..]),
                ("b.txt", &["b".to_owned()][..])
            ]
        );
        saved(&mut state);
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.entries.len(), 2);
        assert_eq!(list.entries[0].extra, ["first"]);
    }

    #[test]
    fn remove_duplicates_without_duplicates_changes_nothing() {
        let d = Dir::new("no-dups");
        let (mut state, _) = opened(&d);
        let before = state.tab(0).filelist.clone().unwrap();
        state.run(0, Action::FileList(FileListCmd::RemoveDuplicates));
        assert_eq!(last_toast(&state).0, "No duplicate rows");
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    const OWNERS: &str = "Filename,Comment,Owner\n/nowhere/a.txt,one,ann\n/nowhere/b.txt,two,bob\n";

    #[test]
    fn removing_a_column_drops_its_values_and_marks_the_list_edited() {
        let d = Dir::new("rm-col");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::RemoveColumn(0)));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Removed the column Comment");
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let list = tab.filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Owner"]);
        let extra: Vec<_> = list.entries.iter().map(|e| e.extra.clone()).collect();
        assert_eq!(extra, [["ann"], ["bob"]]);
    }

    #[test]
    fn saving_after_removing_a_column_writes_without_it() {
        let d = Dir::new("rm-col-save");
        let (mut state, path) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::RemoveColumn(0)));
        loaded(&mut state);
        saved(&mut state);
        let text = std::fs::read_to_string(&path).unwrap();
        let header = text.lines().next().unwrap();
        assert!(!header.contains("Comment"), "{header}");
        assert!(header.contains("Owner"), "{header}");
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.columns, ["Owner"]);
        assert_eq!(list.entries[0].extra, ["ann"]);
        assert_eq!(list.entries[1].extra, ["bob"]);
    }

    #[test]
    fn remove_column_out_of_range_changes_nothing() {
        let d = Dir::new("rm-col-range");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        state.run(0, Action::FileList(FileListCmd::RemoveColumn(5)));
        assert_eq!(last_toast(&state).1, crate::toast::Level::Error);
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn rename_column_changes_the_header_and_marks_the_list_edited() {
        let d = Dir::new("ren-col");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::RenameColumn(0)));
        match &state.dialog {
            Some(crate::dialogs::Dialog::ColumnName { index, text, .. }) => {
                assert_eq!((*index, text.as_str()), (0, "Comment"));
            }
            _ => panic!("no column name dialog"),
        }
        let cmd = FileListCmd::SetColumnName(own(&state), 0, " Notes ".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Renamed the column Comment to Notes");
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let list = tab.filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Notes", "Owner"]);
        assert_eq!(list.entries[0].extra, ["one", "ann"]);
    }

    #[test]
    fn rename_column_to_its_own_name_is_not_an_edit() {
        let d = Dir::new("ren-col-same");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        let cmd = FileListCmd::SetColumnName(own(&state), 0, "Comment".into());
        state.run(0, Action::FileList(cmd));
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn rename_column_refuses_a_name_the_reader_would_take_as_a_known_column() {
        let d = Dir::new("ren-col-known");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        for name in ["size", "Full Path", " FILENAME "] {
            let list = before.list();
            assert_eq!(
                rename_column(list, 0, name).err(),
                Some("menu.column_name_known")
            );
            let cmd = FileListCmd::SetColumnName(own(&state), 0, name.into());
            state.run(0, Action::FileList(cmd));
            assert_eq!(last_toast(&state).1, crate::toast::Level::Error);
        }
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn rename_column_refuses_a_duplicate_ignoring_case_and_empty_names() {
        let list =
            keel_search::filelist::read(OWNERS.as_bytes(), ListKind::Csv, &Limits::default())
                .unwrap();
        let err = |name| rename_column(&list, 0, name).err();
        assert_eq!(err("owner"), Some("menu.column_name_taken"));
        assert_eq!(err("  "), Some("menu.column_name_empty"));
        assert_eq!(err("a\nb"), Some("menu.column_name_control"));
        assert_eq!(err("a\rb"), Some("menu.column_name_control"));
        assert_eq!(err("a\tb"), Some("menu.column_name_control"));
        // Changing only its own case is a rename.
        assert_eq!(
            rename_column(&list, 0, "COMMENT").unwrap().columns,
            ["COMMENT", "Owner"]
        );
    }

    #[test]
    fn rename_column_out_of_range_changes_nothing() {
        let d = Dir::new("ren-col-range");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        state.run(0, Action::FileList(FileListCmd::RenameColumn(5)));
        assert!(state.dialog.is_none());
        assert_eq!(last_toast(&state).0, "The list has no such column");
        state.run(
            0,
            Action::FileList(FileListCmd::SetColumnName(own(&state), 5, "X".into())),
        );
        assert_eq!(last_toast(&state).1, crate::toast::Level::Error);
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn a_renamed_column_survives_save_and_reread() {
        let d = Dir::new("ren-col-save");
        let text = "Filename,Size,Comment\n/nowhere/a.txt,1,one\n/nowhere/b.txt,2,two\n";
        let (mut state, path) = opened_text(&d, "notes.efu", text);
        let cmd = FileListCmd::SetColumnName(own(&state), 0, "Notes".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        saved(&mut state);
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.columns, ["Notes"]);
        assert_eq!(list.entries[0].extra, ["one"]);
        assert_eq!(list.entries[1].extra, ["two"]);
    }

    /// Selects tab 0's rows whose file is named one of `names`.
    fn select(state: &mut AppState, names: &[&str]) {
        let tab = state.tab_mut(0);
        let rows: Vec<String> = (tab.entries().iter())
            .filter(|e| names.contains(&e.path.name()))
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(rows.len(), names.len());
        tab.selected.extend(rows);
    }

    fn extras(state: &AppState) -> Vec<Vec<String>> {
        let list = state.tab(0).filelist.as_ref().unwrap().list();
        list.entries.iter().map(|e| e.extra.clone()).collect()
    }

    #[test]
    fn setting_a_value_changes_only_the_selected_rows_and_marks_the_list_edited() {
        let d = Dir::new("set-value");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        select(&mut state, &["a.txt"]);
        state.run(0, Action::FileList(FileListCmd::EditValue(1)));
        match &state.dialog {
            Some(crate::dialogs::Dialog::ColumnValue {
                index, name, text, ..
            }) => {
                assert_eq!((*index, name.as_str(), text.as_str()), (1, "Owner", "ann"));
            }
            _ => panic!("no column value dialog"),
        }
        let cmd = FileListCmd::SetValue(own(&state), 1, " cy ".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Set Owner for 1 rows");
        assert!(state.tab(0).filelist_edited);
        assert_eq!(extras(&state), [["one", " cy "], ["two", "bob"]]);
        // Rows that differ open the dialog empty.
        select(&mut state, &["b.txt"]);
        state.run(0, Action::FileList(FileListCmd::EditValue(1)));
        match &state.dialog {
            Some(crate::dialogs::Dialog::ColumnValue { text, .. }) => assert_eq!(text, ""),
            _ => panic!("no column value dialog"),
        }
    }

    #[test]
    fn set_value_counts_only_the_rows_it_changed() {
        let list =
            keel_search::filelist::read(OWNERS.as_bytes(), ListKind::Csv, &Limits::default())
                .unwrap();
        let rows = HashSet::from([
            VPath::local("/nowhere/b.txt").display(),
            VPath::local("/nowhere/not-in-the-list.txt").display(),
        ]);
        let (set, n) = set_value(&list, &rows, 0, "x").unwrap();
        assert_eq!(n, 1);
        assert_eq!(set.entries[0].extra, ["one", "ann"]);
        assert_eq!(set.entries[1].extra, ["x", "bob"]);
        assert_eq!(set_value(&list, &HashSet::new(), 0, "x").unwrap().1, 0);
    }

    #[test]
    fn a_column_edit_is_dropped_when_the_list_changed_meanwhile() {
        let d = Dir::new("edit-stale");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let stale = state.tab(0).filelist.clone().unwrap();
        state.tab_mut(0).filelist = Some(Arc::new(
            FileListSearcher::new(stale.label(), stale.list().clone()).with_cap(LIST_HITS),
        ));
        let current = state.tab(0).filelist.clone().unwrap();
        let edited = drop_column(stale.list(), 0);
        state.apply(Msg::FileList(FileListMsg::Edited {
            pane: 0,
            list: stale,
            result: Ok((edited, "Removed the column Comment".into())),
        }));
        let tab = state.tab(0);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &current));
        assert!(!tab.filelist_edited);
        assert_eq!(tab.filelist.as_ref().unwrap().list().columns.len(), 2);
        assert_eq!(
            last_toast(&state),
            (
                tr("menu.list_changed").to_owned(),
                crate::toast::Level::Error
            )
        );
    }

    #[test]
    fn setting_a_value_pads_short_rows() {
        let list = keel_search::filelist::read(
            "Filename,Comment,Owner\n/nowhere/a.txt\n/nowhere/b.txt,two,bob\n".as_bytes(),
            ListKind::Csv,
            &Limits::default(),
        )
        .unwrap();
        let mut list = list;
        list.entries[0].extra.clear();
        let rows = HashSet::from([VPath::local("/nowhere/a.txt").display()]);
        let (set, n) = set_value(&list, &rows, 1, "cy").unwrap();
        assert_eq!(n, 1);
        assert_eq!(set.entries[0].extra, ["", "cy"]);
        assert_eq!(set.entries[1].extra, ["two", "bob"]);
        assert_eq!(set.kind, list.kind);
        assert_eq!(
            set_value(&list, &rows, 2, "x").err(),
            Some("menu.no_such_column")
        );
    }

    #[test]
    fn a_value_with_a_newline_is_refused() {
        let d = Dir::new("set-value-nl");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        select(&mut state, &["a.txt"]);
        for value in ["a\nb", "a\rb"] {
            let cmd = FileListCmd::SetValue(own(&state), 0, value.into());
            state.run(0, Action::FileList(cmd));
            assert_eq!(last_toast(&state).0, tr("menu.value_newline"));
        }
        // A tab is fine outside TSV.
        let rows = HashSet::from([VPath::local("/nowhere/a.txt").display()]);
        assert!(set_value(before.list(), &rows, 0, "a\tb").is_ok());
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn a_tsv_value_with_a_tab_is_refused() {
        let d = Dir::new("set-value-tab");
        let text = "Filename\tComment\n/nowhere/a.txt\tone\n/nowhere/b.txt\ttwo\n";
        let (mut state, _) = opened_text(&d, "notes.tsv", text);
        let before = state.tab(0).filelist.clone().unwrap();
        assert_eq!(before.list().kind, Some(ListKind::Tsv));
        select(&mut state, &["a.txt"]);
        let cmd = FileListCmd::SetValue(own(&state), 0, "a\tb".into());
        state.run(0, Action::FileList(cmd));
        assert_eq!(last_toast(&state).0, tr("menu.value_tab"));
        assert!(!state.tab(0).filelist_edited);
        assert!(Arc::ptr_eq(
            state.tab(0).filelist.as_ref().unwrap(),
            &before
        ));
    }

    #[test]
    fn set_values_survive_save_and_reopen() {
        let d = Dir::new("set-value-save");
        let (mut state, path) = opened_text(&d, "owners.csv", OWNERS);
        select(&mut state, &["a.txt", "b.txt"]);
        let cmd = FileListCmd::SetValue(own(&state), 0, "x, \"y\"".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Set Comment for 2 rows");
        saved(&mut state);
        assert!(!state.tab(0).filelist_edited);
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.columns, ["Comment", "Owner"]);
        assert_eq!(list.entries[0].extra, ["x, \"y\"", "ann"]);
        assert_eq!(list.entries[1].extra, ["x, \"y\"", "bob"]);
    }

    #[test]
    fn edit_value_with_nothing_selected_is_refused() {
        let d = Dir::new("set-value-none");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        state.run(0, Action::FileList(FileListCmd::EditValue(0)));
        assert!(state.dialog.is_none());
        assert_eq!(last_toast(&state).0, tr("menu.value_nothing_selected"));
        state.run(
            0,
            Action::FileList(FileListCmd::SetValue(own(&state), 0, "x".into())),
        );
        assert_eq!(last_toast(&state).0, tr("menu.value_nothing_selected"));
        select(&mut state, &["a.txt"]);
        state.run(0, Action::FileList(FileListCmd::EditValue(5)));
        assert!(state.dialog.is_none());
        assert_eq!(last_toast(&state).0, tr("menu.no_such_column"));
        assert!(!state.tab(0).filelist_edited);
        assert!(Arc::ptr_eq(
            state.tab(0).filelist.as_ref().unwrap(),
            &before
        ));
    }

    #[test]
    fn drop_column_keeps_kind_and_lossy_and_short_rows() {
        let mut list =
            keel_search::filelist::read(OWNERS.as_bytes(), ListKind::Csv, &Limits::default())
                .unwrap();
        list.lossy = Some("why".into());
        list.entries[1].extra.truncate(1);
        let out = drop_column(&list, 1);
        assert_eq!(out.columns, ["Comment"]);
        assert_eq!(out.entries[0].extra, ["one"]);
        assert_eq!(out.entries[1].extra, ["two"]);
        assert_eq!(out.kind, list.kind);
        assert_eq!(out.lossy.as_deref(), Some("why"));
    }

    #[test]
    fn move_column_swaps_header_and_values_and_marks_the_list_edited() {
        let d = Dir::new("mv-col");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::MoveColumn(0, true)));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Moved the column Comment");
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let list = tab.filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Owner", "Comment"]);
        let extra: Vec<_> = list.entries.iter().map(|e| e.extra.clone()).collect();
        assert_eq!(extra, [["ann", "one"], ["bob", "two"]]);
        state.run(0, Action::FileList(FileListCmd::MoveColumn(1, false)));
        loaded(&mut state);
        let list = state.tab(0).filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Comment", "Owner"]);
        assert_eq!(list.entries[0].extra, ["one", "ann"]);
    }

    #[test]
    fn move_column_pads_short_rows_so_values_stay_in_their_column() {
        let text = "Filename,A,B,C\n/nowhere/a.txt,a1,b1,c1\n";
        let mut list =
            keel_search::filelist::read(text.as_bytes(), ListKind::Csv, &Limits::default())
                .unwrap();
        list.lossy = Some("why".into());
        let row = list.entries[0].clone();
        list.entries = vec![row.clone(), row.clone(), row];
        list.entries[1].extra.truncate(1); // only A
        list.entries[2].extra.truncate(2); // A and B
        let out = move_column(&list, 1, true).unwrap();
        assert_eq!(out.columns, ["A", "C", "B"]);
        assert_eq!(out.entries[0].extra, ["a1", "c1", "b1"]);
        // Neither B nor C: unchanged.
        assert_eq!(out.entries[1].extra, ["a1"]);
        // B only: padded, so b1 stays under B.
        assert_eq!(out.entries[2].extra, ["a1", "", "b1"]);
        assert_eq!((out.kind, out.lossy.as_deref()), (list.kind, Some("why")));
        let out = move_column(&list, 1, false).unwrap();
        assert_eq!(out.columns, ["B", "A", "C"]);
        assert_eq!(out.entries[1].extra, ["", "a1"]);
    }

    #[test]
    fn move_column_past_either_end_changes_nothing() {
        let d = Dir::new("mv-col-range");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        let before = state.tab(0).filelist.clone().unwrap();
        for (i, right) in [
            (0, false),
            (1, true),
            (5, true),
            (5, false),
            (usize::MAX, true),
        ] {
            assert!(move_column(before.list(), i, right).is_err());
            state.run(0, Action::FileList(FileListCmd::MoveColumn(i, right)));
            assert_eq!(last_toast(&state).1, crate::toast::Level::Error);
        }
        let tab = state.tab(0);
        assert!(!tab.filelist_edited);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
    }

    #[test]
    fn moved_columns_save_and_read_back_in_the_new_order() {
        let d = Dir::new("mv-col-save");
        let (mut state, path) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::MoveColumn(1, false)));
        loaded(&mut state);
        saved(&mut state);
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.columns, ["Owner", "Comment"]);
        assert_eq!(list.entries[0].extra, ["ann", "one"]);
        assert_eq!(list.entries[1].extra, ["bob", "two"]);
    }

    #[test]
    fn add_column_appends_an_empty_column_and_marks_the_list_edited() {
        let d = Dir::new("add-col");
        let (mut state, _) = opened_text(&d, "owners.csv", OWNERS);
        state.run(0, Action::FileList(FileListCmd::AddColumn));
        match &state.dialog {
            Some(crate::dialogs::Dialog::ColumnName {
                index, text, add, ..
            }) => {
                assert_eq!((*index, text.as_str(), *add), (2, "", true));
            }
            _ => panic!("no column name dialog"),
        }
        let cmd = FileListCmd::NewColumn(own(&state), " Notes ".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Added the column Notes");
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let list = tab.filelist.as_ref().unwrap().list();
        assert_eq!(list.columns, ["Comment", "Owner", "Notes"]);
        assert_eq!(list.entries[0].extra, ["one", "ann", ""]);
        assert_eq!(list.entries[1].extra, ["two", "bob", ""]);
    }

    #[test]
    fn add_column_refuses_known_duplicate_and_empty_names() {
        let mut list =
            keel_search::filelist::read(OWNERS.as_bytes(), ListKind::Csv, &Limits::default())
                .unwrap();
        let err = |list: &FileList, name| add_column(list, name).err();
        assert_eq!(err(&list, "owner"), Some("menu.column_name_taken"));
        assert_eq!(err(&list, " Size "), Some("menu.column_name_known"));
        assert_eq!(err(&list, "  "), Some("menu.column_name_empty"));
        assert_eq!(err(&list, "a\tb"), Some("menu.column_name_control"));
        // A short row is padded so its new value lands under the new column.
        list.lossy = Some("why".into());
        list.entries[1].extra.truncate(1);
        let out = add_column(&list, "Notes").unwrap();
        assert_eq!(out.entries[1].extra, ["two", "", ""]);
        assert_eq!((out.kind, out.lossy.as_deref()), (list.kind, Some("why")));
        // A list as wide as the reader allows takes no more columns.
        list.columns = (0..filelist::MAX_COLUMNS - 5)
            .map(|i| format!("c{i}"))
            .collect();
        assert_eq!(err(&list, "Notes"), Some("menu.add_column_full"));
    }

    #[test]
    fn add_column_is_refused_on_text_and_m3u_lists() {
        for (file, text) in [
            ("files.txt", "/nowhere/a.txt\n/nowhere/b.txt\n"),
            ("play.m3u", "/nowhere/song.mp3\n"),
        ] {
            let d = Dir::new("add-col-format");
            let (mut state, _) = opened_text(&d, file, text);
            let before = state.tab(0).filelist.clone().unwrap();
            state.run(0, Action::FileList(FileListCmd::AddColumn));
            assert!(state.dialog.is_none(), "{file}");
            let (toast, level) = last_toast(&state);
            assert_eq!(level, crate::toast::Level::Error);
            assert!(
                toast.starts_with("Text and M3U lists have no columns"),
                "{toast}"
            );
            state.run(
                0,
                Action::FileList(FileListCmd::NewColumn(own(&state), "Notes".into())),
            );
            let tab = state.tab(0);
            assert!(!tab.filelist_edited, "{file}");
            assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &before));
        }
    }

    #[test]
    fn an_added_column_survives_save_and_reread() {
        let d = Dir::new("add-col-save");
        let text = "Filename,Size,Comment\n/nowhere/a.txt,1,one\n/nowhere/b.txt,2,two\n";
        let (mut state, path) = opened_text(&d, "notes.efu", text);
        let cmd = FileListCmd::NewColumn(own(&state), "Notes".into());
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        saved(&mut state);
        let list = read_file(&path, &Limits::default()).unwrap();
        assert_eq!(list.columns, ["Comment", "Notes"]);
        assert_eq!(list.entries[0].extra, ["one", ""]);
        assert_eq!(list.entries[1].extra, ["two", ""]);
    }

    #[test]
    fn column_name_error_accepts_the_next_index_for_a_new_column() {
        let columns = ["Comment".to_owned(), "Owner".to_owned()];
        assert_eq!(column_name_error(&columns, 2, "Notes"), None);
        assert_eq!(
            column_name_error(&columns, 2, "comment"),
            Some("menu.column_name_taken")
        );
        assert_eq!(
            column_name_error(&columns, 3, "Notes"),
            Some("menu.no_such_column")
        );
    }

    /// `files` (path, size, modified) as an EFU with a `Tag` column ("keep").
    fn tagged_efu(files: &[(&Path, u64, u64)]) -> String {
        let mut text = "Filename,Size,Date Modified,Tag\n".to_owned();
        for (path, size, modified) in files {
            text += &format!("\"{}\",{size},{modified},keep\n", path.display());
        }
        text
    }

    /// 1970-01-01 as a FILETIME.
    const EPOCH: u64 = 116_444_736_000_000_000;

    #[test]
    fn update_rereads_size_and_dates_from_disk() {
        let d = Dir::new("update");
        let file = d.0.join("grew.txt");
        std::fs::write(&file, b"1").unwrap();
        let (mut state, _) = opened_text(&d, "list.efu", &tagged_efu(&[(&file, 1, EPOCH)]));
        std::fs::write(&file, b"1234567890").unwrap();
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Updated 1 rows");
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let row = &tab.filelist.as_ref().unwrap().list().entries[0];
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(row.size, Some(10));
        assert_eq!(row.modified, filetime_from_system(modified));
        assert_ne!(row.modified, Some(EPOCH));
        assert_eq!(row.path, file.display().to_string());
        assert_eq!(row.extra, ["keep"]);
        assert!(!row.is_dir);

        // Read again with nothing changed: the list is the same one.
        let list = tab.filelist.clone().unwrap();
        state.tab_mut(0).filelist_edited = false;
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Updated 0 rows");
        assert!(!state.tab(0).filelist_edited);
        assert!(Arc::ptr_eq(state.tab(0).filelist.as_ref().unwrap(), &list));
    }

    #[test]
    fn update_leaves_missing_files_unchanged_and_counts_them() {
        let d = Dir::new("update-missing");
        let (file, gone) = (d.0.join("a.txt"), d.0.join("gone.txt"));
        std::fs::write(&file, b"abc").unwrap();
        let mut text = tagged_efu(&[(&file, 1, EPOCH), (&gone, 7, EPOCH)]);
        // Not a local absolute path: kept as it is and not counted.
        text += "relative/x.txt,9,,keep\n";
        let (mut state, _) = opened_text(&d, "list.efu", &text);
        let before = state.tab(0).filelist.as_ref().unwrap().list().clone();
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(
            last_toast(&state).0,
            "Updated 1 rows; 1 files were not found"
        );
        let tab = state.tab(0);
        assert!(tab.filelist_edited);
        let after = tab.filelist.as_ref().unwrap().list();
        assert_eq!(after.entries[0].size, Some(3));
        assert_eq!(after.entries[1], before.entries[1]);
        assert_eq!(after.entries[2], before.entries[2]);
    }

    #[test]
    fn update_is_dropped_when_the_list_changed_meanwhile() {
        let d = Dir::new("update-stale");
        let (mut state, _) = opened(&d);
        let stale = state.tab(0).filelist.clone().unwrap();
        let (entries, changed, missing) = reread(stale.list());
        remove_notes(&mut state);
        state.apply(Msg::FileList(FileListMsg::Updated {
            pane: 0,
            list: stale,
            entries,
            changed: changed.max(1),
            missing,
        }));
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().entries.len(),
            2
        );
        assert_eq!(
            last_toast(&state).0,
            "The list changed while it was read; nothing was updated"
        );
    }

    /// `file`'s size and dates as an EFU row with `attributes`, under a full EFU header.
    fn efu_row(file: &Path, attributes: u32) -> String {
        let meta = std::fs::metadata(file).unwrap();
        let time = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(filetime_from_system)
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        format!(
            "Filename,Size,Date Modified,Date Created,Attributes\n\"{}\",{},{},{},{attributes}\n",
            file.display(),
            meta.len(),
            time(meta.modified()),
            time(meta.created()),
        )
    }

    fn updated_attributes(state: &AppState) -> Option<u32> {
        state.tab(0).filelist.as_ref().unwrap().list().entries[0].attributes
    }

    #[test]
    fn update_keeps_attributes_it_cannot_read() {
        const ARCHIVE: u32 = 0x20;
        let d = Dir::new("update-attrs");
        let file = d.0.join("kept.txt");
        std::fs::write(&file, b"abc").unwrap();
        let (mut state, _) = opened_text(&d, "list.efu", &efu_row(&file, ARCHIVE));
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Updated 0 rows");
        assert!(!state.tab(0).filelist_edited);
        assert_eq!(updated_attributes(&state), Some(ARCHIVE));

        // Listed read-only but writable on disk: read-only clears, archive stays.
        let text = efu_row(&file, ARCHIVE | filelist::ATTR_READONLY);
        let (mut state, _) = opened_text(&d, "list.efu", &text);
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Updated 1 rows");
        assert_eq!(updated_attributes(&state), Some(ARCHIVE));
    }

    #[cfg(unix)]
    #[test]
    fn update_reads_readonly_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new("update-readonly");
        let file = d.0.join("locked.txt");
        std::fs::write(&file, b"abc").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let (mut state, _) = opened_text(&d, "list.efu", &efu_row(&file, 0));
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        assert_eq!(last_toast(&state).0, "Updated 1 rows");
        assert_eq!(updated_attributes(&state), Some(filelist::ATTR_READONLY));
    }

    #[test]
    fn update_keeps_folder_sizes() {
        let d = Dir::new("update-folder");
        let folder = d.0.join("sub");
        std::fs::create_dir(&folder).unwrap();
        let text = format!(
            "Filename,Size,Attributes\n\"{}\",123,16\n",
            folder.display()
        );
        let (mut state, _) = opened_text(&d, "list.efu", &text);
        state.run(0, Action::FileList(FileListCmd::Update));
        loaded(&mut state);
        let row = &state.tab(0).filelist.as_ref().unwrap().list().entries[0];
        assert!(row.is_dir);
        assert_eq!(row.size, Some(123));
        assert_eq!(row.attributes, Some(ATTR_DIRECTORY));
    }

    #[test]
    fn export_dialog_and_file_list_messages_in_spanish() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("es");
        for (key, en) in [
            ("filelist_ui.export_heading", "Export results"),
            ("filelist_ui.format", "Format"),
            ("filelist_ui.column_names", "Column names on the first line"),
            ("filelist_ui.save_as", "Save as…"),
            ("filelist_ui.cancel", "Cancel"),
            ("filelist_ui.open_title", "Open file list"),
            ("filelist_ui.export_title", "Export results"),
            ("filelist_ui.add_title", "Add to file list"),
            ("filelist_ui.import_title", "Import file list"),
            ("filelist_ui.lists_filter", "File lists"),
            ("filelist_ui.all_files_filter", "All files"),
            ("filelist_ui.load_failed", "File list: {error}"),
            ("filelist_ui.exported", "Exported {n} rows to {path}"),
            ("filelist_ui.export_failed", "Export: {error}"),
        ] {
            assert_ne!(tr(key), en, "{key}");
        }
        let mut d = ExportDialog {
            format: Format::Csv,
            header: true,
            bom: false,
            selection: false,
            selected: 2,
            shown: 5,
        };
        let h = egui_kittest::Harness::new_ui(|ui| {
            dialog_ui(ui, &mut d, &mut false);
        });
        assert!(h.query_by_label("Exportar resultados").is_some());
        assert!(h.query_by_label("Guardar como…").is_some());
        assert!(h
            .query_by_label("Solo las filas seleccionadas (2 de 5)")
            .is_some());
        assert!(h.query_by_label("Save as…").is_none());
        drop(h);
        crate::i18n::set("en");
    }

    #[test]
    fn save_refuses_a_list_too_wide_to_read_back() {
        let d = Dir::new("too-wide");
        let n = filelist::MAX_COLUMNS - 4;
        let names: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        let text = format!(
            "Filename,{}\n/nowhere/a.txt{}\n",
            names.join(","),
            ",".repeat(n)
        );
        let (mut state, path) = opened_text(&d, "wide.csv", &text);
        assert_eq!(
            state.tab(0).filelist.as_ref().unwrap().list().columns.len(),
            n
        );
        state.run(0, Action::FileList(FileListCmd::Save));
        let (toast, level) = last_toast(&state);
        assert_eq!(level, crate::toast::Level::Error);
        let max = (filelist::MAX_COLUMNS - 5).to_string();
        assert_eq!(toast, tr("menu.save_too_wide").replace("{max}", &max));
        no_filelist_msg(&mut state);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn save_refuses_a_row_too_long_to_read_back() {
        let d = Dir::new("too-long");
        let (mut state, path) = opened_text(&d, "owners.csv", OWNERS);
        select(&mut state, &["a.txt"]);
        let value = "x".repeat(300 * 1024);
        let cmd = FileListCmd::SetValue(own(&state), 0, value);
        state.run(0, Action::FileList(cmd));
        loaded(&mut state);
        assert!(state.tab(0).filelist_edited);
        saved(&mut state);
        let (toast, level) = last_toast(&state);
        assert_eq!(level, crate::toast::Level::Error);
        assert!(toast.contains("longer than"), "{toast}");
        assert_eq!(std::fs::read(&path).unwrap(), OWNERS.as_bytes());
        // The temporary file is gone too.
        assert_eq!(std::fs::read_dir(&d.0).unwrap().count(), 1);
        assert!(state.tab(0).filelist_edited);
    }

    #[test]
    fn export_from_a_list_tab_keeps_its_columns_and_data() {
        let d = Dir::new("export-list");
        let text = "Filename,Size,Date Modified,Date Created,Attributes,Comment\n\
            /nowhere/a.txt,1,133000000000000000,132000000000000000,33,first\n\
            /nowhere/b.txt,,,132500000000000000,33,second\n\
            /nowhere/c.txt,3,,,32,third\n";
        let (mut state, _) = opened_text(&d, "notes.efu", text);
        select(&mut state, &["b.txt", "a.txt"]);
        state.tab_mut(0).visible(false);
        let tab = state.tab(0);
        let out = export_rows(tab, true);
        assert_eq!(out.columns, ["Comment"]);
        // The rows in the order shown, as the list holds them.
        let shown: Vec<String> = rows(tab, true)
            .entries
            .into_iter()
            .map(|e| e.path)
            .collect();
        let got: Vec<String> = (out.entries.iter())
            .map(|e| VPath::local(&e.path).display())
            .collect();
        assert_eq!(got, shown);
        assert_eq!(got.len(), 2);
        let list = tab.filelist.as_ref().unwrap().list();
        for e in &out.entries {
            let own = list.entries.iter().find(|l| l.path == e.path).unwrap();
            assert_eq!(e, own);
            assert!(e.created.is_some());
            assert_eq!(e.attributes, Some(0x21));
        }
        let b = out
            .entries
            .iter()
            .find(|e| e.path.ends_with("b.txt"))
            .unwrap();
        assert_eq!(b.size, None);
        assert_eq!(b.extra, ["second"]);
        // Every shown row when not only the selection.
        assert_eq!(export_rows(tab, false).entries.len(), 3);
        // Written and read back with its column.
        let file = d.0.join("out.efu");
        write_list(&out, &ExportOptions::new(Format::Efu), &file).unwrap();
        let back = read_file(&file, &Limits::default()).unwrap();
        assert_eq!(back.columns, ["Comment"]);
        assert_eq!(back.entries, out.entries);
    }

    #[test]
    fn column_dialog_acts_only_on_its_own_list() {
        let d = Dir::new("own-list");
        let (mut state, _) = opened_text(&d, "a.csv", OWNERS);
        let a = own(&state);
        let b_path = d.0.join("b.csv");
        std::fs::write(&b_path, OWNERS).unwrap();
        state.run(0, Action::FileList(FileListCmd::Open(Some(b_path))));
        loaded(&mut state);
        searched(&mut state);
        let b = own(&state);
        assert!(a != b);
        select(&mut state, &["a.txt"]);
        for cmd in [
            FileListCmd::SetColumnName(a.clone(), 0, "Notes".into()),
            FileListCmd::NewColumn(a.clone(), "Notes".into()),
            FileListCmd::SetValue(a.clone(), 0, "x".into()),
        ] {
            state.run(0, Action::FileList(cmd));
            assert_eq!(
                last_toast(&state),
                (
                    tr("menu.list_changed").to_owned(),
                    crate::toast::Level::Error
                )
            );
        }
        let tab = state.tab(0);
        assert!(Arc::ptr_eq(tab.filelist.as_ref().unwrap(), &b.0));
        assert!(!tab.filelist_edited);
        let tab_a = (state.panes[0].tabs.iter())
            .find(|t| t.filelist.as_ref().is_some_and(|l| Arc::ptr_eq(l, &a.0)))
            .expect("tab A keeps its list");
        assert!(!tab_a.filelist_edited);
        assert_eq!(a.0.list().columns, ["Comment", "Owner"]);
    }
}
