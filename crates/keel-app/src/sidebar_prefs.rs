//! Phase 14: the sidebar's per-profile layout (`[sidebar]` in the profile's `config.toml`):
//! the user-arranged Favorites and which sections are hidden. Drawing is in `sidebar.rs`.

use keel_vfs::VPath;
use serde::{Deserialize, Deserializer, Serialize};

/// A well-known place, resolved on this computer when the sidebar is drawn (so a profile
/// copied to another computer points at that computer's folders).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// Files opened lately (the library's `is:recent`).
    Recents,
    /// Applications (macOS) or Programs (Windows); none on Linux.
    Applications,
    Desktop,
    Documents,
    Downloads,
    Home,
}

impl Place {
    pub const ALL: [Place; 6] = [
        Place::Recents,
        Place::Applications,
        Place::Desktop,
        Place::Documents,
        Place::Downloads,
        Place::Home,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Place::Recents => "Recents",
            Place::Applications if cfg!(windows) => "Programs",
            Place::Applications => "Applications",
            Place::Desktop => "Desktop",
            Place::Documents => "Documents",
            Place::Downloads => "Downloads",
            Place::Home => "Home",
        }
    }

    /// The folder on this computer; None for Recents (a library query) and for a place this
    /// computer does not have.
    pub fn resolve(self) -> Option<VPath> {
        let user = || directories::UserDirs::new();
        let path = match self {
            Place::Recents => None,
            Place::Applications => applications(),
            Place::Desktop => user().and_then(|u| u.desktop_dir().map(|d| d.to_owned())),
            Place::Documents => user().and_then(|u| u.document_dir().map(|d| d.to_owned())),
            Place::Downloads => user().and_then(|u| u.download_dir().map(|d| d.to_owned())),
            Place::Home => directories::BaseDirs::new().map(|b| b.home_dir().to_owned()),
        };
        path.map(VPath::local)
    }
}

fn applications() -> Option<std::path::PathBuf> {
    if cfg!(windows) {
        let dir = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
        Some(dir.into())
    } else if cfg!(target_os = "macos") {
        Some("/Applications".into())
    } else {
        None
    }
}

/// One Favorites row.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum Favorite {
    Place {
        place: Place,
    },
    /// A folder the user pinned; `name` empty = the folder's own name.
    Folder {
        folder: VPath,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
    },
}

impl Favorite {
    pub fn folder(path: VPath) -> Self {
        Favorite::Folder {
            folder: path,
            name: String::new(),
        }
    }

    /// The row's text.
    pub fn label(&self) -> String {
        match self {
            Favorite::Place { place } => place.label().to_owned(),
            Favorite::Folder { folder, name } if name.is_empty() => match folder.name() {
                "" => folder.display(),
                n => n.to_owned(),
            },
            Favorite::Folder { name, .. } => name.clone(),
        }
    }

    /// The folder it opens, with places resolved by `places`.
    pub fn target(&self, places: &impl Fn(Place) -> Option<VPath>) -> Option<VPath> {
        match self {
            Favorite::Place { place } => places(*place),
            Favorite::Folder { folder, .. } => Some(folder.clone()),
        }
    }
}

/// The sidebar's sections, in order.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    Favorites,
    Locations,
    Library,
    Collections,
    Bookmarks,
    Tags,
}

impl Section {
    /// The default order, top to bottom.
    pub const ALL: [Section; 6] = [
        Section::Favorites,
        Section::Locations,
        Section::Library,
        Section::Collections,
        Section::Bookmarks,
        Section::Tags,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Section::Favorites => "Favorites",
            Section::Locations => "Locations",
            Section::Library => "Library",
            Section::Collections => "Collections",
            Section::Bookmarks => "Bookmarks",
            Section::Tags => "Tags",
        }
    }
}

/// `[sidebar]`: the profile's Favorites (in their order) and its hidden sections. Entries a
/// newer Keel wrote that this one does not know are skipped, never the whole file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SidebarSettings {
    #[serde(deserialize_with = "lenient")]
    pub favorites: Vec<Favorite>,
    /// Sections collapsed with their header's Hide.
    #[serde(deserialize_with = "lenient")]
    pub hidden: Vec<Section>,
    /// The sections' order (right-click a header: Move section up / down); empty = the
    /// default order.
    #[serde(deserialize_with = "lenient")]
    pub order: Vec<Section>,
    /// The active Space's name; "" = the default Favorites list.
    #[serde(deserialize_with = "lenient_name")]
    pub space: String,
    /// The Spaces not shown now (the default list, named "", is here while another is
    /// active).
    #[serde(deserialize_with = "lenient")]
    pub spaces: Vec<Space>,
}

