//! **Duplicates**: files of the scan with the same bytes (size, then a hash of the first
//! 64 KiB, then of the whole file; files over 64 MiB are sampled when sparse hashing is on
//! and listed as probable duplicates). Works on any scan, in a library or not.
//!
//! **Keep this one** and **Hard-link the others here** first read every file of the group
//! whole again; then the window previews the operations through the library's plan flow
//! (the others go to the trash; with hard links, each is then made again as a hard link to
//! the kept file), each confirmed before it runs.

use super::{changed, counted, error_line, file_table, size_text, Export, Outcome, Worker};
use crate::a11y::Named;
use crate::i18n::tr;
use egui_extras::{Column, TableBuilder};
use keel_core::Op;
use keel_vfs::du::duplicates::{self, Algorithm, HashCache, Report};
use keel_vfs::du::{analysis::parse_size, Tree};
use keel_vfs::{LinkKind, VPath};
use std::path::PathBuf;
use std::sync::Arc;

/// What to do with a group once its files are read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Delete the others (to the trash).
    Keep,
    /// Replace the others with hard links to the kept file (same volume).
    HardLink,
}

pub struct State {
    pub algorithm: Algorithm,
    pub sparse: bool,
    /// Smallest file compared, as typed ("1 KB").
    pub min_size: String,
    /// The library's BLAKE3 ids of files in library sources, by path (the window fills it
    /// when the library is open); used instead of reading those files.
    pub library_hashes: Arc<HashCache>,
    seen: Option<Arc<Tree>>,
    job: Option<Worker<Report>>,
    report: Option<Report>,
    selected: usize,
    verify: Option<Worker<Vec<Op>>>,
    export: Export,
    error: String,
}

impl Default for State {
    fn default() -> Self {
        State {
            algorithm: Algorithm::Blake3,
            sparse: true,
            min_size: "1 KB".into(),
            library_hashes: Arc::default(),
            seen: None,
            job: None,
            report: None,
            selected: 0,
            verify: None,
            export: Export::default(),
            error: String::new(),
        }
    }
}

impl State {
    #[cfg(test)]
    pub fn report(&self) -> Option<&Report> {
        self.report.as_ref()
    }

    pub fn busy(&self) -> bool {
        self.job.is_some() || self.verify.is_some()
    }

    /// Starts finding duplicates in `tree` (the Find duplicates button).
    pub fn start(&mut self, ctx: &egui::Context, tree: &Arc<Tree>) {
        let min_size = match self.min_size.trim() {
            "" => 1,
            s => match parse_size(s) {
                Some(n) => n.max(1),
                None => {
                    self.error = tr("du_tabs.not_a_size").replace("{size}", s);
                    return;
                }
            },
        };
        let options = duplicates::Options {
            algorithm: self.algorithm,
            sparse: self.sparse,
            min_size,
            ..duplicates::Options::default()
        };
        // Started for this scan (a later change of scan drops it).
        self.seen = Some(tree.clone());
        let (tree, cache) = (tree.clone(), self.library_hashes.clone());
        self.error.clear();
        self.report = None;
        self.selected = 0;
        self.job = Some(Worker::spawn(ctx, "keel-du-duplicates", move |h| {
            Ok(duplicates::find(&tree, &options, &cache, &h))
        }));
    }
}

/// The operations for `action` on a group whose other files are `others`.
pub fn ops(action: Action, kept: &PathBuf, others: &[PathBuf]) -> Vec<Op> {
    let mut ops = vec![Op::Delete {
        paths: others.iter().map(VPath::local).collect(),
    }];
    if action == Action::HardLink {
        ops.extend(others.iter().map(|o| Op::Link {
            target: VPath::local(kept),
            link: VPath::local(o),
            kind: LinkKind::Hardlink,
        }));
    }
    ops
}

