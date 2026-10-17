//! Rotate, remove, extract, number or stamp text on a PDF's pages from the file list: the result is a new PDF beside the
//! source, so no existing file is ever replaced.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::is_pdf;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// What the dialog does to the listed pages: turn them clockwise by 90, 180 or 270 degrees,
/// leave them out, keep only them, in the order typed, number them starting at the given
/// number, or stamp `text` on them at `at` (`top`, `center` or `bottom`) in `size` points.
#[derive(Clone, Debug, PartialEq)]
pub enum PageOp {
    Rotate(u32),
    Remove,
    Extract,
    Number(u32),
    Stamp {
        text: String,
        at: &'static str,
        size: u32,
    },
}

pub struct PagesDialog {
    src: PathBuf,
    op: PageOp,
    pages: String,
    /// Number's first number, as typed.
    start: String,
    /// Stamp's text, position and size, as typed.
    text: String,
    at: &'static str,
    size: String,
}

impl PagesDialog {
    pub fn new(src: PathBuf, op: PageOp) -> Self {
        Self {
            src,
            op,
            pages: String::new(),
            start: "1".into(),
            text: String::new(),
            at: "bottom",
            size: "12".into(),
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut PagesDialog, cancel: &mut bool) -> Option<Action> {
    // Remove and Extract need the pages listed; Rotate, Number and Stamp may take every page.
    let needs_pages = matches!(d.op, PageOp::Remove | PageOp::Extract);
    ui.strong(tr(match d.op {
        PageOp::Rotate(_) => "pdf_dialogs.rotate_title",
        PageOp::Remove => "pdf_dialogs.remove_title",
        PageOp::Extract => "pdf_dialogs.extract_title",
        PageOp::Number(_) => "pdf_dialogs.number_title",
        PageOp::Stamp { .. } => "pdf_dialogs.stamp_title",
    }));
    ui.label(d.src.file_name().unwrap_or_default().to_string_lossy());
    if matches!(d.op, PageOp::Rotate(_)) {
        ui.horizontal(|ui| {
            ui.label(tr("pdf_dialogs.turn"));
            for degrees in [90, 180, 270] {
                ui.radio_value(&mut d.op, PageOp::Rotate(degrees), format!("{degrees}°"));
            }
        });
    }
    // Some(n) when the first number is valid; Rotate, Remove and Extract have none to check.
    let start = match d.op {
        PageOp::Number(_) => {
            ui.horizontal(|ui| {
                ui.label(tr("pdf_dialogs.first_number"));
                ui.add(egui::TextEdit::singleline(&mut d.start).desired_width(60.0));
            });
            let n = d.start.trim().parse::<u32>().ok().filter(|n| *n >= 1);
            if n.is_none() {
                ui.weak(tr("pdf_dialogs.first_number_note"));
            }
            n
        }
        PageOp::Stamp { .. } => {
            ui.horizontal(|ui| {
                ui.label(tr("pdf_dialogs.stamp_text"));
                ui.text_edit_singleline(&mut d.text);
            });
            let problem = keel_preview::stamp_text_problem(&d.text);
            match problem {
                None => {}
                Some(keel_preview::StampTextProblem::Empty) => {
                    ui.weak(tr("pdf_dialogs.stamp_text_empty"));
                }
                Some(keel_preview::StampTextProblem::TooLong) => {
                    ui.weak(tr("pdf_dialogs.stamp_text_long"));
                }
                Some(keel_preview::StampTextProblem::Undrawable(c)) => {
                    let note = tr("pdf_dialogs.stamp_text_undrawable");
                    ui.weak(note.replace("{char}", &c.to_string()));
                }
            }
            ui.horizontal(|ui| {
                ui.label(tr("pdf_dialogs.stamp_at"));
                for (at, key) in [
                    ("top", "pdf_dialogs.stamp_top"),
                    ("center", "pdf_dialogs.stamp_center"),
                    ("bottom", "pdf_dialogs.stamp_bottom"),
                ] {
                    ui.radio_value(&mut d.at, at, tr(key));
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("pdf_dialogs.stamp_size"));
                ui.add(egui::TextEdit::singleline(&mut d.size).desired_width(60.0));
            });
            let size = d.size.trim().parse::<u32>().ok();
            let size = size.filter(|n| (4..=200).contains(n));
            if size.is_none() {
                ui.weak(tr("pdf_dialogs.stamp_size_note"));
            }
            size.filter(|_| problem.is_none())
        }
        _ => Some(0),
    };
    ui.horizontal(|ui| {
        ui.label(tr("pdf_dialogs.pages"));
        let hint = match d.op {
            PageOp::Rotate(_) => tr("pdf_dialogs.rotate_hint"),
            PageOp::Remove => "1-3,5,7-",
            PageOp::Extract => tr("pdf_dialogs.extract_hint"),
            PageOp::Number(_) | PageOp::Stamp { .. } => tr("pdf_dialogs.number_hint"),
        };
        ui.add(egui::TextEdit::singleline(&mut d.pages).hint_text(hint));
    });
    ui.weak(tr("pdf_dialogs.pages_note"));
    let pages = d.pages.trim();
    let mut out = None;
    ui.horizontal(|ui| {
        let label = tr(match d.op {
            PageOp::Rotate(_) => "pdf_dialogs.rotate",
            PageOp::Remove => "pdf_dialogs.remove",
            PageOp::Extract => "pdf_dialogs.extract",
            PageOp::Number(_) => "pdf_dialogs.number",
            PageOp::Stamp { .. } => "pdf_dialogs.stamp",
        });
        // The page list itself is checked by the child (parse_ranges).
        let ready = (!needs_pages || !pages.is_empty()) && start.is_some();
        let go = ui.add_enabled(ready, egui::Button::new(label));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::PdfPagesInto {
                src: d.src.clone(),
                op: match (&d.op, start) {
                    (PageOp::Number(_), Some(n)) => PageOp::Number(n),
                    (PageOp::Stamp { .. }, Some(size)) => PageOp::Stamp {
                        text: d.text.trim().to_owned(),
                        at: d.at,
                        size,
                    },
                    (op, _) => op.clone(),
                },
                pages: (!pages.is_empty()).then(|| pages.to_owned()),
            });
        }
        *cancel |= ui.button(tr("pdf_dialogs.cancel")).clicked();
    });
    out
}