/// A named Favorites list with its own layout (Backlog 7, Spaces). The active one's rows,
/// collapsed sections and order are in `SidebarSettings`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Space {
    pub name: String,
    #[serde(default, deserialize_with = "lenient")]
    pub favorites: Vec<Favorite>,
    #[serde(default, deserialize_with = "lenient")]
    pub hidden: Vec<Section>,
    #[serde(default, deserialize_with = "lenient")]
    pub order: Vec<Section>,
}

impl Default for SidebarSettings {
    fn default() -> Self {
        Self {
            favorites: seeds(),
            hidden: Vec::new(),
            order: Vec::new(),
            space: String::new(),
            spaces: Vec::new(),
        }
    }
}

/// A new profile's Favorites: Recents, Applications/Programs, Desktop, Documents,
/// Downloads and Home.
pub fn seeds() -> Vec<Favorite> {
    Place::ALL
        .into_iter()
        .map(|place| Favorite::Place { place })
        .collect()
}

/// The items of an array that parse; the others are left out (with a log line). A value
/// that is not an array counts as empty, so it never resets the whole profile.
fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let items = match toml::Value::deserialize(d)? {
        toml::Value::Array(items) => items,
        other => {
            tracing::warn!("config.toml [sidebar]: expected a list, skipped {other}");
            return Ok(Vec::new());
        }
    };
    Ok(items
        .into_iter()
        .filter_map(|item| match item.try_into() {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("config.toml [sidebar]: skipped an entry: {e}");
                None
            }
        })
        .collect())
}

/// A string; anything else becomes "" (the default list) with a log line.
fn lenient_name<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match toml::Value::deserialize(d)? {
        toml::Value::String(s) => s,
        other => {
            tracing::warn!("config.toml [sidebar]: space is not a name, skipped {other}");
            String::new()
        }
    })
}

/// `base` with the suffix `" (n)"`, the base cut (on a char boundary) so the whole fits the
/// Space-name limit.
fn suffixed(base: &str, n: usize) -> String {
    let suffix = format!(" ({n})");
    let keep = MAX_SPACE_NAME.saturating_sub(suffix.chars().count());
    let base: String = base.chars().take(keep).collect();
    format!("{base}{suffix}")
}

/// The longest Space name, in characters.
const MAX_SPACE_NAME: usize = 64;

impl SidebarSettings {
    /// Where `path` already is in Favorites (a pinned folder, or a place resolving to it).
    pub fn position(
        &self,
        path: &VPath,
        places: &impl Fn(Place) -> Option<VPath>,
    ) -> Option<usize> {
        (self.favorites.iter()).position(|f| f.target(places).as_ref() == Some(path))
    }

    /// Pins `path` before row `at` (at the end when None or past it). A folder already
    /// there moves to `at` instead of being added twice. Returns its row.
    pub fn pin(
        &mut self,
        path: VPath,
        at: Option<usize>,
        places: &impl Fn(Place) -> Option<VPath>,
    ) -> usize {
        let len = self.favorites.len();
        match self.position(&path, places) {
            Some(i) => match at {
                Some(at) => self.move_to(i, at),
                None => i,
            },
            None => {
                let at = at.unwrap_or(len).min(len);
                self.favorites.insert(at, Favorite::folder(path));
                at
            }
        }
    }

    /// Removes row `i` (Remove from Sidebar); false when there is no such row.
    pub fn unpin(&mut self, i: usize) -> bool {
        if i < self.favorites.len() {
            self.favorites.remove(i);
            true
        } else {
            false
        }
    }

    /// Moves row `from` into the gap before row `to` (`to` = the row count: the end), as a
    /// drag between rows does. Returns the row it ends up at.
    pub fn move_to(&mut self, from: usize, to: usize) -> usize {
        let len = self.favorites.len();
        if from >= len {
            return from;
        }
        let to = to.min(len);
        let at = if to > from { to - 1 } else { to };
        let item = self.favorites.remove(from);
        self.favorites.insert(at, item);
        at
    }