pub fn ui(ui: &mut egui::Ui, tree: &Arc<Tree>, state: &mut State) -> Option<Outcome> {
    let mut out = None;
    if changed(&mut state.seen, tree) {
        // Groups belong to the scan they were found in.
        state.job = None;
        state.verify = None;
        state.report = None;
    }
    ui.horizontal_wrapped(|ui| {
        let idle = !state.busy();
        let find = ui.add_enabled(idle, egui::Button::new(tr("du_tabs.find_duplicates")));
        if find.clicked() {
            state.start(ui.ctx(), tree);
        }
        ui.label(tr("du_tabs.hash"));
        egui::ComboBox::from_id_salt("du-dup-algorithm")
            .selected_text(state.algorithm.label())
            .show_ui(ui, |ui| {
                for a in Algorithm::ALL {
                    ui.selectable_value(&mut state.algorithm, a, a.label());
                }
            })
            .response
            .named(tr("du_tabs.hash_algorithm"));
        ui.checkbox(&mut state.sparse, tr("du_tabs.sample_large"))
            .on_hover_text(tr("du_tabs.sample_large_tip"));
        ui.label(tr("du_tabs.smallest_file"));
        let r = ui.add(egui::TextEdit::singleline(&mut state.min_size).desired_width(60.0));
        r.named(tr("du_tabs.smallest_file"));
    });
    if let Some(job) = &state.job {
        match job.poll() {
            None => job.progress(ui, tr("du_tabs.files_hashed")),
            Some(r) => {
                match r {
                    Ok(report) => state.report = Some(report),
                    Err(e) => state.error = format!("{e:#}"),
                }
                state.job = None;
            }
        }
    }
    if let Some(job) = &state.verify {
        match job.poll() {
            None => job.progress(ui, tr("du_tabs.files_read_again")),
            Some(r) => {
                match r {
                    Ok(ops) => out = Some(Outcome::Plans(ops)),
                    Err(e) => state.error = format!("{e:#}"),
                }
                state.verify = None;
            }
        }
    }
    error_line(ui, &state.error);
    let Some(report) = &state.report else {
        return out;
    };
    ui.horizontal_wrapped(|ui| {
        let probable = report.groups.iter().filter(|g| g.probable).count();
        let groups = counted(
            report.groups.len() as u64,
            "du_tabs.group_one",
            "du_tabs.groups",
        );
        let mut text = (tr("du_tabs.to_win_back").replace("{groups}", &groups))
            .replace("{size}", &size_text(report.reclaimable()));
        if probable > 0 {
            text += &tr("du_tabs.probable_n").replace("{n}", &probable.to_string());
        }
        if report.cancelled {
            text += tr("du_tabs.cancelled");
        }
        ui.strong(text);
        if !report.skipped.is_empty() {
            ui.label(
                tr("du_tabs.not_read_n")
                    .replace("{n}", &crate::library::count(report.skipped.len() as u64)),
            )
            .on_hover_text(skipped_text(report));
        }
        let idle = !state.export.busy();
        if ui
            .add_enabled(idle, egui::Button::new(tr("du_tabs.save_csv")))
            .clicked()
        {
            let r = report.clone();
            state
                .export
                .start(ui.ctx(), "duplicates.csv".into(), "CSV", "csv", move |w| {
                    Ok(duplicates::write_csv(&r, w)?)
                });
        }
        if ui
            .add_enabled(idle, egui::Button::new(tr("du_tabs.save_json")))
            .clicked()
        {
            let r = report.clone();
            state.export.start(
                ui.ctx(),
                "duplicates.json".into(),
                "JSON",
                "json",
                move |w| Ok(duplicates::write_json(&r, w)?),
            );
        }
    });
    state.export.ui(ui);
    if report.groups.is_empty() {
        ui.label(tr("du_tabs.no_duplicates"));
        return out;
    }
    state.selected = state.selected.min(report.groups.len() - 1);
    // The groups, then the selected group's files.
    let half = (ui.available_height() / 2.0).max(120.0);
    ui.push_id("du-dup-groups", |ui| {
        TableBuilder::new(ui)
            .striped(true)
            .max_scroll_height(half)
            .sense(egui::Sense::click())
            .column(Column::initial(60.0))
            .column(Column::initial(90.0))
            .column(Column::initial(100.0))
            .column(Column::initial(70.0))
            .column(Column::initial(140.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in [
                    tr("disk_usage.col_files"),
                    tr("du_tabs.each"),
                    tr("du_tabs.col_to_win_back"),
                    tr("du_tabs.type"),
                    tr("du_tabs.status"),
                    tr("disk_usage.col_name"),
                ] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, report.groups.len(), |mut row| {
                    let i = row.index();
                    let g = &report.groups[i];
                    row.set_selected(i == state.selected);
                    row.col(|ui| {
                        ui.label(g.files.len().to_string());
                    });
                    row.col(|ui| {
                        ui.label(size_text(g.bytes()));
                    });
                    row.col(|ui| {
                        ui.label(size_text(g.reclaimable()));
                    });
                    row.col(|ui| {
                        ui.label(g.files[0].extension.as_str());
                    });
                    row.col(|ui| {
                        if g.probable {
                            let warn = ui.visuals().warn_fg_color;
                            ui.colored_label(warn, tr("du_tabs.probable"))
                                .on_hover_text(tr("du_tabs.probable_tip"));
                        } else {
                            ui.label(
                                tr("du_tabs.same_hash").replace("{algorithm}", g.algorithm.label()),
                            );
                        }
                    });
                    row.col(|ui| {
                        let name = g.files[0]
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy();
                        ui.add(egui::Label::new(name).truncate());
                    });
                    if row
                        .response()
                        .named(&tr("du_tabs.group_n").replace("{n}", &(i + 1).to_string()))
                        .clicked()
                    {
                        state.selected = i;
                    }
                });
            });
    });
    ui.separator();
    let group = &report.groups[state.selected];
    let busy = state.busy();
    let mut act = None;
    let mut buttons = |ui: &mut egui::Ui, i: usize| {
        let keep = ui.add_enabled(!busy, egui::Button::new(tr("du_tabs.keep_this")).small());
        if keep.on_hover_text(tr("du_tabs.keep_tip")).clicked() {
            act = Some((i, Action::Keep));
        }
        let link = ui.add_enabled(
            !busy,
            egui::Button::new(tr("du_tabs.hard_link_others")).small(),
        );
        let tip = tr("du_tabs.hard_link_tip");
        if link.on_hover_text(tip).clicked() {
            act = Some((i, Action::HardLink));
        }
    };
    let picked = file_table(
        ui,
        "du-dup-files",
        &group.files,
        Some((tr("du_tabs.action"), &mut buttons)),
    );
    if let Some((keep, action)) = act {
        let g = group.clone();
        state.error.clear();
        state.verify = Some(Worker::spawn(ui.ctx(), "keel-du-verify", move |h| {
            let others = duplicates::verify(&g, keep, action == Action::HardLink, &h)?;
            Ok(ops(action, &g.files[keep].path, &others))
        }));
    }
    out.or(picked.map(Outcome::Select))
}

fn skipped_text(report: &Report) -> String {
    let mut lines: Vec<String> = (report.skipped.iter().take(20))
        .map(|s| format!("{}: {}", s.path.display(), s.reason))
        .collect();
    if report.skipped.len() > 20 {
        lines.push(tr("du_tabs.and_more").replace("{n}", &(report.skipped.len() - 20).to_string()));
    }
    lines.join("\n")
}
