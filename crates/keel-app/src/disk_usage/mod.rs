//! Phase 17 Task 82: the **Disk Usage** window (Ctrl+Shift+U, the palette, a drive's
//! context menu "Analyze disk usage"). It scans drives and folders with
//! [`keel_vfs::du`] on a worker and shows the result as WinDirStat does: the directory
//! tree top-left, the file types top-right and the treemap below ([`chart`], Task 83's
//! widgets: treemap, sunburst or flame graph), all sharing one selection ([`Model`]).
//!
//! - **Select drives** ([`picker`]): all local drives, some drives (used / free bars,
//!   double-click scans one), or folders.
//! - **Tree list**: expandable, a Subtree % bar colored by depth, every column of
//!   [`Column`] (right-click a header to choose), sorting by any, multi-select with the
//!   selection's size in the status line, logical or on-disk sizes.
//! - **File types**: color, extension, the OS's description, bytes, %, files;
//!   unregistered extensions grouped on request; double-click lists only that type in
//!   the tree.
//!
//! Scans run with the scanner's safe defaults (links not followed, hard links counted
//! once, cloud placeholders never read). A newer scan replaces an older one: the older
//! one is cancelled and its result, should it still arrive, is dropped with its channel.

pub mod chart;
pub mod model;
mod os;
pub mod picker;
mod settings_page;
pub mod steps;
#[cfg(test)]
mod tests;
pub mod ui;

pub use model::{Column, FileType, Model};
pub use settings_page::settings_page;

use crate::i18n::tr;
use keel_vfs::du::{self, NodeId, NodeKind, Root, ScanHandle, ScanOptions, Tree};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

/// The window's title (also its egui id, for Esc and the keyboard).
pub const TITLE: &str = "Disk Usage";

/// What the window is asked to do (`Action::DiskUsage`).
#[derive(Clone, Debug, PartialEq)]
pub enum DuCmd {
    /// Ctrl+Shift+U, the palette: shows the window, with Select drives when nothing has
    /// been scanned.
    Open,
    /// Shows the window and scans these (a drive's context menu, Select drives).
    Scan(Vec<Root>),
    /// The palette: scans the active pane's folder (local folders only).
    ScanCurrent,
    /// An analysis tab's operations, run one step at a time (`steps`).
    Plans(Vec<keel_core::Op>),
    /// The tree's context menu: adds a folder to Settings → Disk usage's folders to leave
    /// out (`with_left_out`); the next scan skips it.
    LeaveOut(PathBuf),
}

/// The views in the window's main area: the tree, or one of the analysis tabs
/// (`crate::du_tabs`, Task 84).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Tree,
    Largest,
    Duplicates,
    Search,
    Storage,
    Permissions,
}

impl Tab {
    pub const ALL: [Self; 6] = [
        Self::Tree,
        Self::Largest,
        Self::Duplicates,
        Self::Search,
        Self::Storage,
        Self::Permissions,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tree => tr("disk_usage.tab_tree"),
            Self::Largest => tr("disk_usage.tab_largest"),
            Self::Duplicates => tr("disk_usage.tab_duplicates"),
            Self::Search => tr("disk_usage.tab_search"),
            Self::Storage => tr("disk_usage.tab_storage"),
            Self::Permissions => tr("disk_usage.tab_permissions"),
        }
    }
}

/// The analysis tabs' own states (kept across scans; each notices a new scan itself).
#[derive(Default)]
pub struct Tabs {
    pub largest: crate::du_tabs::largest::State,
    pub duplicates: crate::du_tabs::duplicates::State,
    pub search: crate::du_tabs::search::State,
    pub storage: crate::du_tabs::storage::State,
    pub permissions: crate::du_tabs::permissions::State,
}

/// How the window is arranged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// WinDirStat's: the tree top-left, the file types top-right, the treemap below.
    #[default]
    Classic,
    /// The treemap on the left, the tree and the file types stacked on the right.
    TreemapLeft,
    /// The tree and the file types side by side, no treemap.
    ListsOnly,
}

