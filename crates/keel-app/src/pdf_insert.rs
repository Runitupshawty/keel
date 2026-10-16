//! Insert pages… from the file list: another PDF's pages go into a copy of the selected PDF,
//! written as a new file beside it, so no existing file is ever replaced.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::is_pdf;
use crate::pdf_pages::{cut_stem, reserve};
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct InsertDialog {
    base: PathBuf,
    from: String,
    at: u32,
    pages: String,
}

impl InsertDialog {
    pub fn new(base: PathBuf) -> Self {
        Self {
            base,
            from: String::new(),
            at: 0,
            pages: String::new(),
        }
    }
}

/// `from` names an existing regular file ending in `.pdf` (any case) that is not `base`.
fn from_ok(base: &Path, from: &str) -> bool {
    let from = Path::new(from.trim());
    !from.as_os_str().is_empty()
        && from
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        && std::fs::metadata(from).is_ok_and(|m| m.is_file())
        && from.canonicalize().ok() != base.canonicalize().ok()
}

/// Only the form of the page list (`3,1-2,5`); the child checks it against the PDF.
fn pages_ok(pages: &str) -> bool {
    pages
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, ',' | '-' | ' '))
}

pub fn ui(ui: &mut egui::Ui, d: &mut InsertDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_dialogs.insert_title"));
    ui.label(d.base.file_name().unwrap_or_default().to_string_lossy());
    ui.horizontal(|ui| {
        ui.label(tr("pdf_dialogs.insert_from"));
        ui.text_edit_singleline(&mut d.from);
        if ui.button(tr("pdf_dialogs.browse")).clicked() {
            let picked = crate::platform::file_dialog(tr("pdf_dialogs.insert_from"), |f| {
                let f = f.add_filter(tr("pdf_dialogs.insert_filter"), &["pdf", "PDF"]);
                match d.base.parent() {
                    Some(dir) => f.set_directory(dir),
                    None => f,
                }
                .pick_file()
            });
            if let Some(path) = picked {
                d.from = path.to_string_lossy().into_owned();
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr("pdf_dialogs.insert_after"));
        ui.add(egui::DragValue::new(&mut d.at));
    });
    ui.weak(tr("pdf_dialogs.insert_after_note"));
    ui.horizontal(|ui| {
        ui.label(tr("pdf_dialogs.pages"));
        ui.add(egui::TextEdit::singleline(&mut d.pages).hint_text(tr("pdf_dialogs.insert_hint")));
    });
    ui.weak(tr("pdf_dialogs.pages_note"));
    let pages = d.pages.trim();
    let mut out = None;
    ui.horizontal(|ui| {
        let ready = from_ok(&d.base, &d.from) && pages_ok(pages);
        let go = ui.add_enabled(ready, egui::Button::new(tr("pdf_dialogs.insert")));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::PdfInsertInto {
                base: d.base.clone(),
                from: PathBuf::from(d.from.trim()),
                at: d.at,
                pages: (!pages.is_empty()).then(|| pages.to_owned()),
            });
        }
        *cancel |= ui.button(tr("pdf_dialogs.cancel")).clicked();
    });
    out
}

