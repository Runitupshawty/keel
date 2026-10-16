//! **Search**: items of the scan by name (substring or regular expression), size, type,
//! extension and owner, with the results' totals.

use super::{changed, counted, error_line, file_table, size_text, Outcome, SizeFields, Worker};
use crate::a11y::Named;
use crate::i18n::tr;
use keel_vfs::du::analysis::FileRow;
use keel_vfs::du::search::{search, ItemType, Query, Results};
use keel_vfs::du::{permissions, NodeId, Tree};
use std::collections::HashMap;
use std::sync::Arc;

/// Rows the table shows at most (the totals cover every result).
pub const SHOWN: usize = 10_000;

#[derive(Default)]
pub struct State {
    pub name: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub kind: ItemType,
    /// "jpg, png".
    pub extensions: String,
    pub owner: String,
    pub size: SizeFields,
    seen: Option<Arc<Tree>>,
    owners: HashMap<NodeId, String>,
    owner_job: Option<Worker<permissions::Report>>,
    results: Results,
    rows: Vec<FileRow>,
    error: String,
}

impl State {
    /// Files of one extension (the file types list's double-click).
    pub fn for_extension(ext: &str) -> Self {
        State {
            kind: ItemType::File,
            extensions: ext.to_owned(),
            ..State::default()
        }
    }

    #[cfg(test)]
    pub fn results(&self) -> &Results {
        &self.results
    }

    fn query(&self) -> Result<Query, String> {
        Ok(Query {
            name: self.name.clone(),
            regex: self.regex,
            case_sensitive: self.case_sensitive,
            size: self.size.range()?,
            kind: self.kind,
            extensions: Query::parse_extensions(&self.extensions),
            owner: self.owner.clone(),
        })
    }

    /// Searches `tree` with the current fields.
    pub fn apply(&mut self, tree: &Tree) {
        let result = (self.query())
            .and_then(|q| search(tree, &q, &self.owners).map_err(|e| format!("{e:#}")));
        match result {
            Ok(r) => {
                self.rows = (r.nodes.iter().take(SHOWN))
                    .filter_map(|&id| FileRow::from_tree(tree, id))
                    .collect();
                self.results = r;
                self.error.clear();
            }
            Err(e) => {
                self.results = Results::default();
                self.rows.clear();
                self.error = e;
            }
        }
    }
}

pub fn ui(ui: &mut egui::Ui, tree: &Arc<Tree>, state: &mut State) -> Option<Outcome> {
    let mut apply = false;
    if changed(&mut state.seen, tree) {
        // Owners belong to the scan they were read for.
        state.owners.clear();
        state.owner_job = None;
        apply = true;
    }
    let enter =
        |r: &egui::Response| r.lost_focus() && r.ctx.input(|i| i.key_pressed(egui::Key::Enter));
    ui.horizontal_wrapped(|ui| {
        ui.label(tr("disk_usage.col_name"));
        let hint = tr(if state.regex {
            "du_tabs.regex_hint"
        } else {
            "du_tabs.name_hint"
        });
        let r = ui.add(
            egui::TextEdit::singleline(&mut state.name)
                .desired_width(200.0)
                .hint_text(hint),
        );
        apply |= enter(&r.named(tr("disk_usage.col_name")));
        apply |= ui.checkbox(&mut state.regex, tr("du_tabs.regex")).changed();
        apply |= ui
            .checkbox(&mut state.case_sensitive, tr("du_tabs.match_case"))
            .changed();
    });
    ui.horizontal_wrapped(|ui| {
        for (kind, label) in [
            (ItemType::Any, "du_tabs.everything"),
            (ItemType::File, "disk_usage.col_files"),
            (ItemType::Folder, "disk_usage.col_folders"),
            (ItemType::Link, "du_tabs.links"),
        ] {
            apply |= (ui.selectable_value(&mut state.kind, kind, tr(label))).changed();
        }
        ui.separator();
        ui.label(tr("du_tabs.extensions"));
        let r = ui.add(
            egui::TextEdit::singleline(&mut state.extensions)
                .desired_width(90.0)
                .hint_text("jpg, png"),
        );
        apply |= enter(&r.named(tr("du_tabs.extensions")));
    });
    ui.horizontal_wrapped(|ui| {
        let (_, submitted) = state.size.ui(ui);
        apply |= submitted;
        ui.separator();
        ui.label(tr("disk_usage.col_owner"));
        let r = ui.add(
            egui::TextEdit::singleline(&mut state.owner)
                .desired_width(120.0)
                .hint_text(tr("du_tabs.owner_hint")),
        );
        apply |= enter(&r.named(tr("disk_usage.col_owner")));
        let loading = state.owner_job.is_some();
        let label = tr(if state.owners.is_empty() {
            "du_tabs.read_owners"
        } else {
            "du_tabs.read_owners_again"
        });
        let b = ui.add_enabled(!loading, egui::Button::new(label));
        let b = b.on_hover_text(tr("du_tabs.read_owners_tip"));
        if b.clicked() {
            let tree = tree.clone();
            state.owner_job = Some(Worker::spawn(ui.ctx(), "keel-du-owners", move |h| {
                Ok(permissions::scan(&tree, true, &h))
            }));
        }
        if ui.button(tr("du_tabs.search")).clicked() {
            apply = true;
        }
    });
    if let Some(job) = &state.owner_job {
        match job.poll() {
            None => job.progress(ui, tr("du_tabs.items_read")),
            Some(r) => {
                match r {
                    Ok(report) => {
                        state.owners = report.owners();
                        apply = true;
                    }
                    Err(e) => state.error = format!("{e:#}"),
                }
                state.owner_job = None;
            }
        }
    }
    if apply {
        state.apply(tree);
    }
    error_line(ui, &state.error);
    let r = &state.results;
    let mut summary = format!(
        "{} · {} · {} · {}",
        counted(
            r.nodes.len() as u64,
            "du_tabs.result_one",
            "du_tabs.results"
        ),
        counted(r.files, "du_tabs.file_one", "du_tabs.files"),
        counted(r.folders, "du_tabs.folder_one", "du_tabs.folders"),
        (tr("du_tabs.size_and_on_disk").replace("{size}", &size_text(r.bytes)))
            .replace("{on_disk}", &size_text(r.allocated)),
    );
    if r.owners_unknown > 0 {
        summary +=
            &tr("du_tabs.no_owner_n").replace("{n}", &crate::library::count(r.owners_unknown));
    }
    ui.label(summary);
    if r.nodes.len() > SHOWN {
        ui.weak(tr("du_tabs.showing_first").replace("{n}", &crate::library::count(SHOWN as u64)));
    }
    file_table(ui, "du-search", &state.rows, None).map(Outcome::Select)
}