/// `stem` cut on a char boundary so the longest temp name, `.keel-partial-.<stem> - extracted
/// pages NN.pdf.keel-partial` (53 bytes besides the stem), fits a 255-byte file name.
pub(crate) fn cut_stem(stem: &str) -> String {
    let mut end = stem.len().min(255 - 53);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem[..end].to_owned()
}

/// Creates the first free `<stem> - <tag>.pdf`, `<stem> - <tag> 2.pdf`… in `dir` with
/// `create_new`, so no existing file is ever chosen; the empty file is ours to replace.
pub(crate) fn reserve(dir: &Path, stem: &str, tag: &str) -> std::io::Result<PathBuf> {
    for number in 1.. {
        let p = match number {
            1 => dir.join(format!("{stem} - {tag}.pdf")),
            n => dir.join(format!("{stem} - {tag} {n}.pdf")),
        };
        match std::fs::File::create_new(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("unbounded names")
}

/// Rotates, removes, extracts, numbers or stamps the `pages` (`"1-3,5,7-"`; `None`: every page,
/// rotate, number and stamp only) of `src` into a new PDF beside it; the new file and the count
/// (pages turned, pages left, pages extracted, pages numbered or pages stamped).
pub fn run(
    src: &Path,
    op: PageOp,
    pages: Option<&str>,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<(PathBuf, u32)> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    anyhow::ensure!(
        is_pdf(&VPath::local(src)),
        "{}",
        tr("tool_jobs.not_local_pdf").replace("{path}", &src.display().to_string())
    );
    anyhow::ensure!(
        op != PageOp::Remove || pages.is_some(),
        "{}",
        tr("tool_jobs.pages_to_remove")
    );
    anyhow::ensure!(
        op != PageOp::Extract || pages.is_some(),
        "{}",
        tr("tool_jobs.pages_to_extract")
    );
    let dir = src.parent().context(tr("tool_jobs.no_folder"))?;
    let stem = cut_stem(
        &src.file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let tag = match op {
        PageOp::Rotate(_) => "rotated",
        PageOp::Remove => "pages removed",
        PageOp::Extract => "extracted pages",
        PageOp::Number(_) => "numbered",
        PageOp::Stamp { .. } => "stamped",
    };
    let out = reserve(dir, &stem, tag).with_context(|| {
        tr("tool_jobs.pdf_create_failed").replace("{dir}", &dir.display().to_string())
    })?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.writing").replace("{file}", &file),
        ..Progress::default()
    });
    let partial = dir.join(format!(".{file}.keel-partial"));
    let result = match op {
        PageOp::Rotate(degrees) => {
            keel_preview::rotate_pdf_cancellable(src, pages, degrees, &partial, cancel)
        }
        PageOp::Remove => {
            keel_preview::remove_pages_cancellable(src, pages.unwrap_or_default(), &partial, cancel)
        }
        PageOp::Extract => keel_preview::extract_pages_cancellable(
            src,
            pages.unwrap_or_default(),
            &partial,
            cancel,
        ),
        PageOp::Number(start) => {
            keel_preview::number_pages_cancellable(src, pages, start, &partial, cancel)
        }
        PageOp::Stamp { text, at, size } => {
            keel_preview::stamp_pages_cancellable(src, pages, &text, at, size, &partial, cancel)
        }
    }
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

    #[test]
    fn pdf_page_job_messages_speak_spanish() {
        let errors = |lang: &str| {
            crate::i18n::set(lang);
            let (report, cancel) = (|_: Progress| {}, AtomicBool::new(false));
            let err = |src: &str, op| run(Path::new(src), op, None, &report, &cancel).unwrap_err();
            let doc = PathBuf::from("/no/such/a.txt").display().to_string();
            let not_pdf = err("/no/such/a.txt", PageOp::Rotate(90)).to_string();
            [
                not_pdf.replace(&doc, "{path}"),
                err("/no/such/a.pdf", PageOp::Remove).to_string(),
                err("/no/such/a.pdf", PageOp::Extract).to_string(),
            ]
        };
        let es = errors("es");
        crate::i18n::set("en");
        assert_eq!(
            es,
            [
                "No es un PDF local: {path}",
                "Indica las páginas a quitar",
                "Indica las páginas a extraer",
            ]
        );
        assert_eq!(
            errors("en"),
            [
                "Not a local PDF: {path}",
                "List the pages to remove",
                "List the pages to extract",
            ]
        );
    }

    #[test]
    fn pdf_dialogs_speak_spanish() {
        use egui_kittest::kittest::Queryable;
        fn found<S>(h: &egui_kittest::Harness<'_, S>) -> [bool; 15] {
            [
                "Dividir PDF",
                "Girar páginas",
                "Quitar páginas",
                "Páginas:",
                "Cancelar",
                "Split PDF",
                "Rotate pages",
                "Remove pages",
                "Cancel",
                "Extraer páginas",
                "Extract pages",
                "Numerar páginas",
                "Number pages",
                "Estampar texto",
                "Stamp text",
            ]
            .map(|label| h.query_by_label(label).is_some())
        }
        let shows = |lang: &str, op: Option<PageOp>| {
            crate::i18n::set(lang);
            let src = PathBuf::from("x.pdf");
            match op {
                Some(op) => found(&egui_kittest::Harness::new_ui_state(
                    |ui, d: &mut PagesDialog| {
                        super::ui(ui, d, &mut false);
                    },
                    PagesDialog::new(src, op),
                )),
                None => found(&egui_kittest::Harness::new_ui_state(
                    |ui, d: &mut crate::pdf_split::SplitDialog| {
                        crate::pdf_split::ui(ui, d, &mut false);
                    },
                    crate::pdf_split::SplitDialog::new(src),
                )),
            }
        };
        let (t, f) = (true, false);
        assert_eq!(
            shows("es", None),
            [t, f, f, t, t, f, f, f, f, f, f, f, f, f, f]
        );
        assert_eq!(
            shows("es", Some(PageOp::Rotate(90))),
            [f, t, f, t, t, f, f, f, f, f, f, f, f, f, f]
        );
        assert_eq!(
            shows("es", Some(PageOp::Remove)),
            [f, f, t, t, t, f, f, f, f, f, f, f, f, f, f]
        );
        assert_eq!(
            shows("es", Some(PageOp::Extract)),
            [f, f, f, t, t, f, f, f, f, t, f, f, f, f, f]
        );
        assert_eq!(
            shows("en", None),
            [f, f, f, f, f, t, f, f, t, f, f, f, f, f, f]
        );
        assert_eq!(
            shows("en", Some(PageOp::Rotate(90))),
            [f, f, f, f, f, f, t, f, t, f, f, f, f, f, f]
        );
        assert_eq!(
            shows("en", Some(PageOp::Extract)),
            [f, f, f, f, f, f, f, f, t, f, t, f, f, f, f]
        );
        assert_eq!(
            shows("es", Some(PageOp::Number(1))),
            [f, f, f, t, t, f, f, f, f, f, f, t, f, f, f]
        );
        assert_eq!(
            shows("en", Some(PageOp::Number(1))),
            [f, f, f, f, f, f, f, f, t, f, f, f, t, f, f]
        );
        let stamp = || PageOp::Stamp {
            text: String::new(),
            at: "bottom",
            size: 12,
        };
        assert_eq!(
            shows("es", Some(stamp())),
            [f, f, f, t, t, f, f, f, f, f, f, f, f, t, f]
        );
        assert_eq!(
            shows("en", Some(stamp())),
            [f, f, f, f, f, f, f, f, t, f, f, f, f, f, t]
        );
    }

    #[test]
    fn number_needs_a_first_number_of_one_or_more() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let disabled = |start: &str| {
            let mut d = PagesDialog::new(PathBuf::from("x.pdf"), PageOp::Number(1));
            d.start = start.into();
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut PagesDialog| {
                    super::ui(ui, d, &mut false);
                },
                d,
            );
            h.get_by_label("Number").is_disabled()
        };
        assert!(!disabled("1"));
        assert!(!disabled(" 12 "));
        for bad in ["", "0", "-3", "x", "4294967296"] {
            assert!(disabled(bad), "{bad:?}");
        }
    }

    #[test]
    fn stamp_needs_drawable_text_and_a_size_of_4_to_200() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let disabled = |text: &str, size: &str| {
            let op = PageOp::Stamp {
                text: String::new(),
                at: "bottom",
                size: 12,
            };
            let mut d = PagesDialog::new(PathBuf::from("x.pdf"), op);
            (d.text, d.size) = (text.into(), size.into());
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut PagesDialog| {
                    super::ui(ui, d, &mut false);
                },
                d,
            );
            h.get_by_label("Stamp").is_disabled()
        };
        assert!(!disabled("DRAFT", "12"));
        assert!(!disabled("Coût 5 €", " 200 "));
        assert!(disabled("", "12"));
        assert!(disabled("   ", "12"));
        assert!(disabled("中", "12"));
        assert!(disabled(&"x".repeat(201), "12"));
        for bad in ["300", "3", "", "x"] {
            assert!(disabled("DRAFT", bad), "{bad:?}");
        }
    }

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

    /// The sample PDF twice over as `x.pdf` in a new folder, and its page count.
    fn copy() -> (tempfile::TempDir, PathBuf, u32) {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        let n = keel_preview::merge_pdfs(&[sample(), sample()], &pdf).unwrap();
        (dir, pdf, n)
    }

    #[test]
    fn refuses_non_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("x.txt");
        std::fs::write(&txt, b"x").unwrap();
        let cancel = AtomicBool::new(false);
        assert!(run(&txt, PageOp::Rotate(90), None, &quiet, &cancel).is_err());
        assert!(run(&txt, PageOp::Remove, Some("1"), &quiet, &cancel).is_err());
        assert!(run(dir.path(), PageOp::Rotate(90), None, &quiet, &cancel).is_err());
        assert_eq!(names(dir.path()), ["x.txt"], "nothing made");
    }

    #[test]
    fn rotate_makes_a_new_file_and_never_overwrites() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, n) = copy();
        let before = std::fs::read(&pdf).unwrap();
        let cancel = AtomicBool::new(false);
        let (first, count) = run(&pdf, PageOp::Rotate(90), None, &quiet, &cancel).unwrap();
        assert_eq!((first, count), (dir.path().join("x - rotated.pdf"), n));
        let (second, count) = run(&pdf, PageOp::Rotate(180), Some("1"), &quiet, &cancel).unwrap();
        assert_eq!(
            (second.clone(), count),
            (dir.path().join("x - rotated 2.pdf"), 1)
        );
        assert_eq!(pages(&second), Ok(n));
        assert_eq!(std::fs::read(&pdf).unwrap(), before, "source unchanged");
        assert_eq!(
            names(dir.path()),
            ["x - rotated 2.pdf", "x - rotated.pdf", "x.pdf"]
        );
    }

    #[test]
    fn remove_pages_leaves_the_rest() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, n) = copy();
        let cancel = AtomicBool::new(false);
        let (out, left) = run(&pdf, PageOp::Remove, Some("1"), &quiet, &cancel).unwrap();
        assert_eq!(out, dir.path().join("x - pages removed.pdf"));
        assert_eq!(left, n - 1);
        assert_eq!(pages(&out), Ok(n - 1));
        assert_eq!(pages(&pdf), Ok(n), "source unchanged");
    }

    #[test]
    fn extract_pages_keeps_the_typed_order() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, n) = copy();
        assert!(n >= 2, "a multi-page fixture");
        let cancel = AtomicBool::new(false);
        let (first, count) = run(&pdf, PageOp::Extract, Some("2,1"), &quiet, &cancel).unwrap();
        assert_eq!(
            (first.clone(), count),
            (dir.path().join("x - extracted pages.pdf"), 2)
        );
        assert_eq!(pages(&first), Ok(2));
        let before = std::fs::read(&first).unwrap();
        let (second, _) = run(&pdf, PageOp::Extract, Some("1"), &quiet, &cancel).unwrap();
        assert_eq!(second, dir.path().join("x - extracted pages 2.pdf"));
        assert_eq!(pages(&second), Ok(1));
        assert_eq!(
            std::fs::read(&first).unwrap(),
            before,
            "first result not overwritten"
        );
        assert_eq!(pages(&pdf), Ok(n), "source unchanged");
    }

    #[test]
    fn extract_needs_pages() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let error = run(&pdf, PageOp::Extract, None, &quiet, &AtomicBool::new(false)).unwrap_err();
        assert!(
            format!("{error:#}").contains("pages to extract"),
            "{error:#}"
        );
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn removing_every_page_fails_and_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let error = run(
            &pdf,
            PageOp::Remove,
            Some("1-"),
            &quiet,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("every page"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn a_bad_page_range_fails_and_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let cancel = AtomicBool::new(false);
        for op in [PageOp::Rotate(90), PageOp::Remove, PageOp::Extract] {
            assert!(run(&pdf, op.clone(), Some("0"), &quiet, &cancel).is_err());
            assert!(run(&pdf, op, Some("99999"), &quiet, &cancel).is_err());
        }
        assert!(run(&pdf, PageOp::Remove, None, &quiet, &cancel).is_err());
        assert!(run(&pdf, PageOp::Extract, None, &quiet, &cancel).is_err());
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn cancel_after_the_work_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let cancel = AtomicBool::new(false);
        let report = |p: Progress| {
            if p.current.starts_with("Writing") {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        // In process (no child here): the edit runs, then the cancel is seen after it.
        let error = run(&pdf, PageOp::Rotate(90), None, &report, &cancel).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn number_pages_writes_a_new_numbered_pdf_beside_the_source() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, n) = copy();
        let cancel = AtomicBool::new(false);
        let (out, count) = run(&pdf, PageOp::Number(5), None, &quiet, &cancel).unwrap();
        assert_eq!(
            (out.clone(), count),
            (dir.path().join("x - numbered.pdf"), n)
        );
        assert_eq!(pages(&out), Ok(n));
        let txt = dir.path().join("page1.txt");
        keel_preview::pdf_to_text(&out, Some("1"), &txt).unwrap();
        let text = std::fs::read_to_string(&txt).unwrap();
        assert!(text.split_whitespace().any(|w| w == "5"), "{text}");
        assert_eq!(pages(&pdf), Ok(n), "source unchanged");
    }

    #[test]
    fn number_pages_cancelled_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let error = run(
            &pdf,
            PageOp::Number(1),
            None,
            &quiet,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    fn stamp(text: &str) -> PageOp {
        PageOp::Stamp {
            text: text.into(),
            at: "bottom",
            size: 12,
        }
    }

    #[test]
    fn stamp_pages_writes_a_new_stamped_pdf_beside_the_source() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, n) = copy();
        let before = std::fs::read(&pdf).unwrap();
        let cancel = AtomicBool::new(false);
        let (out, count) = run(&pdf, stamp("CONFIDENTIAL"), None, &quiet, &cancel).unwrap();
        assert_eq!(
            (out.clone(), count),
            (dir.path().join("x - stamped.pdf"), n)
        );
        assert_eq!(pages(&out), Ok(n));
        let txt = dir.path().join("page1.txt");
        keel_preview::pdf_to_text(&out, Some("1"), &txt).unwrap();
        let text = std::fs::read_to_string(&txt).unwrap();
        assert!(text.contains("CONFIDENTIAL"), "{text}");
        let (second, count) = run(&pdf, stamp("DRAFT"), Some("1"), &quiet, &cancel).unwrap();
        assert_eq!((second, count), (dir.path().join("x - stamped 2.pdf"), 1));
        assert_eq!(std::fs::read(&pdf).unwrap(), before, "source unchanged");
    }

    #[test]
    fn stamp_pages_cancelled_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let (dir, pdf, _) = copy();
        let error = run(&pdf, stamp("DRAFT"), None, &quiet, &AtomicBool::new(true)).unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn a_pdf_with_a_very_long_name_is_cut_to_fit() {
        let stem = "é".repeat(200);
        let cut = cut_stem(&stem);
        assert!(cut.len() <= 204 && stem.starts_with(&cut));
        let longest = format!(".keel-partial-.{cut} - extracted pages 99.pdf.keel-partial");
        assert!(longest.len() <= 255, "{}", longest.len());
    }
}