impl Layout {
    pub const ALL: [Self; 3] = [Self::Classic, Self::TreemapLeft, Self::ListsOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::Classic => tr("disk_usage.layout_classic"),
            Self::TreemapLeft => tr("disk_usage.layout_treemap_left"),
            Self::ListsOnly => tr("disk_usage.layout_lists_only"),
        }
    }
}

/// `[disk_usage]` in the settings: the window's options and splitter positions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuSettings {
    pub layout: Layout,
    /// The tree list's columns, in order (Name always first).
    pub columns: Vec<Column>,
    /// Sizes on disk instead of lengths.
    pub physical: bool,
    /// Percentage is the share of the parent folder instead of the whole scan.
    pub relative: bool,
    /// One "Unregistered" row for every extension the OS has no description for.
    pub group_unregistered: bool,
    /// Lines between the tree list's columns.
    pub grid: bool,
    /// Alternate row shading.
    pub stripes: bool,
    /// Times with seconds.
    pub seconds: bool,
    /// Splitters: the file types list's width, the treemap's height (Classic) or width
    /// (Treemap on the left), the tree's height when stacked.
    pub types_width: f32,
    pub treemap_size: f32,
    pub tree_height: f32,
    /// The chart in the treemap's place, and its options (style, layout, colors).
    pub chart: crate::treemap::widget::Chart,
    pub chart_options: crate::treemap::Options,
    /// Each drive's free space and unknown space as tiles of the chart.
    pub chart_free: bool,
    pub chart_unknown: bool,
    /// How the window's next scan walks (see [`DuSettings::scan_options`]); `keel du`
    /// keeps its own flags.
    pub count_hard_links_once: bool,
    pub follow_symlinks: bool,
    /// Windows only.
    pub follow_junctions: bool,
    pub follow_mount_points: bool,
    /// Leave links out of the tree (`ScanOptions::exclude_reparse_points`).
    pub exclude_links: bool,
    /// Scan filters (see [`DuSettings::scan_filters`]), kept as typed: name globs
    /// separated by `;` or `,`, and the smallest file size (`10MB`; empty is none).
    pub exclude_names: String,
    pub min_size: String,
    pub exclude_hidden: bool,
    /// Windows only.
    pub exclude_system: bool,
    /// Folders to leave out, separated by `;` or new lines (`~` starts the home folder);
    /// one regular expression on the full path; files older or newer than this many
    /// days (empty is none).
    pub exclude_paths: String,
    pub exclude_path_regex: String,
    pub older_than_days: String,
    pub newer_than_days: String,
    /// Scans run at background CPU and disk priority (`ScanOptions::low_priority`).
    pub low_priority: bool,
}

impl Default for DuSettings {
    fn default() -> Self {
        DuSettings {
            layout: Layout::Classic,
            columns: Column::DEFAULT.to_vec(),
            physical: false,
            relative: false,
            group_unregistered: false,
            grid: false,
            stripes: true,
            seconds: false,
            types_width: 360.0,
            treemap_size: 260.0,
            tree_height: 320.0,
            chart: Default::default(),
            chart_options: Default::default(),
            chart_free: true,
            chart_unknown: true,
            count_hard_links_once: true,
            follow_symlinks: false,
            follow_junctions: false,
            follow_mount_points: false,
            exclude_links: false,
            exclude_names: String::new(),
            min_size: String::new(),
            exclude_hidden: false,
            exclude_system: false,
            exclude_paths: String::new(),
            exclude_path_regex: String::new(),
            older_than_days: String::new(),
            newer_than_days: String::new(),
            low_priority: true,
        }
    }
}

fn home() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().to_owned())
}

/// A leave-out entry as a path: `~` at the start is the home folder.
fn expand_home(p: &str, home: Option<&Path>) -> PathBuf {
    match (p.strip_prefix('~'), home) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            h.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(p),
    }
}