/// Inserts the `pages` of `from` (`"3,1-2"`; `None`: every page) after page `at` of `base` into
/// a new PDF beside `base`; the new file and its page count.
pub fn run(
    base: &Path,
    from: &Path,
    at: u32,
    pages: Option<&str>,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<(PathBuf, u32)> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    anyhow::ensure!(
        is_pdf(&VPath::local(base)),
        "Not a local PDF: {}",
        base.display()
    );
    let dir = base.parent().context("The PDF has no folder")?;
    let stem = cut_stem(
        &base
            .file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let out = reserve(dir, &stem, "pages inserted")
        .with_context(|| format!("Could not create a PDF in {}", dir.display()))?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: format!("Writing {file}"),
        ..Progress::default()
    });
    let partial = dir.join(format!(".{file}.keel-partial"));
    let result = keel_preview::insert_pages_cancellable(base, from, at, pages, &partial, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|count| {
            // Cancelled after the work finished: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            std::fs::rename(&partial, &out)?;
            Ok(count)
        });
    match result {
        Ok(count) => {
            report(Progress {
                total_items: 1,
                done_items: 1,
                current: format!("Wrote {file}"),
                ..Progress::default()
            });
            Ok((out, count))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            let _ = std::fs::remove_file(&out);
            Err(e.context(format!("Could not write {file}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(_: Progress) {}

    fn sample() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf")
    }

    /// Page count of `pdf`, by merging it alone into a scratch file.
    fn pages(pdf: &Path) -> Result<u32, String> {
        let scratch = tempfile::tempdir().unwrap();
        keel_preview::merge_pdfs(&[pdf.to_path_buf()], &scratch.path().join("count.pdf"))
    }

    /// pdfium bound from `target/deps` (scripts/fetch-deps), or false: the test is skipped.
    fn pdfium() -> bool {
        keel_preview::init_pdfium(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/deps"));
        match pages(&sample()) {
            Err(e) if e.contains("need pdfium") => {
                eprintln!("skipped: {e}");
                false
            }
            _ => true,
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn insert_writes_a_new_pdf_and_keeps_the_base() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let n = keel_preview::merge_pdfs(&[sample(), sample()], &base).unwrap();
        let from = dir.path().join("from.pdf");
        keel_preview::extract_pages(&sample(), "1", &from).unwrap();
        let before = std::fs::read(&base).unwrap();
        let cancel = AtomicBool::new(false);
        let (first, count) = run(&base, &from, 1, None, &quiet, &cancel).unwrap();
        assert_eq!(
            (first.clone(), count),
            (dir.path().join("x - pages inserted.pdf"), n + 1)
        );
        assert_eq!(pages(&first), Ok(n + 1));
        let (second, _) = run(&base, &from, 0, Some("1"), &quiet, &cancel).unwrap();
        assert_eq!(second, dir.path().join("x - pages inserted 2.pdf"));
        assert_eq!(std::fs::read(&base).unwrap(), before, "base unchanged");
        assert_eq!(
            names(dir.path()),
            [
                "from.pdf",
                "x - pages inserted 2.pdf",
                "x - pages inserted.pdf",
                "x.pdf"
            ]
        );
    }

    #[test]
    fn insert_refuses_a_bad_from_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let other = dir.path().join("Other.PDF");
        let txt = dir.path().join("x.txt");
        for p in [&base, &other, &txt] {
            std::fs::write(p, b"x").unwrap();
        }
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert!(from_ok(&base, &s(&other)), "an existing PDF, any case");
        assert!(!from_ok(&base, ""));
        assert!(!from_ok(&base, &s(&dir.path().join("missing.pdf"))));
        assert!(!from_ok(&base, &s(&txt)), "not a PDF");
        assert!(!from_ok(&base, &s(dir.path())), "a folder");
        assert!(!from_ok(&base, &s(&base)), "the base itself");
        let same = dir.path().join(".").join("x.pdf");
        assert!(!from_ok(&base, &s(&same)), "the base by another spelling");
        assert!(pages_ok("3,1-2, 5") && pages_ok(""));
        assert!(!pages_ok("all"));
    }

    #[test]
    fn a_cancelled_insert_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let from = dir.path().join("y.pdf");
        std::fs::copy(sample(), &base).unwrap();
        std::fs::copy(sample(), &from).unwrap();
        let cancel = AtomicBool::new(true);
        let error = run(&base, &from, 0, None, &quiet, &cancel).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf", "y.pdf"]);
    }

    #[test]
    fn insert_dialog_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut InsertDialog| {
                    super::ui(ui, d, &mut false);
                },
                InsertDialog::new(PathBuf::from("x.pdf")),
            );
            [
                "Insertar páginas",
                "Insertar páginas de:",
                "Examinar…",
                "Después de la página:",
                "Insertar",
                "Cancelar",
                "Insert pages",
            ]
            .map(|label| h.query_by_label(label).is_some())
        };
        let (t, f) = (true, false);
        assert_eq!(shows("es"), [t, t, t, t, t, t, f]);
        assert_eq!(shows("en"), [f, f, f, f, f, f, t]);
    }
}