    /// Renames stored Spaces that repeat (in any case) the active one's name or an
    /// earlier one's (a hand-edited config) to the first free "<name> (2)", "<name> (3)"...;
    /// a second default list (name "") becomes the first free "Space N". Nothing is
    /// dropped, and afterwards each name is one list.
    pub(crate) fn normalize(&mut self) {
        let mut taken: Vec<String> = (self.spaces.iter().map(|sp| &sp.name))
            .chain([&self.space])
            .map(|n| n.to_lowercase())
            .collect();
        let mut seen = vec![self.space.to_lowercase()];
        for sp in &mut self.spaces {
            if seen.contains(&sp.name.to_lowercase()) {
                let free = |n: &String| !taken.contains(&n.to_lowercase());
                let name = match sp.name.is_empty() {
                    true => (1..).map(|n| format!("Space {n}")).find(free),
                    false => (2..).map(|n| suffixed(&sp.name, n)).find(free),
                };
                tracing::warn!("config.toml [sidebar]: a repeated Space name, renamed");
                sp.name = name.expect("a free number");
                taken.push(sp.name.to_lowercase());
            }
            seen.push(sp.name.to_lowercase());
        }
    }

    /// Every Space's name: "" (the default Favorites) first, then the rest sorted
    /// case-insensitively, the active one included. Each can be passed to `switch_to`
    /// (names are unique once `normalize` ran, as it does on load and on every change).
    pub fn space_names(&self) -> Vec<String> {
        let mut names: Vec<String> = (self.spaces.iter().map(|sp| &sp.name))
            .chain([&self.space])
            .filter(|n| !n.is_empty())
            .cloned()
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names.insert(0, String::new());
        names
    }

    /// The Space after the active one in `space_names` order, wrapping to the first; None
    /// when there is only one.
    pub fn next_space(&self) -> Option<String> {
        let names = self.space_names();
        let i = names.iter().position(|n| *n == self.space).unwrap_or(0);
        (names.len() > 1).then(|| names[(i + 1) % names.len()].clone())
    }

    /// Shows Space `name` ("" = the default list); false when it is unknown or already
    /// shown. A missing default list comes back empty.
    pub fn switch_to(&mut self, name: &str) -> bool {
        self.normalize();
        if name == self.space {
            return false;
        }
        let incoming = match self.spaces.iter().position(|sp| sp.name == name) {
            Some(i) => self.spaces.remove(i),
            None if name.is_empty() => Space::default(),
            None => return false,
        };
        let outgoing = self.take_space(incoming);
        self.spaces.push(outgoing);
        self.space = name.to_owned();
        true
    }

    /// A new, empty Space named "Space N" (the first N free), shown at once. Returns its
    /// name.
    pub fn new_space(&mut self) -> String {
        let taken = self.space_names();
        let name = (1..)
            .map(|n| format!("Space {n}"))
            .find(|n| !taken.iter().any(|t| t.eq_ignore_ascii_case(n)))
            .expect("a free number");
        self.normalize();
        self.spaces.push(Space {
            name: name.clone(),
            ..Space::default()
        });
        self.switch_to(&name);
        name
    }