/// `list` (Settings → Disk usage → Leave out folders) with `path` added on a line of its
/// own; Ok(None) when an entry already names it, Err when the path holds `;` or a line
/// break, which the list cannot store.
#[allow(clippy::result_unit_err)]
pub fn with_left_out(list: &str, path: &Path) -> Result<Option<String>, ()> {
    let text = path.to_string_lossy();
    if text.contains([';', '\n', '\r']) {
        return Err(());
    }
    // Windows and macOS file systems ignore case by default.
    let key = |p: &Path| match cfg!(any(windows, target_os = "macos")) {
        true => PathBuf::from(p.to_string_lossy().to_lowercase()),
        false => p.to_owned(),
    };
    let (want, home) = (key(path), home());
    let mut entries = list.split([';', '\n']).map(str::trim);
    if entries.any(|p| !p.is_empty() && key(&expand_home(p, home.as_deref())) == want) {
        return Ok(None);
    }
    let sep = if list.is_empty() || list.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(Some(format!("{list}{sep}{text}")))
}

impl DuSettings {
    /// The scan options the window scans with: these settings, the rest default.
    pub fn scan_options(&self) -> ScanOptions {
        ScanOptions {
            count_hard_links_once: self.count_hard_links_once,
            follow_symlinks: self.follow_symlinks,
            follow_junctions: self.follow_junctions,
            follow_mount_points: self.follow_mount_points,
            exclude_reparse_points: self.exclude_links,
            filters: self.scan_filters().unwrap_or_default(),
            low_priority: self.low_priority,
            ..ScanOptions::default()
        }
    }

    /// The filters the window's scans leave items out with, or what is wrong with them
    /// (the window then refuses to scan).
    pub fn scan_filters(&self) -> Result<du::Filters, String> {
        let min = self.min_size.trim();
        let min_size = if min.is_empty() {
            None
        } else {
            let bad = || tr("settings.disk_usage_page.bad_min_size").replace("{text}", min);
            Some(du::analysis::parse_size(min).ok_or_else(bad)?)
        };
        // shortcut: name patterns are not Unicode-normalized (no normalization crate allowed), upgrade if one is
        let exclude_names: Vec<String> = (self.exclude_names.split([';', ',']))
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(String::from)
            .collect();
        // A pattern is matched against a bare entry name, so one naming a path never matches.
        let path = |n: &&String| n.contains(['/', std::path::MAIN_SEPARATOR]);
        if let Some(n) = exclude_names.iter().find(path) {
            return Err(tr("settings.disk_usage_page.bad_name").replace("{text}", n));
        }
        let home = home();
        let mut exclude_paths = Vec::new();
        for p in self.exclude_paths.split([';', '\n']).map(str::trim) {
            if p.is_empty() {
                continue;
            }
            let path = expand_home(p, home.as_deref());
            if !path.is_absolute() {
                return Err(tr("settings.disk_usage_page.bad_path").replace("{text}", p));
            }
            exclude_paths.push(path);
        }
        let regex = self.exclude_path_regex.trim();
        let days = |d: &str| -> Result<Option<u64>, String> {
            let d = d.trim();
            if d.is_empty() {
                return Ok(None);
            }
            match d.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => Ok(Some((n * 86400.0) as u64)),
                _ => Err(tr("settings.disk_usage_page.bad_days").replace("{text}", d)),
            }
        };
        let (older, newer) = (days(&self.older_than_days)?, days(&self.newer_than_days)?);
        // Older-than cuts from below, newer-than from above: nothing is left between them.
        if let (Some(o), Some(n)) = (older, newer) {
            if o <= n {
                return Err(tr("settings.disk_usage_page.bad_age_range").into());
            }
        }
        let f = du::Filters {
            exclude_paths,
            exclude_names,
            exclude_path_regex: (!regex.is_empty()).then(|| regex.to_owned()),
            min_size,
            exclude_older_than: older,
            exclude_newer_than: newer,
            exclude_hidden: self.exclude_hidden,
            exclude_system: self.exclude_system,
        };
        f.check().map_err(|e| format!("{e:#}"))?;
        Ok(f)
    }

    /// The columns to draw: Name first, each once, in the order chosen.
    pub fn shown_columns(&self) -> Vec<Column> {
        let mut out = vec![Column::Name];
        for c in &self.columns {
            if !out.contains(c) {
                out.push(*c);
            }
        }
        out
    }

    /// Shows or hides `c` (Name cannot be hidden); a shown column keeps its place in
    /// [`Column::ALL`]'s order.
    pub fn toggle_column(&mut self, c: Column) {
        if c == Column::Name {
            return;
        }
        if self.columns.contains(&c) {
            self.columns.retain(|x| *x != c);
        } else {
            self.columns.push(c);
            let rank = |c: &Column| Column::ALL.iter().position(|x| x == c);
            self.columns.sort_by_key(rank);
        }
    }
}

