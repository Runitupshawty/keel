//! Compress (NTFS)… (Task 85, Windows): the dialog that picks the algorithm (or
//! uncompress), counts what it will touch on a worker, and starts the job
//! (`Jobs::compress`, `keel_vfs::compress`).

use crate::i18n::tr;
use crate::keys::Action;
use keel_vfs::compress::{Action as Do, Algorithm, Count};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the job gets.
#[derive(Clone, Debug, PartialEq)]
pub struct CompressStart {
    pub paths: Vec<PathBuf>,
    pub what: Do,
    pub recurse: bool,
    /// The preview's file count (the job's total).
    pub files: u64,
}

type Counted = Arc<Mutex<Option<Result<Count, String>>>>;

pub struct CompressDialog {
    pub paths: Vec<PathBuf>,
    pub what: Do,
    pub recurse: bool,
    any_folder: bool,
    /// The count for the current `recurse`, when it arrived.
    counted: Counted,
    /// Stops the count running (a new one starts when `recurse` changes).
    stop: Arc<AtomicBool>,
    counting_recurse: bool,
}

impl Drop for CompressDialog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl CompressDialog {
    /// The dialog for local `paths` (`dirs`: which are folders); counting starts now.
    pub fn new(paths: Vec<PathBuf>, dirs: &[bool], ctx: &egui::Context) -> Self {
        let mut d = Self {
            paths,
            what: Do::Compress(Algorithm::Lznt1),
            recurse: true,
            any_folder: dirs.iter().any(|d| *d),
            counted: Arc::default(),
            stop: Arc::new(AtomicBool::new(false)),
            counting_recurse: true,
        };
        d.count(ctx);
        d
    }

    fn count(&mut self, ctx: &egui::Context) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::new(AtomicBool::new(false));
        self.counted = Arc::default();
        self.counting_recurse = self.recurse;
        let (paths, recurse) = (self.paths.clone(), self.recurse);
        let (slot, stop, ctx) = (self.counted.clone(), self.stop.clone(), ctx.clone());
        crate::worker::spawn("keel-compress-count", move || {
            let result = keel_vfs::compress::count(&paths, recurse, &stop);
            if !stop.load(Ordering::Relaxed) {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(result.map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            }
        });
    }
}

/// The dialog body; Some(action) when it starts the job.
pub fn ui(ui: &mut egui::Ui, d: &mut CompressDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("compress_ui.title"));
    ui.label(match d.paths.as_slice() {
        [one] => format!("{}", one.display()),
        many => crate::i18n::items(many.len()),
    });
    ui.add_space(4.0);
    ui.radio_value(
        &mut d.what,
        Do::Compress(Algorithm::Lznt1),
        tr("compress_ui.lznt1"),
    )
    .on_hover_text(tr("compress_ui.lznt1_tip"));
    for alg in &Algorithm::ALL[1..] {
        let label = tr("compress_ui.compress_with").replace("{alg}", alg.label());
        ui.radio_value(&mut d.what, Do::Compress(*alg), label)
            .on_hover_text(match alg {
                Algorithm::Lzx => tr("compress_ui.lzx_tip"),
                _ => tr("compress_ui.wof_tip"),
            });
    }
    ui.radio_value(&mut d.what, Do::Uncompress, tr("compress_ui.uncompress"));
    if d.any_folder {
        ui.checkbox(&mut d.recurse, tr("compress_ui.subfolders"));
    }
    if d.recurse != d.counting_recurse {
        d.count(ui.ctx());
    }
    let counted = d.counted.lock().unwrap_or_else(|e| e.into_inner()).clone();
    ui.add_space(4.0);
    match &counted {
        None => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("compress_ui.counting"));
            });
        }
        Some(Ok(c)) => {
            let files = match c.files {
                1 => tr("compress_ui.file_one").to_owned(),
                n => tr("compress_ui.files").replace("{n}", &n.to_string()),
            };
            let folders = match c.folders {
                1 => tr("compress_ui.folder_one").to_owned(),
                n => tr("compress_ui.folders").replace("{n}", &n.to_string()),
            };
            ui.label(
                (tr("compress_ui.counted").replace("{files}", &files))
                    .replace(
                        "{size}",
                        &humansize::format_size(c.bytes, humansize::DECIMAL),
                    )
                    .replace("{folders}", &folders),
            );
        }
        Some(Err(e)) => {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }
    ui.weak(tr("compress_ui.note"));
    ui.add_space(8.0);
    let mut out = None;
    ui.horizontal(|ui| {
        let label = match d.what {
            Do::Uncompress => tr("compress_ui.uncompress"),
            Do::Compress(_) => tr("compress_ui.compress"),
        };
        let ready = matches!(counted, Some(Ok(_)));
        let go = ui.add_enabled(ready, egui::Button::new(label));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            if let Some(Ok(c)) = counted {
                out = Some(Action::CompressStart(Box::new(CompressStart {
                    paths: d.paths.clone(),
                    what: d.what,
                    recurse: d.recurse,
                    files: c.files,
                })));
            }
        }
        *cancel |= ui.button(tr("compress_ui.cancel")).clicked();
    });
    out
}

