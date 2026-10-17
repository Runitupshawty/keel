//! User settings (`<config dir>/profiles/<profile>/config.toml`, see `profiles`), the
//! Settings window, and the persistence worker that writes settings and the session off the
//! UI thread.

use crate::a11y::Named;
use crate::i18n::tr;
use crate::session::Session;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

/// Writes wait this long after the last change.
pub const SAVE_DEBOUNCE: Duration = Duration::from_secs(1);

const MB: u64 = 1024 * 1024;
/// The UI scale's range (egui allows 0.2 to 5).
pub const MIN_SCALE: f32 = 0.5;
pub const MAX_SCALE: f32 = 3.0;
/// The UI scale slider's suffix (×).
const SCALE_SUFFIX: &str = "\u{d7}";

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Interface language (`i18n`): "en", "es".
    pub language: String,
    pub theme: String,
    /// Task 64: Settings → Appearance → Style. New profiles start in Finder-style; a
    /// config.toml from before the setting keeps Classic.
    #[serde(default = "crate::design::Style::existing")]
    pub style: crate::design::Style,
    /// Task 64: where the accent color comes from.
    pub accent: crate::design::Accent,
    pub icon_theme: String,
    pub show_hidden: bool,
    pub dual: bool,
    pub preview_open: bool,
    pub sidebar_width: f32,
    /// Task 65: the sidebar is shown (Ctrl+Alt+S, the toolbar's sidebar button).
    pub show_sidebar: bool,
    /// Task 65: the Finder style's toolbar (Customize Toolbar).
    pub toolbar: crate::toolbar::Config,
    pub preview_width: f32,
    /// Files larger than this are not previewed (keel-preview's own 64 MB cap still applies).
    pub max_preview_mb: u64,
    pub terminal_shell: String,
    pub terminal_follow_cwd: bool,
    pub terminal_height: f32,
    /// Grid thumbnails for files on remote hosts (each one is a download).
    pub remote_thumbnails: bool,
    /// Local copies and moves that touch the same drive run one after another.
    pub one_transfer_per_drive: bool,
    /// Task 46: Calculate sizes starts on its own in local folders outside the library.
    pub folder_sizes_local: bool,
    /// A large preview after the pointer rests on a file for `hover_preview_ms`.
    pub hover_preview: bool,
    pub hover_preview_ms: u64,
    /// `[[remotes]]`: SFTP hosts. Passwords and passphrases live in the OS keychain only.
    pub remotes: Vec<keel_vfs::RemoteHost>,
    /// `[[clouds]]`: cloud accounts, non-secret fields only. Tokens and keys live in the OS
    /// keychain only.
    pub clouds: Vec<keel_vfs::CloudAccount>,
    // --- Task 24 ---
    /// Global hotkey that brings Keel forward ("" = none), e.g. "Ctrl+Shift+Alt+K" (not
    /// Ctrl+Alt alone: AltGr on many layouts; see `hotkey`).
    pub hotkey: String,
    pub quick_hotkey: String,
    pub searches_in_windows: bool,
    pub run_in_background: bool,
    pub always_on_top: bool,
    pub omissions: crate::omissions::Omissions,
    /// A second `keel` hands its folder / search to the running one and exits.
    pub single_instance: bool,
    // --- Task 23 ---
    /// Columns view: width of each column (0 or missing = default).
    pub column_widths: Vec<f32>,
    /// No transitions (panels, pane split, highlight, toasts).
    pub reduce_motion: bool,
    /// UI scale (egui's zoom factor): Ctrl+= / Ctrl+- / Ctrl+0 and the Settings slider.
    pub ui_scale: f32,
    // --- Task 29 ---
    /// `[library]`: the library layer (on by default).
    pub library: crate::library::LibrarySettings,
    // --- Task 36 ---
    /// `[devices]`: pairing, shares and Spacedrop (off by default; needs the library).
    pub devices: crate::devices::DeviceSettings,
    // --- Task 32 ---
    /// Media view tile size.
    pub media_tile: crate::media::TileSize,
    /// Media view: date headers.
    pub media_dates: bool,
    /// Task 66: `[list]`: the list view's columns, relative dates and Group by.
    pub list: crate::list_view::ListOptions,
    /// `[archive]`: Compress dialog defaults.
    pub archive: ArchiveSettings,
    /// `[open_with.recent]`: apps used with "Open with…", per extension.
    pub open_with: OpenWith,
    /// `[updates]`: the opt-in update check (`update`).
    pub updates: crate::update::UpdateSettings,
    /// Offer a new crash report at start (`crash`; off after "Don't ask again").
    pub crash_prompt: bool,
    /// Ctrl+P lists folders, files or both (Tab in the popup switches).
    pub jump_filter: crate::jump::JumpFilter,
    // --- Phase 16 Task 76 ---
    /// `[keymap]`: the keys that differ from the defaults, command id → keys (`keymap`).
    pub keymap: crate::keymap::Keymap,
    /// Global hotkey that starts a new Keel window ("" = none).
    pub hotkey_new_window: String,
    /// Global hotkey that shows Keel, or minimizes it when it is in front ("" = none).
    pub hotkey_toggle_window: String,
    /// `[search]`: search tab toggles' defaults and search options (Task 76).
    pub search: crate::search_tab::SearchSettings,
    /// Copy path puts each path in double quotes.
    pub quote_copied_paths: bool,
    /// `[sidebar]`: Favorites in their order and hidden sections (Phase 14).
    pub sidebar: crate::sidebar_prefs::SidebarSettings,
    /// `[finder]`: Quick Look on Space, the path bar, spring-loaded folders (Phase 14).
    pub finder: crate::finder::FinderSettings,
    // --- Task 76 ---
    /// `[[bookmarks]]`: bookmarks of System-backend searches kept in this profile (library
    /// bookmarks are the library's saved views).
    pub bookmarks: Vec<keel_core::View>,
    /// `[[filters]]`: the profile's own search filters.
    pub filters: Vec<crate::search_filters::CustomFilter>,
    /// `[search_history]`: saving, size and order of the search history.
    pub search_history: crate::search_history::HistorySettings,
    /// `[search_index]`: Settings → Search index, the folders and volumes Keel's own index
    /// walks and its Exclude rules.
    pub search_index: keel_search::IndexSettings,
    /// Keel's own index: leave out files in folders this user cannot open (Windows).
    pub index_hide_unlistable: bool,
    /// `[[cleanups]]`: user-defined cleanups (Task 85), in the context menu and palette.
    pub cleanups: Vec<crate::cleanups::UserCleanup>,
    /// `[disk_usage]`: the Disk Usage window's layout, columns and options.
    pub disk_usage: crate::disk_usage::DuSettings,
    /// Task 66: `[views]`: Icon view options and per-folder view memory.
    pub views: crate::view_prefs::ViewPrefs,
}