/// What the Export menu saves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    Items,
    FileTypes,
    Largest,
    Report,
}

impl ExportKind {
    pub const ALL: [Self; 4] = [Self::Items, Self::FileTypes, Self::Largest, Self::Report];

    pub fn label(self) -> &'static str {
        match self {
            Self::Items => tr("disk_usage.export_items"),
            Self::FileTypes => tr("disk_usage.export_file_types"),
            Self::Largest => tr("disk_usage.export_largest"),
            Self::Report => tr("disk_usage.export_report"),
        }
    }

    pub fn default_name(self) -> &'static str {
        match self {
            Self::Items => "disk-usage.csv",
            Self::FileTypes => "file-types.csv",
            Self::Largest => "largest-files.csv",
            Self::Report => "disk-usage.html",
        }
    }
}

/// Saves `kind` of `tree` to `path` (atomically): a list as CSV or JSON by the file's
/// extension, the report as HTML.
pub fn export_to(
    tree: &Tree,
    kind: ExportKind,
    path: &Path,
    size_on_disk: bool,
) -> anyhow::Result<()> {
    use du::export::{self, List};
    let options = export::Options {
        size_on_disk,
        ..Default::default()
    };
    let list = match kind {
        ExportKind::Items => List::Tree,
        ExportKind::FileTypes => List::Types,
        ExportKind::Largest => List::Largest,
        ExportKind::Report => {
            let ext = path.extension().and_then(|e| e.to_str());
            let ext = ext.map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("html" | "htm")) {
                anyhow::bail!("{}: a report ends in .html or .htm", path.display());
            }
            return du::report::save(tree, options, path);
        }
    };
    export::save(tree, list, options, path)
}

/// A scan on its worker.
struct Scanning {
    roots: Vec<Root>,
    handle: ScanHandle,
    rx: Receiver<anyhow::Result<Scanned>>,
    /// Refresh selected: the refreshed item's path (the shown tree stays until it is done).
    refresh: Option<PathBuf>,
}

/// A finished scan and the OS's descriptions of its extensions.
struct Scanned {
    tree: Tree,
    descriptions: HashMap<String, String>,
    /// A refresh that compacted the tree: old id → new id (NONE for dropped).
    remap: Option<Vec<NodeId>>,
}

/// Owner and times read for some rows, on a worker.
struct MetaFetch {
    /// The scan these ids belong to.
    generation: u64,
    rx: Receiver<Vec<(NodeId, model::Metadata)>>,
}

/// Rows read per metadata batch.
const META_BATCH: usize = 200;