    /// Why `name` cannot be the active Space's new name (an i18n key), or Ok.
    pub fn check_space_name(&self, name: &str) -> Result<(), &'static str> {
        if self.space.is_empty()
            || name.is_empty()
            || name != name.trim()
            || name.chars().count() > MAX_SPACE_NAME
        {
            return Err("sidebar.space_name_invalid");
        }
        let lower = name.to_lowercase();
        if (self.spaces.iter()).any(|sp| sp.name.to_lowercase() == lower) {
            return Err("sidebar.space_name_taken");
        }
        Ok(())
    }

    /// Renames the active Space (never the default list); Err is an i18n key.
    pub fn rename_space(&mut self, name: &str) -> Result<(), &'static str> {
        self.normalize();
        self.check_space_name(name)?;
        self.space = name.to_owned();
        Ok(())
    }

    /// Deletes the active Space (never the default list) and shows the default list.
    pub fn delete_space(&mut self) -> bool {
        if self.space.is_empty() {
            return false;
        }
        self.normalize();
        let i = self.spaces.iter().position(|sp| sp.name.is_empty());
        let default = i.map_or_else(Space::default, |i| self.spaces.remove(i));
        self.take_space(default);
        true
    }

    /// Shows `sp`'s name, rows and layout; returns the one shown before.
    fn take_space(&mut self, sp: Space) -> Space {
        Space {
            name: std::mem::replace(&mut self.space, sp.name),
            favorites: std::mem::replace(&mut self.favorites, sp.favorites),
            hidden: std::mem::replace(&mut self.hidden, sp.hidden),
            order: std::mem::replace(&mut self.order, sp.order),
        }
    }

    /// Every section once, in the user's order: the stored order without repeats, then
    /// the sections it leaves out in the default order.
    pub fn section_order(&self) -> Vec<Section> {
        let mut order: Vec<Section> = Vec::new();
        for s in self.order.iter().chain(Section::ALL.iter()) {
            if !order.contains(s) {
                order.push(*s);
            }
        }
        order
    }

    /// Swaps `s` with the nearest section above (`up`) or below it that is drawn
    /// (`drawn`); sections not drawn keep their place. Nothing at either end.
    pub fn move_section(&mut self, s: Section, up: bool, drawn: &[Section]) {
        let mut order = self.section_order();
        let Some(i) = order.iter().position(|o| *o == s) else {
            return;
        };
        let shown = |j: &usize| drawn.contains(&order[*j]);
        let j = match up {
            true => (0..i).rev().find(shown),
            false => (i + 1..order.len()).find(shown),
        };
        if let Some(j) = j {
            order.swap(i, j);
            self.order = order;
        }
    }

    pub fn is_hidden(&self, s: Section) -> bool {
        self.hidden.contains(&s)
    }

    /// The header's Hide / Show.
    pub fn toggle(&mut self, s: Section) {
        if self.is_hidden(s) {
            self.hidden.retain(|h| *h != s);
        } else {
            self.hidden.push(s);
        }
    }
}

/// What the sidebar asks the state to do (`Action::Sidebar`).
#[derive(Clone, Debug, PartialEq)]
pub enum SidebarCmd {
    /// Items dragged out of pane `pane` and dropped between Favorites rows: its folders are
    /// pinned before row `at` (the end when None); files are left out.
    Pin {
        pane: usize,
        paths: Vec<VPath>,
        at: Option<usize>,
    },
    /// Add to Sidebar: the active pane's selected folders, or its folder when nothing is
    /// selected.
    PinSelection,
    /// Pins this folder at the end.
    PinFolder(VPath),
    /// Remove from Sidebar.
    Unpin(usize),
    /// A Favorites row dragged into the gap before row `to`.
    Move { from: usize, to: usize },
    /// A section header's Hide / Show.
    Toggle(Section),
    /// A section header's Move section up / down.
    MoveSection { section: Section, up: bool },
    /// Favorites back to the seeds.
    ResetFavorites,
    /// A new, empty Space, shown at once.
    NewSpace,
    /// Shows this Space ("" = the default Favorites).
    SwitchSpace(String),
    /// Shows the Space after the active one in `space_names` order, wrapping.
    NextSpace,
    /// Renames the active Space.
    RenameSpace(String),
    /// Deletes the active Space and shows the default Favorites.
    DeleteSpace,
    /// Eject the removable drive `name` (`"E:"`, or its mount point).
    Eject(String),
}