/// Open with: most recently used apps per lowercase extension ("" = no extension), newest
/// first. An app is an executable path, an `.app` path or a desktop id.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct OpenWith {
    pub recent: std::collections::BTreeMap<String, Vec<String>>,
}

impl OpenWith {
    /// Apps kept per extension.
    pub const LIMIT: usize = 8;

    /// Puts `app` first for `ext`, dropping an earlier copy and the oldest beyond `LIMIT`.
    pub fn remember(&mut self, ext: &str, app: &str) {
        let list = self.recent.entry(ext.to_lowercase()).or_default();
        list.retain(|a| a != app);
        list.insert(0, app.to_owned());
        list.truncate(Self::LIMIT);
    }

    pub fn recent(&self, ext: &str) -> &[String] {
        self.recent
            .get(&ext.to_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

/// Formats the Compress dialog can write (and Add to can extend).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveFormat {
    #[default]
    #[serde(rename = "zip")]
    Zip,
    #[serde(rename = "7z")]
    SevenZ,
    #[serde(rename = "tar")]
    Tar,
    #[serde(rename = "tar.gz")]
    TarGz,
}

impl ArchiveFormat {
    pub const ALL: [ArchiveFormat; 4] = [Self::Zip, Self::SevenZ, Self::Tar, Self::TarGz];

    pub fn ext(self) -> &'static str {
        match self {
            Self::Zip => ".zip",
            Self::SevenZ => ".7z",
            Self::Tar => ".tar",
            Self::TarGz => ".tar.gz",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "Zip",
            Self::SevenZ => "7z",
            Self::Tar => "Tar",
            Self::TarGz => "Tar.gz",
        }
    }

    /// The format a file name ends in (`.jar` is a zip, `.tgz` a tar.gz); None for
    /// anything `add_to_archive` cannot write (rar, bz2, ...).
    pub fn of_name(name: &str) -> Option<Self> {
        let n = name.to_ascii_lowercase();
        if n.ends_with(".zip") || n.ends_with(".jar") {
            Some(Self::Zip)
        } else if n.ends_with(".7z") {
            Some(Self::SevenZ)
        } else if n.ends_with(".tar.gz") || n.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if n.ends_with(".tar") {
            Some(Self::Tar)
        } else {
            None
        }
    }

    /// `name` with this format's extension: an extension of `from` is swapped, a name
    /// without one gets this one appended.
    pub fn apply(self, name: &str, from: Self) -> String {
        let name = name.trim();
        let stem = match name.len().checked_sub(from.ext().len()) {
            Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(from.ext()) => {
                &name[..i]
            }
            _ => name,
        };
        format!("{stem}{}", self.ext())
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ArchiveSettings {
    pub default_format: ArchiveFormat,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: "en".into(),
            theme: "dark".into(),
            style: crate::design::Style::Finder,
            accent: crate::design::Accent::Auto,
            icon_theme: "default".into(),
            show_hidden: false,
            dual: true,
            preview_open: false,
            sidebar_width: 210.0,
            show_sidebar: true,
            toolbar: Default::default(),
            preview_width: 380.0,
            max_preview_mb: keel_preview::MAX_PREVIEW_BYTES / MB,
            terminal_shell: String::new(),
            terminal_follow_cwd: true,
            terminal_height: 220.0,
            remote_thumbnails: false,
            one_transfer_per_drive: false,
            folder_sizes_local: false,
            hover_preview: true,
            hover_preview_ms: 500,
            remotes: Vec::new(),
            clouds: Vec::new(),
            hotkey: "Ctrl+Shift+Alt+K".into(),
            single_instance: true,
            quick_hotkey: String::new(),
            searches_in_windows: false,
            run_in_background: false,
            always_on_top: false,
            omissions: Default::default(),
            column_widths: Vec::new(),
            reduce_motion: false,
            ui_scale: 1.0,
            media_tile: Default::default(),
            media_dates: false,
            list: Default::default(),
            library: Default::default(),
            devices: Default::default(),
            archive: Default::default(),
            open_with: Default::default(),
            updates: Default::default(),
            crash_prompt: true,
            jump_filter: Default::default(),
            keymap: Default::default(),
            hotkey_new_window: String::new(),
            hotkey_toggle_window: String::new(),
            search: Default::default(),
            quote_copied_paths: false,
            sidebar: Default::default(),
            finder: Default::default(),
            bookmarks: Vec::new(),
            filters: Vec::new(),
            search_history: Default::default(),
            search_index: Default::default(),
            index_hide_unlistable: true,
            cleanups: Vec::new(),
            disk_usage: Default::default(),
            views: Default::default(),
        }
    }
}

/// Tests that set `KEEL_CONFIG_DIR` or switch the profile hold this.
#[cfg(test)]
pub static TEST_ENV: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Puts environment variables back as they were when dropped (also when a test panics), so
/// a test that sets them never leaves a later one on the real folders.
#[cfg(test)]
pub struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

#[cfg(test)]
impl EnvRestore {
    pub fn save(vars: &[&'static str]) -> Self {
        Self(vars.iter().map(|v| (*v, std::env::var_os(v))).collect())
    }
}

#[cfg(test)]
impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (var, was) in &self.0 {
            match was {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
    }
}

/// `KEEL_CONFIG_DIR`, else `%APPDATA%\Keel`, `~/Library/Application Support/Keel`,
/// `~/.config/keel` (spec 2.9).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KEEL_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(dir.into());
    }
    #[cfg(test)]
    return Some(test_dir());
    #[allow(unreachable_code)]
    let base = directories::BaseDirs::new()?;
    Some(base.config_dir().join(app_dir()))
}

