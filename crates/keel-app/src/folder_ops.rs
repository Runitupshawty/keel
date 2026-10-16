//! The folder operation dialogs (Merge into…, Flatten, Organize by…, Attributes…, Create
//! link…): each picks what the operation needs and asks for its library plan, whose preview
//! dialog lists every change before anything runs (`LibCmd::Plan`). Set folder dates has
//! nothing to pick and goes straight to its preview.

use crate::a11y::Named as _;
use crate::i18n::tr;
use crate::keys::Action;
use crate::library::LibCmd;
use egui::Key;
use keel_core::{FolderOp, OnConflict, Op, OrganizeBy};
use keel_vfs::{Attributes, LinkKind, VPath};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Merge,
    Flatten,
    Organize,
    Attributes,
    Link,
    /// Remove empty folders (Task 85).
    RemoveEmpty,
    /// Set folder dates to the newest change below.
    FolderDates,
}

impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Kind::Merge => tr("folder_ops.title_merge"),
            Kind::Flatten => tr("folder_ops.title_flatten"),
            Kind::Organize => tr("folder_ops.title_organize"),
            Kind::Attributes => tr("folder_ops.title_attributes"),
            Kind::Link => tr("folder_ops.title_link"),
            Kind::RemoveEmpty => tr("folder_ops.title_remove_empty"),
            Kind::FolderDates => tr("folder_ops.title_folder_dates"),
        }
    }

    /// Whether it opens a dialog first (else its preview opens at once).
    pub fn asks(self) -> bool {
        self != Kind::FolderDates
    }
}

/// The palette entry of Set folder dates (English; `folder_ops.title_folder_dates` is the
/// dialog's).
pub const FOLDER_DATES: &str = "Set folder dates to the newest change below…";

pub struct FolderDialog {
    pub kind: Kind,
    /// Real paths: the selected folders (merge), the folder (flatten, organize), the items
    /// (attributes), the link's target (link).
    pub targets: Vec<VPath>,
    /// Merge: the target folder among `targets`.
    pub into: usize,
    pub by: OrganizeBy,
    pub conflict: OnConflict,
    /// Attributes as read when the dialog opened (None: they differ between the items),
    /// and as the checkboxes show them now.
    pub initial: Attributes,
    pub attrs: Attributes,
    /// Unix: the mode in octal.
    pub mode: String,
    pub link_kind: LinkKind,
    pub link_name: String,
    pub target_is_dir: bool,
    /// Windows: symbolic links can be made (Developer Mode or elevation).
    pub symlinks_ok: bool,
    pub error: Option<String>,
    /// Shown for the first time this frame: the Enter that opened it is not an answer.
    pub fresh: bool,
}

impl FolderDialog {
    /// The dialog for `targets` (real paths; their kinds in `dirs`), or why it cannot open.
    pub fn new(kind: Kind, targets: Vec<VPath>, dirs: &[bool]) -> Result<Self, String> {
        let locals = targets.iter().all(|t| t.to_local_path().is_some());
        let folders = dirs.iter().all(|d| *d);
        match kind {
            Kind::Merge if targets.len() < 2 || !folders => {
                return Err(tr("folder_ops.err_merge").into())
            }
            Kind::Flatten | Kind::Organize | Kind::RemoveEmpty | Kind::FolderDates
                if targets.len() != 1 || !folders =>
            {
                return Err(tr("folder_ops.err_one_folder")
                    .replace("{op}", kind.title().trim_end_matches('…')))
            }
            Kind::FolderDates if !locals => return Err(tr("folder_ops.err_dates_local").into()),
            Kind::Link if targets.len() != 1 => return Err(tr("folder_ops.err_link_one").into()),
            Kind::Attributes | Kind::Link if !locals => {
                return Err(tr("folder_ops.err_local").into())
            }
            _ => {}
        }
        let initial = match kind {
            Kind::Attributes => common_attributes(&targets),
            _ => Attributes::default(),
        };
        let target_is_dir = dirs.first().copied().unwrap_or(false);
        let link_kind = match (cfg!(windows), target_is_dir) {
            (false, _) => LinkKind::Symlink,
            (true, true) => LinkKind::Junction,
            (true, false) => LinkKind::Hardlink,
        };
        let link_name = targets
            .first()
            .map(|t| link_name(t.name(), target_is_dir))
            .unwrap_or_default();
        Ok(Self {
            kind,
            into: 0,
            by: OrganizeBy::Type,
            conflict: OnConflict::Skip,
            mode: initial.mode.map(|m| format!("{m:03o}")).unwrap_or_default(),
            attrs: initial,
            initial,
            link_kind,
            link_name,
            target_is_dir,
            symlinks_ok: kind != Kind::Link || keel_vfs::fsattr::symlinks_allowed(),
            error: None,
            fresh: true,
            targets,
        })
    }

