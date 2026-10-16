//! Split a PDF from the file list: one new file per page, or per range, in a new folder
//! beside the PDF, so no existing file is ever replaced.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::is_pdf;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct SplitDialog {
    src: PathBuf,
    ranges: String,
}

impl SplitDialog {
    pub fn new(src: PathBuf) -> Self {
        Self {
            src,
            ranges: String::new(),
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut SplitDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_dialogs.split_title"));
    ui.label(d.src.file_name().unwrap_or_default().to_string_lossy());
    ui.horizontal(|ui| {
        ui.label(tr("pdf_dialogs.pages"));
        ui.add(egui::TextEdit::singleline(&mut d.ranges).hint_text(tr("pdf_dialogs.split_hint")));
    });
    ui.weak(tr("pdf_dialogs.split_note"));
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("pdf_dialogs.split"));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            let ranges = d.ranges.trim();
            out = Some(Action::SplitPdfInto {
                src: d.src.clone(),
                ranges: (!ranges.is_empty()).then(|| ranges.to_owned()),
            });
        }
        *cancel |= ui.button(tr("pdf_dialogs.cancel")).clicked();
    });
    out
}

/// Creates the first free `<stem> pages`, `<stem> pages 2`… folder in `dir`, never one that
/// exists.
fn reserve(dir: &Path, stem: &str) -> std::io::Result<PathBuf> {
    for number in 1.. {
        let p = match number {
            1 => dir.join(format!("{stem} pages")),
            n => dir.join(format!("{stem} pages {n}")),
        };
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("unbounded names")
}

/// Removes what a split into `folder` may have written, then the folder if that left it
/// empty: only regular files named like the parts or their temp files, never anything else.
fn clean_up(folder: &Path, stem: &str) {
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = (name.starts_with(&format!("{stem} - page")) && name.ends_with(".pdf"))
                || name.starts_with(".keel-partial-");
            if ours && entry.file_type().is_ok_and(|t| t.is_file()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(folder);
}

/// Splits `src` by `ranges` (`None`: one file per page) into a new folder beside it; the
/// folder and the number of files written.
pub fn run(
    src: &Path,
    ranges: Option<&str>,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<(PathBuf, usize)> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    anyhow::ensure!(
        is_pdf(&VPath::local(src)),
        "{}",
        tr("tool_jobs.not_local_pdf").replace("{path}", &src.display().to_string())
    );
    let dir = src.parent().context(tr("tool_jobs.no_folder"))?;
    // Cut like split_pdf cuts the part names, so the folder fits and clean_up knows them.
    let stem = keel_preview::part_stem(
        &src.file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let folder = reserve(dir, &stem).with_context(|| {
        tr("tool_jobs.folder_failed").replace("{dir}", &dir.display().to_string())
    })?;
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.splitting").replace("{name}", &name),
        ..Progress::default()
    });
    let result = keel_preview::split_pdf_cancellable(src, ranges, &folder, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|parts| {
            // Cancelled after the split finished: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            Ok(parts.len())
        });
    match result {
        Ok(count) => {
            report(Progress {
                total_items: 1,
                done_items: 1,
                current: tr("tool_jobs.split").replace("{name}", &name),
                ..Progress::default()
            });
            Ok((folder, count))
        }
        Err(e) => {
            clean_up(&folder, &stem);
            Err(e)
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
    fn split_refuses_non_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("x.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert!(run(&txt, None, &quiet, &AtomicBool::new(false)).is_err());
        assert!(run(dir.path(), None, &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x.txt"], "nothing made");
    }

    #[test]
    fn a_failed_split_removes_only_its_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::write(&pdf, b"junk, not a pdf").unwrap();
        std::fs::create_dir(dir.path().join("x pages")).unwrap();
        assert!(run(&pdf, None, &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x pages", "x.pdf"]);
    }

    #[test]
    fn split_makes_a_new_folder_and_never_overwrites() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let n = pages(&pdf).unwrap() as usize;
        let cancel = AtomicBool::new(false);
        let (first, count) = run(&pdf, None, &quiet, &cancel).unwrap();
        assert_eq!((first, count), (dir.path().join("x pages"), n));
        let (second, count) = run(&pdf, None, &quiet, &cancel).unwrap();
        assert_eq!((second.clone(), count), (dir.path().join("x pages 2"), n));
        assert_eq!(names(&second).len(), n);
        assert_eq!(names(&second)[0], "x - page 1.pdf");
    }

    #[test]
    fn split_with_ranges_names_the_parts() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let n = pages(&pdf).unwrap();
        let (folder, count) = run(&pdf, Some("1-"), &quiet, &AtomicBool::new(false)).unwrap();
        assert_eq!(count, 1);
        let want = match n {
            1 => "x - page 1.pdf".to_owned(),
            n => format!("x - pages 1-{n}.pdf"),
        };
        assert_eq!(names(&folder), [want]);
        // A bad range fails and leaves no folder.
        assert!(run(&pdf, Some("0"), &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x pages", "x.pdf"]);
    }

    #[test]
    fn a_pdf_with_a_very_long_name_splits() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join(format!("{}.pdf", "x".repeat(240)));
        std::fs::copy(sample(), &pdf).unwrap();
        let (folder, count) = run(&pdf, None, &quiet, &AtomicBool::new(false)).unwrap();
        assert_eq!(count, pages(&pdf).unwrap() as usize);
        for name in names(&folder) {
            assert!(name.len() + 14 <= 255, "{name}");
        }
        // clean_up (what a failed split runs) knows the cut-stem parts.
        clean_up(&folder, &keel_preview::part_stem(&"x".repeat(240)));
        assert!(!folder.exists(), "{:?}", names(&folder));
    }

    #[test]
    fn cancel_after_the_split_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let cancel = AtomicBool::new(false);
        let report = |p: Progress| {
            if p.current.starts_with("Splitting into") {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let error = run(&pdf, None, &report, &cancel).unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn split_reports_in_spanish() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("x.txt");
        std::fs::write(&txt, b"x").unwrap();
        crate::i18n::set("es");
        let error = run(&txt, None, &quiet, &AtomicBool::new(false)).unwrap_err();
        crate::i18n::set("en");
        assert_eq!(
            error.to_string(),
            format!("No es un PDF local: {}", txt.display())
        );
        let error = run(&txt, None, &quiet, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Not a local PDF: {}", txt.display())
        );
    }
}