/// Where session.json lives: `KEEL_CONFIG_DIR` too when set (one folder for a
/// portable or test setup), else `%LOCALAPPDATA%\Keel`, `~/Library/Caches/Keel`,
/// `~/.cache/keel` (spec 2.9). eframe keeps its own window state: see [`window_state`].
pub fn cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("KEEL_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(dir.into());
    }
    #[cfg(test)]
    return Some(test_dir());
    #[allow(unreachable_code)]
    let base = directories::BaseDirs::new()?;
    Some(base.cache_dir().join(app_dir()))
}

/// Tests never touch the user's real folders: without `KEEL_CONFIG_DIR` (or
/// `KEEL_DATA_DIR`) they use one temp folder per test process.
#[cfg(test)]
pub fn test_dir() -> PathBuf {
    std::env::temp_dir().join(format!("keel-test-{}", std::process::id()))
}

/// keel-core's data folder (`KEEL_DATA_DIR`, else the platform's).
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if std::env::var_os("KEEL_DATA_DIR").is_none_or(|d| d.is_empty()) {
        return Some(test_dir().join("data"));
    }
    keel_core::data_dir()
}

/// Where eframe keeps the window state (`app.ron`): `<KEEL_CONFIG_DIR>/app.ron` when that
/// is set (tests, harnesses, portable runs never touch the user's), else None: eframe's
/// own storage folder.
pub fn window_state() -> Option<PathBuf> {
    let dir = std::env::var_os("KEEL_CONFIG_DIR").filter(|d| !d.is_empty())?;
    Some(PathBuf::from(dir).join("app.ron"))
}

fn app_dir() -> &'static str {
    if cfg!(target_os = "linux") {
        "keel"
    } else {
        "Keel"
    }
}

impl Settings {
    /// The current profile's config.toml.
    pub fn path() -> PathBuf {
        crate::profiles::config_path(&crate::profiles::current())
    }