    /// The operation to preview, or why not.
    pub fn op(&self) -> Result<Op, String> {
        let one = || self.targets[0].clone();
        Ok(match self.kind {
            Kind::Merge => Op::arrange(
                FolderOp::Merge {
                    folders: self.targets.clone(),
                    into: self.targets[self.into.min(self.targets.len() - 1)].clone(),
                },
                self.conflict,
            ),
            Kind::Flatten => Op::arrange(FolderOp::Flatten { folder: one() }, self.conflict),
            Kind::RemoveEmpty => {
                Op::arrange(FolderOp::RemoveEmpty { folder: one() }, OnConflict::Skip)
            }
            Kind::Organize => Op::arrange(
                FolderOp::Organize {
                    folder: one(),
                    by: self.by,
                },
                self.conflict,
            ),
            Kind::Attributes => Op::SetAttributes {
                paths: self.targets.clone(),
                attrs: self.changed()?,
            },
            Kind::Link => {
                let name = self.link_name.trim();
                if let Some(why) = crate::dialogs::invalid_name(name) {
                    return Err(why);
                }
                let dir = one().parent().ok_or(tr("folder_ops.err_no_folder"))?;
                Op::Link {
                    target: one(),
                    link: dir.join(name),
                    kind: self.link_kind,
                }
            }
            Kind::FolderDates => Op::folder_dates(one()),
        })
    }

    /// The attributes the user changed (what was mixed and left alone stays as it is).
    fn changed(&self) -> Result<Attributes, String> {
        let pick = |now: Option<bool>, was: Option<bool>| now.filter(|_| now != was);
        let mode = match self.mode.trim() {
            "" => None,
            m => Some(
                u32::from_str_radix(m, 8)
                    .ok()
                    .filter(|m| *m <= 0o777)
                    .ok_or_else(|| tr("folder_ops.err_mode").replace("{mode}", m))?,
            ),
        };
        let a = Attributes {
            hidden: pick(self.attrs.hidden, self.initial.hidden),
            readonly: pick(self.attrs.readonly, self.initial.readonly),
            mode: mode.filter(|m| Some(*m) != self.initial.mode),
        };
        if a.is_empty() {
            return Err(tr("folder_ops.nothing_changed").into());
        }
        Ok(a)
    }
}

/// "Photos - link", "notes - link.txt".
fn link_name(name: &str, dir: bool) -> String {
    match name.rfind('.').filter(|i| *i > 0 && !dir) {
        Some(i) => format!("{} - link{}", &name[..i], &name[i..]),
        None => format!("{name} - link"),
    }
}

/// The attributes all of `paths` share (None where they differ or cannot be read).
fn common_attributes(paths: &[VPath]) -> Attributes {
    let read: Vec<Attributes> = paths
        .iter()
        .map(|p| {
            p.to_local_path()
                .and_then(|l| keel_vfs::fsattr::attributes(&l).ok())
                .unwrap_or_default()
        })
        .collect();
    let same = |f: fn(&Attributes) -> Option<bool>| {
        let first = read.first().and_then(f);
        read.iter()
            .all(|a| f(a) == first)
            .then_some(first)
            .flatten()
    };
    let mode = read.first().and_then(|a| a.mode);
    Attributes {
        hidden: same(|a| a.hidden),
        readonly: same(|a| a.readonly),
        mode: read
            .iter()
            .all(|a| a.mode == mode)
            .then_some(mode)
            .flatten(),
    }
}

/// A checkbox for an attribute that may be mixed (None: shown indeterminate; a click sets
/// it on).
fn tri(ui: &mut egui::Ui, value: &mut Option<bool>, label: &str) {
    let mut on = value.unwrap_or(false);
    let r = ui.add(egui::Checkbox::new(&mut on, label).indeterminate(value.is_none()));
    if r.changed() {
        *value = Some(on);
    }
}

fn conflict_choice(ui: &mut egui::Ui, c: &mut OnConflict) {
    ui.label(tr("folder_ops.conflict"));
    ui.horizontal(|ui| {
        for (text, rule) in [
            (tr("folder_ops.skip"), OnConflict::Skip),
            (tr("folder_ops.keep_both"), OnConflict::RenameNew),
            (tr("folder_ops.overwrite"), OnConflict::Overwrite),
        ] {
            ui.radio_value(c, rule, text);
        }
    });
}