/// The toast when the job ends: what changed and the bytes saved.
pub fn summary(what: Do, r: &keel_vfs::compress::Report) -> String {
    use humansize::{format_size, DECIMAL};
    let files = match r.files {
        1 => tr("compress_result.file_one").to_owned(),
        n => tr("compress_result.files").replace("{n}", &n.to_string()),
    };
    let verb = match what {
        Do::Compress(alg) => (tr("compress_result.compressed").replace("{files}", &files))
            .replace("{alg}", alg.label()),
        Do::Uncompress => tr("compress_result.uncompressed").replace("{files}", &files),
    };
    let saved = r.saved();
    let sizes = (tr("compress_result.sizes").replace("{after}", &format_size(r.after, DECIMAL)))
        .replace("{before}", &format_size(r.before, DECIMAL));
    let change = if saved >= 0 {
        tr("compress_result.saved").replace("{size}", &format_size(saved as u64, DECIMAL))
    } else {
        tr("compress_result.more").replace("{size}", &format_size(saved.unsigned_abs(), DECIMAL))
    };
    let mut text = format!("{verb}: {sizes} ({change})");
    if r.skipped > 0 {
        text.push_str(&tr("compress_result.skipped").replace("{n}", &r.skipped.to_string()));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_and_convert_image_dialogs_speak_spanish() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![dir.path().join("a.png"), dir.path().join("b.png")];
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let compress =
                CompressDialog::new(paths.clone(), &[false, false], &egui::Context::default());
            let convert = crate::image_convert::ConvertDialog::new(paths.clone());
            let h = egui_kittest::Harness::new_ui_state(
                |ui, (c, v): &mut (CompressDialog, crate::image_convert::ConvertDialog)| {
                    super::ui(ui, c, &mut false);
                    crate::image_convert::ui(ui, v, &mut false);
                },
                (compress, convert),
            );
            let found = |label| h.query_by_label(label).is_some();
            (
                found("Comprimir (NTFS)"),
                found("Descomprimir"),
                found("Compress (NTFS)"),
                found("Convertir 2 elementos junto a los originales"),
                found("Convert image"),
            )
        };
        assert_eq!(shows("es"), (true, true, false, true, false));
        assert_eq!(shows("en"), (false, false, true, false, true));
    }

    #[test]
    fn the_summary_names_the_saving() {
        let r = keel_vfs::compress::Report {
            files: 3,
            skipped: 1,
            before: 3_000_000,
            after: 1_000_000,
            ..Default::default()
        };
        let s = summary(Do::Compress(Algorithm::Lzx), &r);
        assert!(s.starts_with("Compressed 3 files with LZX"), "{s}");
        assert!(s.contains("saved 2 MB"), "{s}");
        assert!(s.contains("1 left as they were"), "{s}");
        let back = keel_vfs::compress::Report {
            files: 1,
            before: 1_000_000,
            after: 2_000_000,
            ..Default::default()
        };
        assert!(summary(Do::Uncompress, &back).contains("1 MB more"));
    }

    /// The compress results, the WSL delete question and the filter checks in Spanish,
    /// then English again.
    #[test]
    fn download_and_wsl_texts_follow_the_language() {
        let r = keel_vfs::compress::Report {
            files: 3,
            skipped: 1,
            before: 3_000_000,
            after: 1_000_000,
            ..Default::default()
        };
        let back = keel_vfs::compress::Report {
            files: 1,
            before: 1_000_000,
            after: 2_000_000,
            ..Default::default()
        };
        let filter = |name: &str, search: &str| crate::search_filters::CustomFilter {
            name: name.into(),
            search: search.into(),
            ..Default::default()
        };
        let texts = || {
            [
                summary(Do::Compress(Algorithm::Lzx), &r),
                summary(Do::Uncompress, &back),
                crate::wsl::delete_text(2, "Ubuntu"),
                crate::search_filters::check(&filter(" x", ""), &[]).unwrap_err(),
                crate::search_filters::check(&filter("Mine", ""), &[filter("mine", "")])
                    .unwrap_err(),
                crate::search_filters::check(&filter("Mine", "a\nb"), &[]).unwrap_err(),
                tr("open_with_system.error").replace("{error}", "x"),
            ]
        };
        crate::i18n::set("es");
        let es = texts();
        crate::i18n::set("en");
        assert_eq!(
            es,
            [
                "Se comprimieron 3 archivos con LZX: 1 MB en disco, antes 3 MB (se ahorraron 2 MB); 1 se dejaron como estaban (sin ahorro, o no compatible aquí)",
                "Se descomprimieron 1 archivo: 2 MB en disco, antes 1 MB (1 MB más)",
                "¿Eliminar 2 elementos en Ubuntu (WSL) de forma permanente? Las carpetas de WSL no tienen Papelera de reciclaje; esto no se puede deshacer.",
                "El nombre no debe estar vacío, empezar o terminar con espacios, ni tener más de 100 caracteres",
                "Ya existe un filtro llamado \"Mine\"",
                "La búsqueda debe ser una sola línea de como máximo 2048 caracteres",
                "Abrir con: x",
            ]
        );
        assert_eq!(
            texts(),
            [
                "Compressed 3 files with LZX: 1 MB on disk, was 3 MB (saved 2 MB); 1 left as they were (no saving, or not supported here)",
                "Uncompressed 1 file: 2 MB on disk, was 1 MB (1 MB more)",
                "Delete 2 items in Ubuntu (WSL) permanently? WSL folders have no Recycle Bin; this cannot be undone.",
                "The name must not be empty, start or end with spaces, or be longer than 100 characters",
                "A filter named \"Mine\" exists already",
                "The search must be one line of at most 2048 characters",
                "Open with: x",
            ]
        );
    }
}