    /// Defaults when the file is missing or broken. A broken file is renamed to
    /// `config.toml.bad` first (so saving defaults cannot destroy it) and reported in the
    /// returned notice, for a toast. A bad `[[clouds]]` / `[[remotes]]` entry only drops
    /// that entry (`parse_lenient`); the file is copied to `config.toml.bad` first, as the
    /// next save leaves the entry out.
    pub fn load() -> (Settings, Option<String>) {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> (Settings, Option<String>) {
        let (mut s, notice) = Self::read_from(path);
        // No library named: `main`, or the one library the profile had before (an earlier
        // default name); saved from now on.
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if library_name(&text).is_none() {
            if let Some(data) = data_dir() {
                s.library.name = keel_api::config::default_library(&data);
            }
        }
        (s, notice)
    }

    fn read_from(path: &Path) -> (Settings, Option<String>) {
        match read_config(path, parse_lenient) {
            Ok(None) => (Settings::default(), None),
            Ok(Some((s, dropped))) if dropped.is_empty() => (s, None),
            Ok(Some((s, dropped))) => {
                let mut bad = path.as_os_str().to_owned();
                bad.push(".bad");
                let kept = match std::fs::copy(path, &bad) {
                    Ok(_) => "the original is kept as config.toml.bad".to_owned(),
                    Err(e) => format!("could not keep a copy: {e}"),
                };
                let notice = format!(
                    "config.toml: skipped invalid {} ({kept})",
                    dropped.join(", ")
                );
                (s, Some(notice))
            }
            Err(notice) => (Settings::default(), Some(notice)),
        }
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        write_atomic(path, toml::to_string_pretty(self)?.as_bytes())
    }

    pub fn max_preview_bytes(&self) -> u64 {
        self.max_preview_mb
            .clamp(1, keel_preview::MAX_PREVIEW_BYTES / MB)
            * MB
    }
}

/// `[library] name` as config.toml has it (not empty).
fn library_name(text: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let name = table.get("library")?.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Parses config.toml with each `[[clouds]]`, `[[remotes]]`, `[[bookmarks]]`, `[[filters]]` and
/// `[[cleanups]]` entry on its own: an invalid one is left out and named in the returned list
/// instead of failing the whole file.
pub fn parse_lenient(text: &str) -> Result<(Settings, Vec<String>), String> {
    let mut table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut dropped = Vec::new();
    let clouds = entries(&mut table, "clouds", &mut dropped);
    let remotes = entries(&mut table, "remotes", &mut dropped);
    let bookmarks = entries(&mut table, "bookmarks", &mut dropped);
    let filters = entries(&mut table, "filters", &mut dropped);
    let cleanups = entries(&mut table, "cleanups", &mut dropped);
    // Spaces that do not parse are named (and the file backed up), never lost silently.
    let sidebar = table.get_mut("sidebar").and_then(|v| v.as_table_mut());
    let spaces = sidebar.and_then(|t| t.remove("spaces"));
    let spaces = take_entries(spaces, "sidebar.spaces", &mut dropped);
    let mut s: Settings = toml::Value::Table(table)
        .try_into()
        .map_err(|e: toml::de::Error| e.to_string())?;
    s.clouds = clouds;
    s.remotes = remotes;
    s.bookmarks = bookmarks;
    s.filters = filters;
    s.cleanups = cleanups;
    s.sidebar.spaces = spaces;
    s.sidebar.normalize();
    s.devices.migrate();
    s.devices.normalize();
    // A hand-edited keymap: unknown commands and bad keys are left out, and an essential
    // command (the palette, Esc) never ends up without a key.
    dropped.extend(
        s.keymap
            .sanitize()
            .into_iter()
            .map(|n| format!("[keymap] {n}")),
    );
    Ok((s, dropped))
}

/// The valid entries of the array `key`; the others are named in `dropped`.
fn entries<T: serde::de::DeserializeOwned>(
    table: &mut toml::Table,
    key: &str,
    dropped: &mut Vec<String>,
) -> Vec<T> {
    take_entries(table.remove(key), key, dropped)
}

/// The valid entries of `value` (the array `[[key]]`, removed from its table); the others
/// are named in `dropped` by their label or name.
fn take_entries<T: serde::de::DeserializeOwned>(
    value: Option<toml::Value>,
    key: &str,
    dropped: &mut Vec<String>,
) -> Vec<T> {
    let items = match value {
        None => return Vec::new(),
        Some(toml::Value::Array(items)) => items,
        Some(_) => {
            dropped.push(format!("[[{key}]]"));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (n, item) in items.into_iter().enumerate() {
        let label = (item.get("label").or_else(|| item.get("name")))
            .and_then(|l| l.as_str())
            .filter(|l| !l.is_empty())
            .map(str::to_owned);
        match item.try_into() {
            Ok(v) => out.push(v),
            Err(e) => {
                tracing::warn!("config.toml [[{key}]] #{}: {e}", n + 1);
                dropped.push(match label {
                    Some(label) => format!("[[{key}]] \"{label}\""),
                    None => format!("[[{key}]] #{}", n + 1),
                });
            }
        }
    }
    out
}

/// Reads and parses a config file (a leading UTF-8 BOM is ignored). `Ok(None)` when there
/// is no file. A file that cannot be read or parsed is renamed to `<name>.bad` and the
/// error is a notice for the user.
pub fn read_config<T>(
    path: &Path,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let why = match std::fs::read_to_string(path) {
        Ok(text) => match parse(text.strip_prefix('\u{feff}').unwrap_or(&text)) {
            Ok(value) => return Ok(Some(value)),
            Err(e) => e,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => e.to_string(),
    };
    tracing::warn!("{}: {why}", path.display());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut bad = path.as_os_str().to_owned();
    bad.push(".bad");
    Err(match std::fs::rename(path, &bad) {
        Ok(()) => format!("{name} could not be read; kept as {name}.bad, using defaults"),
        Err(e) => format!("{name} could not be read ({why}); using defaults: {e}"),
    })
}

/// Writes a per-process temp file next to `path`, flushes it to disk, then renames it over
/// the target, so a crash or power loss mid-write never leaves a truncated file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// What to write, and where: the path is taken when the change is queued, so a profile
/// switch can never send one profile's settings into another's folder.
enum Save {
    Settings(Box<Settings>, PathBuf),
    Session(Session, PathBuf),
}

/// The persistence worker: keeps the newest settings and session and writes them
/// `SAVE_DEBOUNCE` after the last change, and once more when the app exits.
pub struct Persist {
    tx: Option<Sender<Save>>,
    /// The first failed write of the run, for a toast: what (a `persist` key) and why.
    errors: Receiver<(&'static str, String)>,
    thread: Option<JoinHandle<()>>,
    last_settings: Settings,
    last_session: Option<Session>,
}

impl Persist {
    /// `settings` and `session` are what is on disk already (nothing to write yet).
    pub fn new(settings: Settings, session: Option<Session>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<Save>();
        let (err_tx, errors) = crossbeam_channel::bounded::<(&str, String)>(1);
        let thread = std::thread::Builder::new()
            .name("keel-persist".into())
            .spawn(move || {
                let mut settings = None::<(Settings, PathBuf)>;
                let mut session = None::<(Session, PathBuf)>;
                let mut reported = false;
                let mut flush =
                    |settings: &mut Option<(Settings, PathBuf)>,
                     session: &mut Option<(Session, PathBuf)>| {
                        let failed = [
                            (
                                "persist.settings",
                                settings.take().map(|(s, p)| s.save_to(&p)),
                            ),
                            (
                                "persist.open_tabs",
                                session.take().map(|(s, p)| s.save_to(&p)),
                            ),
                        ];
                        for (what, result) in failed {
                            if let Some(Err(e)) = result {
                                tracing::error!("save {what}: {e:#}");
                                if !std::mem::replace(&mut reported, true) {
                                    let _ = err_tx.try_send((what, format!("{e:#}")));
                                }
                            }
                        }
                    };
                loop {
                    let msg = if settings.is_some() || session.is_some() {
                        rx.recv_timeout(SAVE_DEBOUNCE)
                    } else {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    };
                    // A change for another file (a profile switch) writes the pending one now.
                    match msg {
                        Ok(Save::Settings(s, p)) => {
                            if settings.as_ref().is_some_and(|(_, old)| *old != p) {
                                flush(&mut settings, &mut None);
                            }
                            settings = Some((*s, p));
                        }
                        Ok(Save::Session(s, p)) => {
                            if session.as_ref().is_some_and(|(_, old)| *old != p) {
                                flush(&mut None, &mut session);
                            }
                            session = Some((s, p));
                        }
                        Err(why) => {
                            flush(&mut settings, &mut session);
                            if why == RecvTimeoutError::Disconnected {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|e| tracing::error!("spawn keel-persist: {e}"))
            .ok();
        Self {
            tx: Some(tx),
            errors,
            thread,
            last_settings: settings,
            last_session: session,
        }
    }

    /// Queues whatever changed since the last call (cheap: a few fields and paths).
    /// `session` None leaves the saved session alone (after a crash reset).
    pub fn update(&mut self, settings: &Settings, session: Option<Session>) {
        let Some(tx) = &self.tx else { return };
        if *settings != self.last_settings {
            self.last_settings = settings.clone();
            let _ = tx.send(Save::Settings(Box::new(settings.clone()), Settings::path()));
        }
        if let Some(session) = session.filter(|s| self.last_session.as_ref() != Some(s)) {
            if let Some(path) = Session::path() {
                let _ = tx.send(Save::Session(session.clone(), path));
            }
            self.last_session = Some(session);
        }
    }

    /// A failed write, once per run, in the window's language (the worker's is English).
    pub fn error(&self) -> Option<String> {
        let (what, e) = self.errors.try_recv().ok()?;
        Some(save_failed(what, &e))
    }

    /// On exit: queue the final state, then wait for the worker to write it.
    pub fn finish(&mut self, settings: &Settings, session: Option<Session>) {
        self.update(settings, session);
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// "Could not save <what>: <error>"; `what` is a `persist` key.
fn save_failed(what: &str, error: &str) -> String {
    (tr("persist.failed").replace("{what}", tr(what))).replace("{error}", error)
}

/// "Saved to <config.toml>".
fn saved_to() -> String {
    tr("settings.saved_to").replace("{path}", &Settings::path().display().to_string())
}

/// Pages of the Settings window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Appearance,
    Remotes,
    Cloud,
    Profiles,
    Icons,
    Library,
    Devices,
    Keyboard,
    /// Task 76: search history, filters and bookmarks.
    Search,
    /// Phase 15: the folders and volumes Keel's own index walks, and its Exclude rules.
    SearchIndex,
    /// Task 86: the Disk Usage window's options.
    DiskUsage,
    Cleanups,
}

/// Settings → Appearance (Task 64): the style and the accent color. The look follows
/// the settings on the next frame (`design::sync`).
fn appearance_page(ui: &mut egui::Ui, s: &mut Settings) {
    use crate::design::{Accent, Style};
    egui::Grid::new("settings-appearance")
        .num_columns(2)
        .spacing([crate::design::space::XL, crate::design::space::M])
        .show(ui, |ui| {
            ui.label(tr("settings.appearance_page.style"));
            ui.horizontal(|ui| {
                for style in Style::ALL {
                    ui.radio_value(&mut s.style, style, style.label());
                }
            });
            ui.end_row();
            ui.label("");
            ui.weak(match s.style {
                Style::Finder => tr("settings.appearance_page.finder_desc"),
                Style::Classic => tr("settings.appearance_page.classic_desc"),
            });
            ui.end_row();
            let label = ui.label(tr("settings.appearance_page.accent_color"));
            ui.horizontal(|ui| {
                let combo = egui::ComboBox::from_id_salt("settings-accent")
                    .selected_text(s.accent.label())
                    .show_ui(ui, |ui| {
                        let custom = match s.accent {
                            Accent::Custom(c) => c,
                            _ => crate::design::BLUE,
                        };
                        for accent in [
                            Accent::Auto,
                            Accent::System,
                            Accent::Theme,
                            Accent::Custom(custom),
                        ] {
                            let on = std::mem::discriminant(&s.accent)
                                == std::mem::discriminant(&accent);
                            if ui.selectable_label(on, accent.label()).clicked() && !on {
                                s.accent = accent;
                            }
                        }
                    });
                let _ = combo.response.labelled_by(label.id);
                if let Accent::Custom(c) = &mut s.accent {
                    let _ = egui::color_picker::color_edit_button_srgb(ui, c)
                        .named(tr("settings.appearance_page.custom_accent"));
                }
            });
            ui.end_row();
            ui.label("");
            ui.weak(match s.accent {
                Accent::Auto => tr("settings.appearance_page.auto_desc"),
                Accent::System => tr("settings.appearance_page.system_desc"),
                Accent::Theme => tr("settings.appearance_page.theme_desc"),
                Accent::Custom(_) => tr("settings.appearance_page.custom_desc"),
            });
            ui.end_row();
            // Task 65: the Finder style's toolbar.
            ui.label(tr("settings.appearance_page.toolbar"));
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut s.toolbar.labels,
                    false,
                    tr("settings.appearance_page.icon_only"),
                );
                ui.radio_value(
                    &mut s.toolbar.labels,
                    true,
                    tr("settings.appearance_page.icon_and_text"),
                );
                if ui
                    .button(tr("settings.appearance_page.customize_toolbar"))
                    .clicked()
                {
                    crate::toolbar::open_customize(ui.ctx());
                }
            });
            ui.end_row();
            ui.label("");
            ui.weak(if cfg!(target_os = "macos") {
                tr("settings.appearance_page.toolbar_macos")
            } else if cfg!(windows) {
                tr("settings.appearance_page.toolbar_windows")
            } else {
                tr("settings.appearance_page.toolbar_other")
            });
            ui.end_row();
        });
}

/// The Settings window (Ctrl+,): General, Appearance, Remotes, Cloud, Profiles, Icons,
/// Library, Devices and Keyboard pages.
/// Returns true when the theme was changed.
#[allow(clippy::too_many_arguments)]
pub fn window(
    ctx: &egui::Context,
    open: &mut bool,
    s: &mut Settings,
    remotes: &mut crate::remotes::Remotes,
    clouds: &mut crate::clouds::Clouds,
    profiles: &mut crate::profiles::Profiles,
    icons: &mut crate::icon_theme::IconThemes,
    tx: &Sender<crate::state::Msg>,
    searcher: Option<&str>, // Task 24: the active search backend's name
    library: &mut crate::library::LibraryUi, // Task 29
    devices: &crate::devices::Devices, // Task 36
    themes: &[(String, String)], // Task 47: (name, label)
    color_themes: &mut crate::color_theme::ColorThemes,
    keyboard: &mut crate::keymap::KeymapUi, // Phase 16 Task 76
    find: &mut Vec<crate::bookmarks::FindCmd>, // Task 76
    search: &mut crate::search_settings::SearchPage,
) -> bool {
    let mut theme_changed = false;
    // Recording a key: the press is the new key, and Esc only stops the recording.
    if remotes.page != Page::Keyboard {
        keyboard.recording = None;
    }
    let recording = keyboard.recording.is_some();
    keyboard.capture(ctx, &mut s.keymap);
    if !recording {
        crate::a11y::esc_closes(ctx, "Settings", open);
    }
    // The id stays "Settings" in every language (window position, `esc_closes`).
    egui::Window::new(tr("settings.title"))
        .id(egui::Id::new("Settings"))
        .open(open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                for (page, key) in [
                    (Page::General, "settings.general"),
                    (Page::Appearance, "settings.appearance"),
                    (Page::Remotes, "settings.remotes"),
                    (Page::Cloud, "settings.cloud"),
                    (Page::Profiles, "settings.profiles"),
                    (Page::Icons, "settings.icons"),
                    (Page::Library, "settings.library"),
                    (Page::Devices, "settings.devices"),
                    (Page::Keyboard, "settings.keyboard"),
                    (Page::SearchIndex, "settings.search_index"),
                    (Page::DiskUsage, "settings.disk_usage"),
                    (Page::Search, "settings.search"),
                    (Page::Cleanups, "settings.cleanups"),
                ] {
                    ui.selectable_value(&mut remotes.page, page, tr(key));
                }
            });
            ui.separator();
            if remotes.page != Page::General {
                match remotes.page {
                    Page::Remotes => remotes.settings_page(ui, s, tx),
                    Page::Profiles => profiles.settings_page(ui, s),
                    Page::Icons => icons.settings_page(ui, s),
                    Page::Library => crate::library_ui::settings_page(ui, s, library),
                    Page::Devices => crate::devices::settings_page(ui, s, devices),
                    Page::Keyboard => keyboard.page(ui, &mut s.keymap),
                    Page::Appearance => appearance_page(ui, s),
                    Page::Search => crate::bookmarks::settings_page(ui, s, find),
                    Page::SearchIndex => crate::search_settings::settings_page(ui, s, search),
                    Page::DiskUsage => crate::disk_usage::settings_page(ui, &mut s.disk_usage),
                    Page::Cleanups => crate::cleanups::settings_page(ui, &mut s.cleanups),
                    _ => clouds.settings_page(ui, s, tx),
                }
                ui.add_space(4.0);
                ui.weak(saved_to());
                return;
            }
            egui::Grid::new("settings-grid")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    ui.label(tr("settings.theme"));
                    let shown = (themes.iter().find(|(n, _)| *n == s.theme))
                        .map_or(s.theme.as_str(), |(_, label)| label.as_str());
                    let combo = egui::ComboBox::from_id_salt("settings-theme")
                        .selected_text(shown)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for (name, label) in themes {
                                if ui.selectable_label(s.theme == *name, label).clicked()
                                    && s.theme != *name
                                {
                                    s.theme = name.clone();
                                    theme_changed = true;
                                }
                            }
                        });
                    let _ = combo.response.named(tr("settings.theme"));
                    ui.end_row();
                    ui.label(tr("settings.language"));
                    let shown = (crate::i18n::languages().find(|(code, _)| *code == s.language))
                        .map_or(s.language.as_str(), |(_, name)| name);
                    let _ = egui::ComboBox::from_id_salt("settings-language")
                        .selected_text(shown)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for (code, name) in crate::i18n::languages() {
                                ui.selectable_value(&mut s.language, code.to_owned(), name);
                            }
                        })
                        .response
                        .named(tr("settings.language"));
                    ui.end_row();
                    color_themes.settings_rows(ui, &s.theme);
                    ui.end_row();
                    ui.label(tr("settings.hidden_files"));
                    ui.checkbox(&mut s.show_hidden, tr("settings.show"));
                    ui.end_row();
                    ui.label(tr("settings.layout"));
                    ui.checkbox(&mut s.dual, tr("settings.dual_pane"));
                    ui.end_row();
                    ui.label("");
                    ui.checkbox(&mut s.preview_open, tr("settings.preview_panel"));
                    ui.end_row();
                    // Phase 14 Task 67.
                    ui.label("");
                    ui.checkbox(&mut s.finder.path_bar, tr("settings.path_bar"));
                    ui.end_row();
                    ui.label(tr("settings.space"));
                    ui.checkbox(
                        &mut s.finder.space_quick_look,
                        tr("settings.space_quick_look"),
                    )
                    .on_hover_text(tr("settings.space_quick_look_tip"));
                    ui.end_row();
                    ui.label(tr("settings.dragging"));
                    ui.checkbox(&mut s.finder.spring_loaded, tr("settings.spring_loaded"))
                        .on_hover_text(tr("settings.spring_loaded_tip"));
                    ui.end_row();
                    // --- Task 23 ---
                    ui.label(tr("settings.motion"));
                    ui.checkbox(&mut s.reduce_motion, tr("settings.reduce_motion"));
                    ui.end_row();
                    let label = ui.label(tr("settings.ui_scale"));
                    let scale = ui.add(
                        egui::Slider::new(&mut s.ui_scale, MIN_SCALE..=MAX_SCALE)
                            .step_by(0.1)
                            .fixed_decimals(1)
                            .suffix(SCALE_SUFFIX),
                    );
                    let _ = scale
                        .labelled_by(label.id)
                        .on_hover_text(tr("settings.scale_hint"));
                    ui.end_row();
                    let label = ui.label(tr("settings.max_preview"));
                    let slider = ui.add(
                        egui::Slider::new(
                            &mut s.max_preview_mb,
                            1..=keel_preview::MAX_PREVIEW_BYTES / MB,
                        )
                        .suffix(" MB"),
                    );
                    let _ = slider.labelled_by(label.id);
                    ui.end_row();
                    ui.label(tr("settings.hover_preview"));
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut s.hover_preview, tr("settings.hover_preview_on"))
                            .on_hover_text(tr("settings.hover_preview_tip"));
                        let delay = ui.add_enabled(
                            s.hover_preview,
                            egui::Slider::new(&mut s.hover_preview_ms, 200..=2000)
                                .step_by(100.0)
                                .suffix(" ms"),
                        );
                        let _ = delay.named(tr("settings.hover_preview_delay"));
                    });
                    ui.end_row();
                    ui.label(tr("settings.transfers"));
                    ui.checkbox(&mut s.one_transfer_per_drive, tr("settings.one_per_drive"))
                        .on_hover_text(tr("settings.one_per_drive_tip"));
                    ui.end_row();
                    ui.label(tr("settings.folder_sizes"));
                    ui.checkbox(&mut s.folder_sizes_local, tr("settings.in_local_folders"))
                        .on_hover_text(tr("settings.in_local_folders_tip"));
                    ui.end_row();
                    // --- Task 24 ---
                    for kind in crate::hotkey::Kind::ALL {
                        let label = ui.label(kind.label());
                        let text = match kind {
                            crate::hotkey::Kind::Show => &mut s.hotkey,
                            crate::hotkey::Kind::NewWindow => &mut s.hotkey_new_window,
                            crate::hotkey::Kind::Toggle => &mut s.hotkey_toggle_window,
                            crate::hotkey::Kind::Quick => &mut s.quick_hotkey,
                        };
                        let _ = crate::hotkey::field(ui, kind, text).labelled_by(label.id);
                        ui.end_row();
                    }
                    ui.label(tr("settings.search_windows"));
                    ui.checkbox(
                        &mut s.searches_in_windows,
                        tr("settings.searches_in_windows"),
                    );
                    ui.end_row();
                    ui.label(tr("settings.window_level"));
                    ui.checkbox(&mut s.always_on_top, tr("settings.always_on_top"));
                    ui.end_row();
                    if cfg!(windows) {
                        ui.label(tr("settings.tray"));
                        ui.checkbox(&mut s.run_in_background, tr("settings.run_in_background"));
                        ui.end_row();
                    }
                    ui.label(tr("settings.omissions"));
                    if ui.button(tr("settings.manage_omissions")).clicked() {
                        s.omissions.manage = true;
                    }
                    ui.end_row();
                    ui.label(tr("settings.instances"));
                    ui.checkbox(&mut s.single_instance, tr("settings.reuse_window"))
                        .on_hover_text(tr("settings.reuse_window_tip"));
                    ui.end_row();
                    ui.label(tr("settings.updates"));
                    ui.checkbox(&mut s.updates.check, tr("settings.check_updates"))
                        .on_hover_text(tr("settings.check_updates_tip"));
                    ui.end_row();
                    ui.label(tr("settings.crash_reports"));
                    ui.checkbox(&mut s.crash_prompt, tr("settings.offer_at_start"))
                        .on_hover_text(tr("settings.offer_at_start_tip"));
                    ui.end_row();
                    // --- Task 76 ---
                    crate::search_tab::settings_rows(ui, &mut s.search, &mut s.quote_copied_paths);
                    if cfg!(windows) {
                        // --- Task 85 ---
                        ui.label(tr("settings.explorer_menu"));
                        crate::explorer_menu::setting(ui);
                        ui.end_row();
                        ui.label(tr("settings.search_index"));
                        crate::index_ui::full_index_button(ui, searcher, tx);
                        ui.end_row();
                        ui.label(tr("settings.index_service"));
                        crate::index_ui::service_row(ui, tx);
                        ui.end_row();
                        ui.label(tr("settings.index_privacy"));
                        let hide = ui
                            .checkbox(&mut s.index_hide_unlistable, tr("settings.hide_unlistable"))
                            .on_hover_text(tr("settings.hide_unlistable_tip"));
                        if hide.changed() {
                            crate::index_ui::apply_hide_unlistable(s.index_hide_unlistable);
                        }
                        ui.end_row();
                    }
                });
            ui.add_space(4.0);
            ui.weak(saved_to());
        });
    theme_changed
}

