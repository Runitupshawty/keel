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
    /// `base` canonicalized once, so the per-frame check does not touch the disk for it.
    base_real: Option<PathBuf>,
    from: String,
    /// The path Browse picked; `from` shows it lossily, so it is used while `from` is unedited.
    picked: Option<PathBuf>,
    /// The last checked `from` path and its verdict, so the disk is only asked when it changes.
    checked: Option<(PathBuf, bool)>,
    at: u32,
    pages: String,
}

impl InsertDialog {
    pub fn new(base: PathBuf) -> Self {
        Self {
            base_real: base.canonicalize().ok(),
            base,
            from: String::new(),
            picked: None,
            checked: None,
            at: 0,
            pages: String::new(),
        }
    }
}

/// The typed `text` as a path; a relative one is taken beside `base`, not in the process cwd.
fn resolve_from(base: &Path, text: &str) -> PathBuf {
    let typed = Path::new(text.trim());
    match base.parent() {
        Some(dir) if typed.is_relative() => dir.join(typed),
        _ => typed.to_path_buf(),
    }
}

/// The PDF to insert from: the picked path while the text still shows it, else the typed one.
fn from_path(d: &InsertDialog) -> Option<PathBuf> {
    if d.from.trim().is_empty() {
        return None;
    }
    match &d.picked {
        Some(p) if p.to_string_lossy() == d.from => Some(p.clone()),
        _ => Some(resolve_from(&d.base, &d.from)),
    }
}

/// `from` names an existing regular file ending in `.pdf` (any case) that is not `base_real`.
fn is_other_pdf(base_real: Option<&Path>, from: &Path) -> bool {
    from.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        && std::fs::metadata(from).is_ok_and(|m| m.is_file())
        && from.canonicalize().ok().as_deref() != base_real
}

/// [`is_other_pdf`] for the dialog's `from` path, asked again only when that path changes.
fn from_ok(d: &mut InsertDialog) -> bool {
    let Some(from) = from_path(d) else {
        return false;
    };
    match &d.checked {
        Some((p, ok)) if *p == from => *ok,
        _ => {
            let ok = is_other_pdf(d.base_real.as_deref(), &from);
            d.checked = Some((from, ok));
            ok
        }
    }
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
        if ui.text_edit_singleline(&mut d.from).changed() {
            d.picked = None;
        }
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
                d.picked = Some(path);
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
    let ready = from_ok(d) && pages_ok(d.pages.trim());
    let pages = d.pages.trim();
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.add_enabled(ready, egui::Button::new(tr("pdf_dialogs.insert")));
        crate::a11y::first_focus(&go);
        if let (true, Some(from)) = (go.clicked(), from_path(d)) {
            out = Some(Action::PdfInsertInto {
                base: d.base.clone(),
                from,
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
        "{}",
        tr("tool_jobs.not_local_pdf").replace("{path}", &base.display().to_string())
    );
    let dir = base.parent().context(tr("tool_jobs.no_folder"))?;
    let stem = cut_stem(
        &base
            .file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let out = reserve(dir, &stem, "pages inserted").with_context(|| {
        tr("tool_jobs.pdf_create_failed").replace("{dir}", &dir.display().to_string())
    })?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.writing").replace("{file}", &file),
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
                current: tr("tool_jobs.wrote").replace("{file}", &file),
                ..Progress::default()
            });
            Ok((out, count))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            let _ = std::fs::remove_file(&out);
            Err(e.context(tr("tool_jobs.write_failed").replace("{file}", &file)))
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

    /// A fresh dialog on `base` with `text` typed in; the check passes.
    fn text_ok(base: &Path, text: &str) -> bool {
        let mut d = InsertDialog::new(base.to_path_buf());
        d.from = text.into();
        from_ok(&mut d)
    }

    #[test]
    fn a_relative_from_name_resolves_beside_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let other = dir.path().join("other.pdf");
        for p in [&base, &other] {
            std::fs::write(p, b"x").unwrap();
        }
        assert_ne!(std::env::current_dir().ok().as_deref(), Some(dir.path()));
        let mut d = InsertDialog::new(base.clone());
        d.from = " other.pdf ".into();
        assert_eq!(from_path(&d), Some(other));
        assert!(from_ok(&mut d));
        d.from = "  ".into();
        assert_eq!(from_path(&d), None);
        assert!(!from_ok(&mut d));
    }

    #[test]
    fn a_picked_path_is_used_until_the_text_is_edited() {
        let mut d = InsertDialog::new(PathBuf::from("/a/x.pdf"));
        let picked = PathBuf::from("/b/picked.pdf");
        d.from = picked.to_string_lossy().into_owned();
        d.picked = Some(picked.clone());
        assert_eq!(from_path(&d), Some(picked));
        d.from = "typed.pdf".into();
        assert_eq!(from_path(&d), Some(PathBuf::from("/a/typed.pdf")));
    }

    #[cfg(unix)]
    #[test]
    fn a_picked_non_utf8_path_is_kept() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let picked = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9.pdf"));
        let mut d = InsertDialog::new(base);
        d.from = picked.to_string_lossy().into_owned();
        d.picked = Some(picked.clone());
        assert_eq!(from_path(&d), Some(picked));
    }

    #[test]
    fn from_check_is_cached_until_the_path_changes() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("x.pdf");
        let other = dir.path().join("other.pdf");
        let third = dir.path().join("third.pdf");
        for p in [&base, &other, &third] {
            std::fs::write(p, b"x").unwrap();
        }
        let mut d = InsertDialog::new(base);
        d.from = other.to_string_lossy().into_owned();
        assert!(from_ok(&mut d));
        std::fs::remove_file(&other).unwrap();
        assert!(from_ok(&mut d), "same path: the cached verdict");
        std::fs::remove_file(&third).unwrap();
        d.from = third.to_string_lossy().into_owned();
        assert!(!from_ok(&mut d), "new path: checked again");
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
        let ok = |p: &Path| text_ok(&base, &p.to_string_lossy());
        assert!(ok(&other), "an existing PDF, any case");
        assert!(!text_ok(&base, ""));
        assert!(!ok(&dir.path().join("missing.pdf")));
        assert!(!ok(&txt), "not a PDF");
        assert!(!ok(dir.path()), "a folder");
        assert!(!ok(&base), "the base itself");
        assert!(
            !ok(&dir.path().join(".").join("x.pdf")),
            "the base by another spelling"
        );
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