/// The folders among `paths`, judged by `entries` (the listing they were dragged from):
/// files and unknown items are left out.
pub fn folders_in(entries: &[keel_vfs::Entry], paths: &[VPath]) -> Vec<VPath> {
    paths
        .iter()
        .filter(|p| (entries.iter()).any(|e| &e.path == *p && e.kind == keel_vfs::Kind::Dir))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "keel-sidebar-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Places resolve to folders under `root` (never this computer's real ones).
    fn places(root: &std::path::Path) -> impl Fn(Place) -> Option<VPath> + '_ {
        move |p: Place| match p {
            Place::Recents | Place::Applications => None,
            _ => Some(VPath::local(root.join(p.label()))),
        }
    }

    fn labels(s: &SidebarSettings) -> Vec<String> {
        s.favorites.iter().map(Favorite::label).collect()
    }

    #[test]
    fn next_space_follows_menu_order_and_wraps() {
        let mut s = SidebarSettings::default();
        assert_eq!(s.next_space(), None, "only the default list");
        s.new_space();
        s.new_space();
        assert_eq!(s.space, "Space 2");
        assert_eq!(s.next_space(), Some(String::new()), "wraps to the first");
        s.switch_to("");
        assert_eq!(s.next_space().as_deref(), Some("Space 1"));
        s.switch_to("Space 1");
        assert_eq!(s.next_space().as_deref(), Some("Space 2"));
    }

    #[test]
    fn a_new_profile_is_seeded_in_finder_order() {
        let s = SidebarSettings::default();
        let mut want = vec!["Recents", Place::Applications.label()];
        want.extend(["Desktop", "Documents", "Downloads", "Home"]);
        assert_eq!(labels(&s), want);
        assert!(s.hidden.is_empty());
    }

    #[test]
    fn pin_unpin_and_reorder() {
        let root = temp("ops");
        let places = places(&root);
        let mut s = SidebarSettings {
            favorites: vec![
                Favorite::Place {
                    place: Place::Recents,
                },
                Favorite::Place {
                    place: Place::Documents,
                },
            ],
            ..SidebarSettings::default()
        };
        let work = VPath::local(root.join("Work"));
        let photos = VPath::local(root.join("Photos"));
        assert_eq!(s.pin(work.clone(), None, &places), 2, "at the end");
        assert_eq!(s.pin(photos.clone(), Some(1), &places), 1, "before row 1");
        assert_eq!(labels(&s), ["Recents", "Photos", "Documents", "Work"]);
        // Pinning again moves instead of adding a second row; a place counts too.
        assert_eq!(s.pin(work.clone(), Some(0), &places), 0);
        assert_eq!(labels(&s), ["Work", "Recents", "Photos", "Documents"]);
        let docs = VPath::local(root.join("Documents"));
        assert_eq!(s.pin(docs, None, &places), 3, "already there");
        assert_eq!(s.favorites.len(), 4);
        // Dragging down: into the gap before row `to`.
        assert_eq!(s.move_to(0, 3), 2);
        assert_eq!(labels(&s), ["Recents", "Photos", "Work", "Documents"]);
        assert_eq!(s.move_to(3, 0), 0);
        assert_eq!(labels(&s), ["Documents", "Recents", "Photos", "Work"]);
        assert_eq!(s.move_to(1, 99), 3, "past the end: last");
        assert_eq!(labels(&s), ["Documents", "Photos", "Work", "Recents"]);
        assert_eq!(s.move_to(9, 0), 9, "no such row");
        assert!(s.unpin(1));
        assert!(!s.unpin(9));
        assert_eq!(labels(&s), ["Documents", "Work", "Recents"]);
        assert_eq!(s.position(&photos, &places), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hide_and_show_sections() {
        let mut s = SidebarSettings::default();
        s.toggle(Section::Tags);
        s.toggle(Section::Locations);
        assert!(s.is_hidden(Section::Tags) && s.is_hidden(Section::Locations));
        s.toggle(Section::Tags);
        assert!(!s.is_hidden(Section::Tags));
        assert_eq!(s.hidden, [Section::Locations]);
    }

    /// Pins, removals, the order and hidden sections survive a save and a load of the
    /// profile's config.toml; an empty list stays empty (not seeded again).
    #[test]
    fn the_layout_persists_in_the_profile() {
        let root = temp("persist");
        let path = root.join("config.toml");
        let places = places(&root);
        let mut settings = Settings::default();
        let s = &mut settings.sidebar;
        s.unpin(1);
        s.pin(VPath::local(root.join("Work")), Some(0), &places);
        s.pin(VPath::parse("sftp://nas/srv/media").unwrap(), None, &places);
        s.favorites.push(Favorite::Folder {
            folder: VPath::local(root.join("Photos")),
            name: "Holiday".into(),
        });
        s.move_to(0, 3);
        s.toggle(Section::Library);
        settings.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[sidebar]") || text.contains("[[sidebar.favorites]]"));
        let load = || crate::settings::parse_lenient(&std::fs::read_to_string(&path).unwrap());
        let (loaded, dropped) = load().unwrap();
        assert!(dropped.is_empty());
        assert_eq!(loaded.sidebar, settings.sidebar);
        assert_eq!(
            labels(&loaded.sidebar)[..4],
            ["Recents", "Desktop", "Work", "Documents"]
        );
        assert!(labels(&loaded.sidebar).contains(&"Holiday".to_owned()));
        assert!(loaded.sidebar.is_hidden(Section::Library));
        // Everything removed: stays empty.
        settings.sidebar.favorites.clear();
        settings.save_to(&path).unwrap();
        assert!(load().unwrap().0.sidebar.favorites.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An entry this Keel does not know (a newer place, a broken folder) is skipped; the
    /// rest of the sidebar and of the profile still load.
    #[test]
    fn unknown_entries_are_skipped() {
        let text = "theme = \"light\"\n[sidebar]\nhidden = [\"tags\", \"widgets\"]\n\
                    [[sidebar.favorites]]\nplace = \"home\"\n\
                    [[sidebar.favorites]]\nplace = \"airdrop\"\n\
                    [[sidebar.favorites]]\nfolder = 3\n\
                    [[sidebar.favorites]]\nplace = \"desktop\"\n";
        let (s, dropped) = crate::settings::parse_lenient(text).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(s.theme, "light");
        assert_eq!(labels(&s.sidebar), ["Home", "Desktop"]);
        assert_eq!(s.sidebar.hidden, [Section::Tags]);
        // No [sidebar] at all: the seeds.
        let (s, _) = crate::settings::parse_lenient("theme = \"light\"\n").unwrap();
        assert_eq!(s.sidebar, SidebarSettings::default());
    }

    #[test]
    fn spaces_switch_keep_each_list() {
        let root = temp("spaces");
        let places = places(&root);
        let mut s = SidebarSettings::default();
        let work = VPath::local(root.join("Work"));
        let photos = VPath::local(root.join("Photos"));
        s.pin(work, None, &places);
        let seeded = s.favorites.clone();
        assert_eq!(s.new_space(), "Space 1");
        assert_eq!(s.space, "Space 1");
        assert!(s.favorites.is_empty(), "a new Space starts empty");
        s.pin(photos, None, &places);
        assert_eq!(labels(&s), ["Photos"]);
        assert_eq!(s.space_names(), ["", "Space 1"]);
        assert!(s.switch_to(""));
        assert_eq!(s.favorites, seeded);
        assert!(!s.switch_to(""), "already shown");
        assert!(!s.switch_to("Nope"), "unknown");
        assert!(s.switch_to("Space 1"));
        assert_eq!(labels(&s), ["Photos"]);
        assert_eq!(s.new_space(), "Space 2");
        assert!(s.switch_to(""));
        assert_eq!(s.favorites, seeded);
        assert_eq!(s.space_names(), ["", "Space 1", "Space 2"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn space_names_are_unique_and_bounded() {
        let mut s = SidebarSettings::default();
        assert_eq!(s.rename_space("Work"), Err("sidebar.space_name_invalid"));
        s.new_space();
        s.new_space();
        assert_eq!(s.space, "Space 2");
        assert_eq!(s.rename_space("SPACE 1"), Err("sidebar.space_name_taken"));
        assert_eq!(s.rename_space(""), Err("sidebar.space_name_invalid"));
        assert_eq!(s.rename_space(" Work"), Err("sidebar.space_name_invalid"));
        let long = "x".repeat(65);
        assert_eq!(s.rename_space(&long), Err("sidebar.space_name_invalid"));
        assert_eq!(s.rename_space(&long[..64]), Ok(()));
        assert_eq!(s.rename_space("work"), Ok(()));
        assert_eq!(
            s.rename_space("Work"),
            Ok(()),
            "its own name in another case"
        );
        assert_eq!(s.space_names(), ["", "Space 1", "Work"]);
        // "Space 2" is free again; "space 1" is taken in any case.
        assert_eq!(s.new_space(), "Space 2");
        // A hand-edited config repeating the active name: renamed, not dropped.
        s.spaces.push(Space {
            name: "Space 2".into(),
            favorites: seeds(),
            ..Space::default()
        });
        assert!(s.switch_to("Work"));
        assert_eq!(s.spaces.iter().filter(|sp| sp.name == "Space 2").count(), 1);
        assert!(s.switch_to("Space 2 (2)"));
        assert_eq!(s.favorites, seeds());
    }

    #[test]
    fn duplicate_space_names_are_renamed_not_dropped() {
        let text = "[sidebar]\nspace = \"work\"\n\
                    [[sidebar.spaces]]\nname = \"Work\"\n\
                    [[sidebar.spaces.favorites]]\nplace = \"home\"\n\
                    [[sidebar.spaces.favorites]]\nplace = \"desktop\"\n";
        let (s, dropped) = crate::settings::parse_lenient(text).unwrap();
        assert!(dropped.is_empty());
        let mut s = s.sidebar;
        assert_eq!(s.spaces[0].name, "Work (2)");
        assert_eq!(s.spaces[0].favorites.len(), 2);
        assert_eq!(s.space_names(), ["", "work", "Work (2)"]);
        assert!(s.switch_to("Work (2)"));
        assert_eq!(labels(&s), ["Home", "Desktop"]);
        // A second default list gets a name; a long name keeps within the limit.
        let long = "é".repeat(64);
        let mut s = SidebarSettings {
            spaces: vec![
                Space::default(),
                Space {
                    name: long.clone(),
                    ..Space::default()
                },
                Space {
                    name: long.to_uppercase(),
                    ..Space::default()
                },
            ],
            ..SidebarSettings::default()
        };
        s.normalize();
        assert_eq!(s.spaces[0].name, "Space 1");
        assert_eq!(s.spaces[1].name, long);
        assert_eq!(s.spaces[2].name, format!("{} (2)", "É".repeat(60)));
        assert_eq!(s.spaces.len(), 3);
    }

    #[test]
    fn every_listed_space_can_be_switched_to() {
        let mut s = SidebarSettings {
            space: "A".into(),
            spaces: ["a", "", "B", "b", "", "a (2)"]
                .map(|name| Space {
                    name: name.into(),
                    ..Space::default()
                })
                .into(),
            ..SidebarSettings::default()
        };
        s.normalize();
        let names = s.space_names();
        assert_eq!(names.len(), 7, "{names:?}");
        for name in &names {
            assert!(s.switch_to(name), "{name:?} in {names:?}");
            assert_eq!(&s.space, name);
            assert_eq!(s.space_names(), names);
        }
    }

    #[test]
    fn a_scalar_where_spaces_belong_keeps_the_rest_of_the_profile() {
        let text = "theme = \"light\"\n[sidebar]\nspace = 3\nspaces = \"x\"\norder = 3\n\
                    hidden = \"tags\"\n[[sidebar.favorites]]\nplace = \"home\"\n";
        let (s, _) = crate::settings::parse_lenient(text).unwrap();
        assert_eq!(s.theme, "light");
        assert_eq!(s.sidebar.space, "");
        assert!(s.sidebar.spaces.is_empty());
        assert!(s.sidebar.order.is_empty() && s.sidebar.hidden.is_empty());
        assert_eq!(labels(&s.sidebar), ["Home"]);
        // Read directly too (no parse_lenient around it).
        let direct: Settings = toml::from_str(text).unwrap();
        assert_eq!(direct.sidebar.space, "");
        assert!(direct.sidebar.spaces.is_empty());
    }

    #[test]
    fn move_section_skips_sections_that_are_not_drawn() {
        use Section::*;
        let drawn = [Favorites, Locations, Library];
        let mut s = SidebarSettings {
            order: vec![Favorites, Collections, Locations, Library],
            ..SidebarSettings::default()
        };
        s.move_section(Favorites, false, &drawn);
        assert_eq!(s.order[..4], [Locations, Collections, Favorites, Library]);
        s.move_section(Library, false, &drawn);
        assert_eq!(s.order[..4], [Locations, Collections, Favorites, Library]);
        s.move_section(Locations, true, &drawn);
        assert_eq!(s.order[..4], [Locations, Collections, Favorites, Library]);
        s.move_section(Library, true, &drawn);
        assert_eq!(s.order[..4], [Locations, Collections, Library, Favorites]);
    }

    #[test]
    fn deleting_a_space_returns_to_favorites() {
        let mut s = SidebarSettings::default();
        assert!(!s.delete_space(), "the default list stays");
        s.new_space();
        s.favorites.push(Favorite::Place { place: Place::Home });
        assert!(s.delete_space());
        assert_eq!(s.space, "");
        assert_eq!(s.favorites, seeds());
        assert!(s.spaces.is_empty());
        assert_eq!(s.space_names(), [""]);
    }

    #[test]
    fn spaces_persist_in_the_profile() {
        let root = temp("spaces-persist");
        let path = root.join("config.toml");
        let mut settings = Settings::default();
        let s = &mut settings.sidebar;
        s.new_space();
        s.favorites
            .push(Favorite::folder(VPath::local(root.join("Work"))));
        s.rename_space("Work").unwrap();
        s.new_space();
        settings.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let (loaded, dropped) = crate::settings::parse_lenient(&text).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(loaded.sidebar, settings.sidebar);
        let mut s = loaded.sidebar;
        assert_eq!(s.space, "Space 1");
        assert!(s.switch_to("Work"));
        assert_eq!(labels(&s), ["Work"]);
        assert!(s.switch_to(""));
        assert_eq!(s.favorites, seeds());
        // A config from before Spaces: the default list, no others.
        let old = "[sidebar]\n[[sidebar.favorites]]\nplace = \"home\"\n";
        let (old, _) = crate::settings::parse_lenient(old).unwrap();
        assert_eq!(old.sidebar.space, "");
        assert!(old.sidebar.spaces.is_empty());
        assert_eq!(labels(&old.sidebar), ["Home"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn section_order_drops_duplicates_and_appends_missing() {
        let mut s = SidebarSettings::default();
        assert_eq!(s.section_order(), Section::ALL);
        s.order = vec![Section::Tags, Section::Library, Section::Tags];
        use Section::*;
        assert_eq!(
            s.section_order(),
            [Tags, Library, Favorites, Locations, Collections, Bookmarks]
        );
    }

    #[test]
    fn moving_a_section_changes_the_order_and_stops_at_the_ends() {
        use Section::*;
        let mut s = SidebarSettings::default();
        s.move_section(Favorites, true, &Section::ALL);
        s.move_section(Tags, false, &Section::ALL);
        assert!(s.order.is_empty(), "nothing moves past an end");
        s.move_section(Library, true, &Section::ALL);
        assert_eq!(
            s.section_order(),
            [Favorites, Library, Locations, Collections, Bookmarks, Tags]
        );
        s.move_section(Favorites, false, &Section::ALL);
        assert_eq!(
            s.order,
            [Library, Favorites, Locations, Collections, Bookmarks, Tags]
        );
    }

    #[test]
    fn each_space_keeps_its_own_order_and_collapsed_sections() {
        use Section::*;
        let mut s = SidebarSettings::default();
        s.new_space();
        s.toggle(Locations);
        s.move_section(Library, true, &Section::ALL);
        let space1 = s.section_order();
        assert_eq!(space1[..3], [Favorites, Library, Locations]);
        assert!(s.switch_to(""));
        assert!(!s.is_hidden(Locations));
        assert_eq!(s.section_order(), Section::ALL);
        s.toggle(Tags);
        assert!(s.switch_to("Space 1"));
        assert!(s.is_hidden(Locations) && !s.is_hidden(Tags));
        assert_eq!(s.section_order(), space1);
        // A new Space starts with the default layout; deleting it shows the default
        // list's own.
        s.new_space();
        assert!(s.hidden.is_empty() && s.order.is_empty());
        s.toggle(Bookmarks);
        assert!(s.delete_space());
        assert_eq!(s.hidden, [Tags]);
        assert_eq!(s.section_order(), Section::ALL);
    }

    #[test]
    fn old_sidebar_config_without_order_or_space_layout_loads() {
        let text = "[sidebar]\nhidden = [\"tags\"]\nspace = \"Work\"\n\
                    [[sidebar.favorites]]\nplace = \"home\"\n\
                    [[sidebar.spaces]]\nname = \"\"\n\
                    [[sidebar.spaces.favorites]]\nplace = \"desktop\"\n";
        let (s, dropped) = crate::settings::parse_lenient(text).unwrap();
        assert!(dropped.is_empty());
        let mut s = s.sidebar;
        assert_eq!(s.section_order(), Section::ALL);
        assert_eq!(s.hidden, [Section::Tags]);
        assert!(s.switch_to(""));
        assert_eq!(labels(&s), ["Desktop"]);
        assert!(s.hidden.is_empty());
        assert_eq!(s.section_order(), Section::ALL);
    }

    #[test]
    fn only_folders_are_pinned_from_a_drop() {
        let dir = VPath::parse("mem://t/").unwrap();
        let a = crate::tab::test_entry(&dir, "a", keel_vfs::Kind::Dir, 0);
        let f = crate::tab::test_entry(&dir, "f.txt", keel_vfs::Kind::File, 5);
        let elsewhere = VPath::parse("mem://t/zz").unwrap();
        let picked = folders_in(
            &[a.clone(), f.clone()],
            &[f.path.clone(), a.path.clone(), elsewhere],
        );
        assert_eq!(picked, [a.path]);
    }
}