#[cfg(test)]
mod tests {
    use super::{ArchiveFormat, ArchiveSettings, OpenWith, Settings};

    #[test]
    fn save_errors_follow_the_language() {
        crate::i18n::set("es");
        let es = super::save_failed("persist.open_tabs", "disk full");
        crate::i18n::set("en");
        assert_eq!(es, "No se pudo guardar las pestañas abiertas: disk full");
        assert_eq!(
            super::save_failed("persist.settings", "disk full"),
            "Could not save settings: disk full"
        );
    }

    #[test]
    fn appearance_page_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let h = egui_kittest::Harness::new_ui_state(
                |ui, s: &mut Settings| super::appearance_page(ui, s),
                Settings::default(),
            );
            let found = |label| h.query_by_label(label).is_some();
            (
                found("Barra de herramientas"),
                found("Toolbar"),
                found("Solo icono"),
            )
        };
        assert_eq!(shows("es"), (true, false, true));
        assert_eq!(shows("en"), (false, true, false));
    }

    #[test]
    fn window_state_follows_keel_config_dir() {
        let _env = super::TEST_ENV.lock();
        let _restore = super::EnvRestore::save(&["KEEL_CONFIG_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("KEEL_CONFIG_DIR", dir.path());
        assert_eq!(super::window_state(), Some(dir.path().join("app.ron")));
        std::env::set_var("KEEL_CONFIG_DIR", "");
        assert_eq!(super::window_state(), None);
        std::env::remove_var("KEEL_CONFIG_DIR");
        assert_eq!(super::window_state(), None, "eframe's own folder");
    }

    /// The scale slider says "1.0×", not the escape's text.
    #[test]
    fn scale_label_is_a_times_sign() {
        assert_eq!(super::SCALE_SUFFIX, "×");
        let hint = crate::i18n::tr("settings.scale_hint");
        assert!(hint.ends_with("1.0×)"));
        assert!(!hint.contains('{'));
    }

    #[test]
    fn open_with_recents_order_cap_and_round_trip() {
        let mut ow = OpenWith::default();
        assert!(ow.recent("txt").is_empty());
        ow.remember("TXT", "a");
        ow.remember("txt", "b");
        ow.remember("txt", "a"); // moves to the front, no duplicate
        assert_eq!(ow.recent("txt"), ["a", "b"]);
        for i in 0..20 {
            ow.remember("txt", &format!("app{i}"));
        }
        assert_eq!(ow.recent("txt").len(), OpenWith::LIMIT);
        assert_eq!(ow.recent("txt")[0], "app19");
        ow.remember("", "noext");
        let s = Settings {
            open_with: ow,
            ..Settings::default()
        };
        let back: Settings = toml::from_str(&toml::to_string_pretty(&s).unwrap()).unwrap();
        assert_eq!(back.open_with, s.open_with);
        // Old files without the table still load.
        let old: Settings = toml::from_str("theme = 'light'").unwrap();
        assert!(old.open_with.recent.is_empty());
    }

    /// Task 64: new profiles start in Finder-style, a config.toml from before the setting
    /// keeps Classic, and the style and accent round-trip through the profile's file.
    #[test]
    fn style_and_accent_round_trip_through_the_profile() {
        use crate::design::{Accent, Style};
        let _env = super::TEST_ENV.lock();
        let _restore = super::EnvRestore::save(&["KEEL_CONFIG_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("KEEL_CONFIG_DIR", dir.path());
        let (fresh, _) = Settings::load();
        assert_eq!((fresh.style, fresh.accent), (Style::Finder, Accent::Auto));
        let old: Settings = toml::from_str("theme = 'light'").unwrap();
        assert_eq!(
            old.style,
            Style::Classic,
            "an existing profile keeps its look"
        );
        std::fs::create_dir_all(Settings::path().parent().unwrap()).unwrap();
        std::fs::write(Settings::path(), "theme = \"light\"\n").unwrap();
        assert_eq!(Settings::load().0.style, Style::Classic);
        for (style, accent) in [
            (Style::Classic, Accent::Custom([1, 2, 3])),
            (Style::Finder, Accent::System),
            (Style::Finder, Accent::Theme),
        ] {
            let s = Settings {
                style,
                accent,
                ..Settings::default()
            };
            s.save_to(&Settings::path()).unwrap();
            let (back, notice) = Settings::load();
            assert_eq!(notice, None);
            assert_eq!((back.style, back.accent), (style, accent));
        }
        let text = std::fs::read_to_string(Settings::path()).unwrap();
        assert!(text.contains("style = \"finder\""), "{text}");
        assert!(text.contains("accent = \"theme\""), "{text}");
    }

    #[test]
    fn a_bad_cloud_or_remote_entry_drops_only_itself() {
        let text = r#"
theme = "light"
[[clouds]]
id = "drive"
label = "Drive"
kind = "GoogleDrive"
[[clouds]]
id = "box"
label = "My Box"
kind = "Box"
[[remotes]]
label = "nas"
"#;
        let (s, dropped) = super::parse_lenient(text).unwrap();
        assert_eq!(s.theme, "light");
        assert_eq!(s.clouds.len(), 1);
        assert_eq!(s.clouds[0].id, "drive");
        assert!(s.remotes.is_empty());
        assert_eq!(dropped, [r#"[[clouds]] "My Box""#, r#"[[remotes]] "nas""#]);
        // Broken TOML is still an error for the whole file.
        assert!(super::parse_lenient("theme = [").is_err());
    }

    #[test]
    fn a_bad_space_entry_is_reported_and_backed_up() {
        let text = r#"
theme = "light"
[sidebar]
space = ""
[[sidebar.spaces]]
favorites = []
[[sidebar.spaces]]
name = "Work"
[[sidebar.spaces.favorites]]
place = "home"
[[sidebar.spaces]]
name = 7
[[sidebar.spaces]]
name = "Bad"
hidden = 3
favorites = [{ place = "home" }, { place = "airdrop" }]
"#;
        let (s, dropped) = super::parse_lenient(text).unwrap();
        assert_eq!(s.theme, "light");
        let names: Vec<&str> = s.sidebar.spaces.iter().map(|sp| sp.name.as_str()).collect();
        assert_eq!(names, ["Work", "Bad"]);
        assert_eq!(s.sidebar.spaces[0].favorites.len(), 1);
        assert_eq!(s.sidebar.spaces[1].favorites.len(), 1, "bad items skipped");
        assert_eq!(dropped, ["[[sidebar.spaces]] #1", "[[sidebar.spaces]] #3"]);
        // A file with a dropped entry is backed up, with a notice.
        let dir = std::env::temp_dir().join(format!("keel-bad-space-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        let (_, notice) = Settings::read_from(&path);
        assert!(notice.is_some());
        assert!(dir.join("config.toml.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_default_format_round_trips() {
        assert_eq!(
            toml::from_str::<Settings>("theme = 'dark'")
                .unwrap()
                .archive
                .default_format,
            ArchiveFormat::Zip
        );
        for f in ArchiveFormat::ALL {
            let s = Settings {
                archive: ArchiveSettings { default_format: f },
                ..Settings::default()
            };
            let text = toml::to_string(&s).unwrap();
            assert!(text.contains("[archive]"), "{text}");
            assert_eq!(toml::from_str::<Settings>(&text).unwrap(), s);
        }
        let s: Settings = toml::from_str("[archive]\ndefault_format = \"tar.gz\"").unwrap();
        assert_eq!(s.archive.default_format, ArchiveFormat::TarGz);
    }

    #[test]
    fn terminal_settings_upgrade_and_round_trip() {
        let defaults: Settings = toml::from_str("theme = 'light'").unwrap();
        assert!(defaults.terminal_follow_cwd);
        assert_eq!(defaults.terminal_height, 220.0);
        let custom = Settings {
            terminal_shell: "cmd.exe".into(),
            terminal_follow_cwd: false,
            terminal_height: 310.0,
            ..defaults
        };
        assert_eq!(
            toml::from_str::<Settings>(&toml::to_string(&custom).unwrap()).unwrap(),
            custom
        );
    }

    #[test]
    fn window_and_omission_settings_upgrade_and_round_trip() {
        let defaults: Settings = toml::from_str("theme = 'light'").unwrap();
        assert_eq!(defaults.quick_hotkey, "");
        assert!(!defaults.searches_in_windows);
        assert!(!defaults.run_in_background);
        assert!(!defaults.always_on_top);
        assert_eq!(defaults.omissions, crate::omissions::Omissions::default());
        let mut omissions = crate::omissions::Omissions {
            show_omitted: true,
            ..Default::default()
        };
        omissions.add(vec![keel_vfs::VPath::local("/x/omitted.txt")], false);
        let custom = Settings {
            quick_hotkey: "Ctrl+Shift+Alt+Space".into(),
            searches_in_windows: true,
            run_in_background: true,
            always_on_top: true,
            omissions,
            ..defaults
        };
        let text = toml::to_string_pretty(&custom).unwrap();
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), custom, "{text}");
    }

    #[test]
    fn round_trip_under_keel_config_dir() {
        let _env = super::TEST_ENV.lock();
        let _restore = super::EnvRestore::save(&["KEEL_CONFIG_DIR"]);
        let dir = std::env::temp_dir().join(format!("keel-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("KEEL_CONFIG_DIR", &dir);
        assert_eq!(
            Settings::path(),
            dir.join("profiles").join("default").join("config.toml")
        );
        // The library: `main`, or the one library already in the data folder.
        let mut defaults = Settings::default();
        defaults.library.name = keel_api::config::default_library(&super::data_dir().unwrap());
        assert_eq!(
            Settings::load(),
            (defaults.clone(), None),
            "missing file = defaults"
        );
        let s = Settings {
            theme: "light".into(),
            show_hidden: true,
            dual: false,
            preview_open: true,
            sidebar_width: 250.0,
            max_preview_mb: 8,
            ..Settings::default()
        };
        s.save_to(&Settings::path()).unwrap();
        assert_eq!(Settings::load(), (s, None));
        // Missing keys take defaults, unknown keys are ignored, a BOM is skipped.
        let path = Settings::path();
        std::fs::write(&path, "\u{feff}theme = \"light\"\nfuture_key = 1\n").unwrap();
        let (loaded, notice) = Settings::load();
        assert_eq!((loaded.theme.as_str(), notice), ("light", None));
        assert!(loaded.dual);
        // A broken file is set aside before anything can overwrite it.
        std::fs::write(&path, "theme = [").unwrap();
        let (loaded, notice) = Settings::load();
        assert_eq!(loaded, defaults);
        assert!(notice.unwrap().contains("config.toml.bad"));
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(path.with_file_name("config.toml.bad")).unwrap(),
            "theme = ["
        );
        // One bad cloud entry drops only itself; the original is kept for the user.
        std::fs::write(
            &path,
            "theme = \"light\"\n[[clouds]]\nid = \"x\"\nlabel = \"Old\"\nkind = \"Box\"\n",
        )
        .unwrap();
        let (loaded, notice) = Settings::load();
        assert_eq!(loaded.theme, "light");
        assert!(notice.unwrap().contains("\"Old\""));
        assert!(path.with_file_name("config.toml.bad").exists());
        // session.json follows KEEL_CONFIG_DIR.
        assert_eq!(super::cache_dir(), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