#[derive(Default)]
pub struct DiskUsage {
    pub open: bool,
    /// The window has the keyboard (the last click was in it, or it was just opened).
    pub keys: bool,
    pub picker: Option<picker::Picker>,
    scan: Option<Scanning>,
    pub model: Option<Model>,
    /// The roots of the shown scan (Rescan).
    roots: Vec<Root>,
    pub error: Option<String>,
    descriptions: HashMap<String, String>,
    /// The file types list, built for `(group_unregistered, physical)`.
    types_key: Option<(bool, bool)>,
    types: Vec<FileType>,
    /// Each extension's row in `types` (its color rank).
    ranks: HashMap<String, usize>,
    /// Bumped per scan shown: metadata read for an older one is dropped.
    generation: u64,
    meta: Option<MetaFetch>,
    /// Rows whose metadata was asked for (this generation).
    meta_asked: HashSet<NodeId>,
    /// Scroll the tree to the cursor next frame.
    pub scroll_tree: bool,
    /// Scroll the file types list to its selected row next frame.
    pub scroll_types: bool,
    /// The window's rect last frame (where a click gives it the keys).
    pub rect: Option<egui::Rect>,
    /// Bring the window to the front next frame.
    pub raise: bool,
    /// The chart in the treemap's place.
    pub chart: chart::Host,
    /// The treemap's colors by size rank (the file types list's swatches follow them).
    pub palette: Vec<[u8; 3]>,
    pub tab: Tab,
    pub tabs: Tabs,
    /// Operations through the library's previews, one at a time.
    pub steps: steps::Steps,
    /// The next step to preview (sent by `AppState::disk_usage_tick`).
    pub next_plan: Option<keel_core::Op>,
    /// Operations confirmed and run by the window itself (no library).
    pub fallback: Option<steps::Fallback>,
    /// The last steps' outcome, shown until dismissed.
    pub note: Option<String>,
    /// An export on its worker: the file's name and its outcome.
    exporting: Option<(String, Receiver<anyhow::Result<()>>)>,
    /// The last export's outcome ("Saved disk-usage.csv"), in the status line.
    pub message: Option<String>,
    /// How the next scan walks: Settings → Disk usage, taken in by [`poll`](Self::poll).
    options: ScanOptions,
    /// What is wrong with Settings → Disk usage's filters: no scan starts while set.
    bad_filters: Option<String>,
}

impl DiskUsage {
    pub fn command(&mut self, cmd: DuCmd, drives: &[crate::sidebar::Drive]) {
        match cmd {
            DuCmd::Open => {
                self.open = true;
                self.keys = true;
                self.raise = true;
                if self.model.is_none() && self.scan.is_none() {
                    self.picker = Some(picker::Picker::new(drives));
                }
            }
            DuCmd::Scan(roots) => self.start(roots),
            // Resolved by `AppState`.
            DuCmd::ScanCurrent | DuCmd::Plans(_) | DuCmd::LeaveOut(_) => {}
        }
    }

    /// Scans `roots` (cancelling a scan still running) and shows the window.
    pub fn start(&mut self, roots: Vec<Root>) {
        self.open = true;
        self.keys = true;
        self.raise = true;
        // A refused start keeps the drive picker, so the choice survives fixing the filter.
        if let Some(e) = &self.bad_filters {
            self.error = Some(e.clone());
            return;
        }
        self.picker = None;
        if roots.is_empty() {
            return;
        }
        if let Some(old) = self.scan.take() {
            old.handle.cancel();
        }
        self.error = None;
        let handle = ScanHandle::new();
        let (tx, rx) = channel();
        let (h, r, o) = (handle.clone(), roots.clone(), self.options.clone());
        crate::worker::spawn("keel-du-scan", move || {
            let result = du::scan(&r, &o, &h).map(|tree| {
                let descriptions = os::descriptions(tree.exts().iter().map(|e| &**e));
                Scanned {
                    tree,
                    descriptions,
                    remap: None,
                }
            });
            let _ = tx.send(result);
        });
        self.scan = Some(Scanning {
            roots,
            handle,
            rx,
            refresh: None,
        });
    }

    /// The item Refresh selected rescans: the cursor (or the first selected row), never
    /// free or unknown space. None while a scan or refresh runs.
    pub fn refresh_target(&self) -> Option<NodeId> {
        if self.scan.is_some() {
            return None;
        }
        let m = self.model.as_ref()?;
        let id = m.cursor.or_else(|| m.selected.first().copied())?;
        let n = m.tree.get(id)?;
        (n.kind != NodeKind::Dead && !n.is_pseudo()).then_some(id)
    }