/// The dialog body; Some(action) when it asks for the preview.
pub fn ui(ui: &mut egui::Ui, d: &mut FolderDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(d.kind.title().trim_end_matches('…'));
    ui.add_space(4.0);
    let one = d.targets[0].display();
    match d.kind {
        Kind::Merge => {
            ui.label(tr("folder_ops.merge_into"));
            for (i, t) in d.targets.iter().enumerate() {
                ui.radio_value(&mut d.into, i, t.name());
            }
            ui.weak(tr("folder_ops.merge_hint"));
            conflict_choice(ui, &mut d.conflict);
        }
        Kind::Flatten => {
            ui.label(tr("folder_ops.flatten_text").replace("{folder}", &one));
            conflict_choice(ui, &mut d.conflict);
        }
        Kind::RemoveEmpty => {
            let local = d
                .targets
                .first()
                .is_some_and(|t| t.to_local_path().is_some());
            ui.label(if local {
                tr("folder_ops.remove_empty_local")
                    .replace("{folder}", &one)
                    .replace("{trash}", keel_vfs::trashbin::label())
            } else {
                tr("folder_ops.remove_empty_remote").replace("{folder}", &one)
            });
        }
        Kind::Organize => {
            ui.label(tr("folder_ops.organize_text").replace("{folder}", &one));
            ui.horizontal(|ui| {
                ui.radio_value(&mut d.by, OrganizeBy::Type, tr("folder_ops.by_type"))
                    .on_hover_text(tr("folder_ops.by_type_tip"));
                ui.radio_value(&mut d.by, OrganizeBy::Year, tr("folder_ops.by_year"));
                ui.radio_value(&mut d.by, OrganizeBy::Month, tr("folder_ops.by_month"));
            });
            conflict_choice(ui, &mut d.conflict);
        }
        Kind::Attributes => {
            ui.label(match d.targets.len() {
                1 => tr("folder_ops.for_one").replace("{item}", &one),
                n => tr("folder_ops.for_n").replace("{n}", &n.to_string()),
            });
            if cfg!(any(windows, target_os = "macos")) {
                tri(ui, &mut d.attrs.hidden, tr("folder_ops.hidden"));
            }
            tri(ui, &mut d.attrs.readonly, tr("folder_ops.readonly"));
            if cfg!(unix) {
                ui.horizontal(|ui| {
                    ui.label(tr("folder_ops.mode"));
                    let r = ui.add(egui::TextEdit::singleline(&mut d.mode).desired_width(60.0));
                    r.named(tr("folder_ops.mode"));
                });
            }
        }
        Kind::Link => {
            ui.label(tr("folder_ops.link_text").replace("{target}", &one));
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut d.link_kind,
                    LinkKind::Symlink,
                    tr("folder_ops.symlink"),
                );
                if cfg!(windows) && d.target_is_dir {
                    ui.radio_value(
                        &mut d.link_kind,
                        LinkKind::Junction,
                        tr("folder_ops.junction"),
                    );
                }
                if !d.target_is_dir {
                    ui.radio_value(
                        &mut d.link_kind,
                        LinkKind::Hardlink,
                        tr("folder_ops.hardlink"),
                    );
                }
            });
            if d.link_kind == LinkKind::Symlink && !d.symlinks_ok {
                ui.colored_label(ui.visuals().warn_fg_color, tr("folder_ops.symlink_warning"));
                let (text, kind) = match d.target_is_dir {
                    true => (tr("folder_ops.junction_instead"), LinkKind::Junction),
                    false => (tr("folder_ops.hardlink_instead"), LinkKind::Hardlink),
                };
                if ui.button(text).clicked() {
                    d.link_kind = kind;
                }
            }
            ui.horizontal(|ui| {
                ui.label(tr("folder_ops.name"));
                let r = ui.add(egui::TextEdit::singleline(&mut d.link_name).desired_width(240.0));
                r.named(tr("folder_ops.link_name"));
            });
        }
        // Not shown: it previews at once (`Kind::asks`).
        Kind::FolderDates => {
            ui.label(tr("folder_ops.dates_text").replace("{folder}", &one));
        }
    }
    if let Some(e) = &d.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    ui.add_space(8.0);
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("folder_ops.preview"));
        crate::a11y::first_focus(&go);
        let enter = !std::mem::take(&mut d.fresh) && ui.input(|i| i.key_pressed(Key::Enter));
        if go.clicked() || enter {
            match d.op() {
                Ok(op) => out = Some(Action::Library(LibCmd::Plan(op))),
                Err(e) => d.error = Some(e),
            }
        }
        *cancel |= ui.button(tr("folder_ops.cancel")).clicked();
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> VPath {
        VPath::local(s)
    }

    #[test]
    fn dialogs_check_the_selection_and_build_their_plans() {
        let dirs = vec![v("/d/a"), v("/d/b")];
        assert!(FolderDialog::new(Kind::Merge, vec![v("/d/a")], &[true]).is_err());
        assert!(FolderDialog::new(Kind::Merge, dirs.clone(), &[true, false]).is_err());
        let mut d = FolderDialog::new(Kind::Merge, dirs.clone(), &[true, true]).unwrap();
        d.into = 1;
        d.conflict = OnConflict::RenameNew;
        assert_eq!(
            d.op(),
            Ok(Op::arrange(
                FolderOp::Merge {
                    folders: dirs.clone(),
                    into: v("/d/b"),
                },
                OnConflict::RenameNew
            ))
        );
        assert!(FolderDialog::new(Kind::Flatten, dirs, &[true, true]).is_err());
        let mut d = FolderDialog::new(Kind::Organize, vec![v("/d/a")], &[true]).unwrap();
        d.by = OrganizeBy::Month;
        assert!(matches!(
            d.op(),
            Ok(Op::Arrange {
                what: FolderOp::Organize {
                    by: OrganizeBy::Month,
                    ..
                },
                ..
            })
        ));
        assert!(FolderDialog::new(Kind::Link, vec![v("/d/a"), v("/d/b")], &[true, true]).is_err());
        let d = FolderDialog::new(Kind::Link, vec![v("/d/notes.txt")], &[false]).unwrap();
        assert_eq!(d.link_name, "notes - link.txt");
        let Ok(Op::Link { link, kind, .. }) = d.op() else {
            panic!("a link");
        };
        assert_eq!(link, v("/d/notes - link.txt"));
        assert_eq!(
            kind,
            if cfg!(windows) {
                LinkKind::Hardlink
            } else {
                LinkKind::Symlink
            }
        );
        assert!(FolderDialog::new(
            Kind::Attributes,
            vec![VPath::parse("sftp://h/x").unwrap()],
            &[false]
        )
        .is_err());
        let d = FolderDialog::new(Kind::FolderDates, vec![v("/d/a")], &[true]).unwrap();
        assert!(!d.kind.asks());
        assert_eq!(d.op(), Ok(Op::folder_dates(v("/d/a"))));
        let two = FolderDialog::new(Kind::FolderDates, vec![v("/d/a"), v("/d/b")], &[true, true]);
        assert_eq!(
            two.err().as_deref(),
            Some("Set folder dates to the newest change below works on one folder")
        );
        assert!(FolderDialog::new(Kind::FolderDates, vec![v("/d/f.txt")], &[false]).is_err());
        let remote = VPath::parse("sftp://h/x").unwrap();
        assert!(FolderDialog::new(Kind::FolderDates, vec![remote], &[true]).is_err());
    }

    #[test]
    fn folder_dialog_titles_follow_the_language() {
        crate::i18n::set("es");
        assert_eq!(Kind::Merge.title(), "Combinar en…");
        let err = FolderDialog::new(Kind::Flatten, vec![v("/d/a"), v("/d/b")], &[true, true]);
        assert_eq!(
            err.err().as_deref(),
            Some("Aplanar funciona sobre una sola carpeta")
        );
        crate::i18n::set("en");
        assert_eq!(Kind::Merge.title(), "Merge into…");
    }

    #[test]
    fn attributes_send_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let ro = Attributes {
            readonly: Some(true),
            ..Attributes::default()
        };
        keel_vfs::fsattr::set_attributes(&b, &ro).unwrap();
        let paths = vec![VPath::local(&a), VPath::local(&b)];
        let mut d = FolderDialog::new(Kind::Attributes, paths, &[false, false]).unwrap();
        assert_eq!(d.initial.readonly, None, "mixed");
        assert_eq!(d.op(), Err("Nothing changed".into()));
        d.attrs.readonly = Some(false);
        let Ok(Op::SetAttributes { attrs, .. }) = d.op() else {
            panic!("attributes");
        };
        assert_eq!(
            attrs,
            Attributes {
                readonly: Some(false),
                ..Attributes::default()
            }
        );
        if cfg!(unix) {
            d.mode = "9".into();
            assert!(d.op().is_err());
        }
        keel_vfs::fsattr::set_attributes(
            &b,
            &Attributes {
                readonly: Some(false),
                ..Attributes::default()
            },
        )
        .unwrap();
    }
}