    /// WinDirStat's Refresh selected: rescans only the selected item on a worker and
    /// splices it into the shown scan (the top item rescans everything).
    pub fn refresh_selected(&mut self) {
        let Some(id) = self.refresh_target() else {
            return;
        };
        let Some(model) = &self.model else { return };
        if id == du::TOP {
            return self.rescan();
        }
        let Some(path) = model.tree.path(id) else {
            return;
        };
        self.error = None;
        let tree = model.tree.clone();
        let handle = ScanHandle::new();
        let (tx, rx) = channel();
        let h = handle.clone();
        crate::worker::spawn("keel-du-refresh", move || {
            // The deep copy happens here, off the UI thread.
            let mut tree = Arc::unwrap_or_clone(tree);
            let result = tree.refresh(id, &h).map(|()| {
                let descriptions = os::descriptions(tree.exts().iter().map(|e| &**e));
                let remap = tree.compact_if_sparse();
                Scanned {
                    tree,
                    descriptions,
                    remap,
                }
            });
            let _ = tx.send(result);
        });
        self.scan = Some(Scanning {
            roots: self.roots.clone(),
            handle,
            rx,
            refresh: Some(path),
        });
    }

    pub fn rescan(&mut self) {
        if !self.roots.is_empty() {
            self.start(self.roots.clone());
        }
    }

    pub fn scanning(&self) -> Option<(&[Root], du::Progress)> {
        (self.scan.as_ref()).map(|s| (&s.roots[..], s.handle.progress()))
    }

    pub fn pause(&self, on: bool) {
        if let Some(s) = &self.scan {
            if on {
                s.handle.pause();
            } else {
                s.handle.resume();
            }
        }
    }

    /// Stops the scan; what it found so far is shown.
    pub fn cancel(&self) {
        if let Some(s) = &self.scan {
            s.handle.resume();
            s.handle.cancel();
        }
    }

    /// Saves `kind` of the shown scan to `path` on a worker (a big scan never blocks the
    /// UI); [`poll`](Self::poll) takes in the outcome. Ignored while an export runs.
    pub fn export(&mut self, kind: ExportKind, path: PathBuf, physical: bool) {
        let Some(model) = &self.model else { return };
        if self.exporting.is_some() {
            return;
        }
        let tree = model.tree.clone();
        let name = (path.file_name()).map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into(),
        );
        let (tx, rx) = channel();
        crate::worker::spawn("keel-du-export", move || {
            let _ = tx.send(export_to(&tree, kind, &path, physical));
        });
        self.message = None;
        self.exporting = Some((name, rx));
    }

    /// An export is running.
    pub fn is_exporting(&self) -> bool {
        self.exporting.is_some()
    }

    /// Takes in the scan options, a finished scan and finished metadata reads. Called
    /// every frame; repaints while a scan runs.
    pub fn poll(&mut self, ctx: &egui::Context, settings: &DuSettings) {
        self.options = settings.scan_options();
        let bad = settings.scan_filters().err();
        // A fixed filter takes its error with it; a scan's error stays.
        if bad.is_none() && self.bad_filters.is_some() && self.error == self.bad_filters {
            self.error = None;
        }
        self.bad_filters = bad;
        if let Some(s) = self.scan.take() {
            match (s.rx.try_recv(), s.refresh) {
                (Err(TryRecvError::Empty), refresh) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    self.scan = Some(Scanning { refresh, ..s });
                }
                (Err(TryRecvError::Disconnected), _) => {
                    self.error = Some(tr("disk_usage.scan_stopped").into());
                }
                (Ok(Ok(scanned)), None) => self.show(scanned, s.roots, settings),
                (Ok(Err(e)), None) => self.error = Some(format!("{e:#}")),
                // A cancelled refresh found only part of the item: the shown scan stays.
                (Ok(_), Some(_)) if s.handle.is_cancelled() => {
                    self.error = Some(tr("disk_usage.refresh_stopped").into());
                }
                (Ok(Ok(scanned)), Some(path)) => self.show_refreshed(scanned, &path, settings),
                (Ok(Err(e)), Some(_)) => {
                    self.error =
                        Some(tr("disk_usage.refresh_failed").replace("{error}", &format!("{e:#}")));
                }
            }
        }
        if let Some(m) = &self.meta {
            match m.rx.try_recv() {
                Ok(batch) => {
                    let current = m.generation == self.generation;
                    self.meta = None;
                    if let Some(model) = self.model.as_mut().filter(|_| current) {
                        model.metadata.extend(batch);
                        if model.sort.0.metadata() {
                            model.rebuild();
                        }
                    }
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => self.meta = None,
            }
        }
        if let Some((name, rx)) = &self.exporting {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!(tr("disk_usage.export_stopped").to_owned()))
                }
            };
            match result {
                Ok(()) => self.message = Some(tr("disk_usage.saved").replace("{name}", name)),
                Err(e) => {
                    self.error =
                        Some(tr("disk_usage.export_failed").replace("{error}", &format!("{e:#}")))
                }
            }
            self.exporting = None;
            ctx.request_repaint();
        }
    }

    fn show(&mut self, scanned: Scanned, roots: Vec<Root>, settings: &DuSettings) {
        let mut model = Model::new(Arc::new(scanned.tree));
        model.physical = settings.physical;
        model.relative = settings.relative;
        model.rebuild();
        if let Some(&(first, _)) = model.rows.first() {
            model.select(first, false, false);
        }
        self.model = Some(model);
        self.descriptions = scanned.descriptions;
        self.roots = roots;
        self.types_key = None;
        self.message = None;
        self.generation += 1;
        self.meta_asked.clear();
    }

    /// Shows a refreshed tree with the old one's open folders and sort, the cursor back on
    /// the refreshed item (or the nearest folder above it that is still there).
    fn show_refreshed(&mut self, scanned: Scanned, path: &Path, settings: &DuSettings) {
        // Refresh keeps ids (removed items turn Dead), so the open folders carry over; a
        // refresh that compacted maps them to their new ids.
        let mut old = (self.model.take()).map(|m| (m.expanded, m.sort));
        if let (Some((expanded, _)), Some(remap)) = (&mut old, &scanned.remap) {
            *expanded = (expanded.iter())
                .filter_map(|&id| remap.get(id as usize).copied())
                .filter(|&id| id != du::NONE)
                .collect();
        }
        self.show(scanned, self.roots.clone(), settings);
        let Some(model) = &mut self.model else { return };
        if let Some((expanded, sort)) = old {
            model.expanded = expanded;
            model.sort = sort;
        }
        match path.ancestors().find_map(|p| model.tree.find(p)) {
            Some(id) => model.reveal(id),
            None => model.rebuild(),
        }
        self.scroll_tree = true;
    }

    /// The file types list (built again when the grouping or the size kind changes).
    pub fn types(&mut self, group: bool) -> &[FileType] {
        let Some(model) = &self.model else {
            return &[];
        };
        let key = (group, model.physical);
        if self.types_key != Some(key) {
            let d = &self.descriptions;
            self.types = model.file_types(group, &|ext: &str| d.get(ext).cloned());
            self.ranks = (self.types.iter().enumerate())
                .flat_map(|(rank, t)| t.extensions.iter().map(move |e| (e.clone(), rank)))
                .collect();
            self.types_key = Some(key);
        }
        &self.types
    }

    /// The file types as last built by [`types`](Self::types).
    pub fn types_cached(&self) -> &[FileType] {
        &self.types
    }

    /// Each extension's color rank, as last built by [`types`](Self::types).
    pub fn ranks(&self) -> &HashMap<String, usize> {
        &self.ranks
    }

    /// Reads the owner and times of `rows` that have not been read (one batch at a time,
    /// on a worker).
    pub fn want_metadata(&mut self, rows: impl Iterator<Item = NodeId>) {
        if self.meta.is_some() {
            return;
        }
        let Some(model) = &self.model else { return };
        let ids: Vec<NodeId> = rows
            .filter(|id| !self.meta_asked.contains(id))
            .take(META_BATCH)
            .collect();
        if ids.is_empty() {
            return;
        }
        self.meta_asked.extend(ids.iter().copied());
        let jobs: Vec<(NodeId, std::path::PathBuf)> = (ids.into_iter())
            .filter_map(|id| Some((id, model.tree.path(id)?)))
            .collect();
        let (tx, rx) = channel();
        crate::worker::spawn("keel-du-meta", move || {
            let batch = (jobs.into_iter())
                .map(|(id, path)| (id, os::metadata(&path)))
                .collect();
            let _ = tx.send(batch);
        });
        self.meta = Some(MetaFetch {
            generation: self.generation,
            rx,
        });
    }
}
