//! Save a PDF's pages as PNG images from the file list: one image per page, or per listed
//! page, in a new folder beside the PDF, so no existing file is ever replaced.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::is_pdf;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct ImagesDialog {
    src: PathBuf,
    ranges: String,
    dpi: String,
}

impl ImagesDialog {
    pub fn new(src: PathBuf) -> Self {
        Self {
            src,
            ranges: String::new(),
            dpi: "150".into(),
        }
    }
}

/// `text` as a resolution `pdf_to_images` takes (36 to 600 dpi).
fn dpi(text: &str) -> Option<u32> {
    text.trim()
        .parse()
        .ok()
        .filter(|dpi| (36..=600).contains(dpi))
}

pub fn ui(ui: &mut egui::Ui, d: &mut ImagesDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_images.title"));
    ui.label(d.src.file_name().unwrap_or_default().to_string_lossy());
    ui.horizontal(|ui| {
        ui.label(tr("pdf_images.pages"));
        ui.add(egui::TextEdit::singleline(&mut d.ranges).hint_text(tr("pdf_images.pages_hint")));
    });
    ui.horizontal(|ui| {
        ui.label(tr("pdf_images.dpi"));
        ui.add(egui::TextEdit::singleline(&mut d.dpi).desired_width(60.0));
    });
    ui.weak(tr("pdf_images.note"));
    let mut out = None;
    ui.horizontal(|ui| {
        let dpi = dpi(&d.dpi);
        let go = ui
            .add_enabled(dpi.is_some(), egui::Button::new(tr("pdf_images.save")))
            .on_disabled_hover_text(tr("pdf_images.bad_dpi"));
        crate::a11y::first_focus(&go);
        if let (true, Some(dpi)) = (go.clicked(), dpi) {
            let ranges = d.ranges.trim();
            out = Some(Action::PdfToImagesInto {
                src: d.src.clone(),
                ranges: (!ranges.is_empty()).then(|| ranges.to_owned()),
                dpi,
            });
        }
        *cancel |= ui.button(tr("pdf_images.cancel")).clicked();
    });
    out
}

/// Creates the first free `<stem> images`, `<stem> images 2`… folder in `dir`, never one
/// that exists.
fn reserve(dir: &Path, stem: &str) -> std::io::Result<PathBuf> {
    for number in 1.. {
        let p = match number {
            1 => dir.join(format!("{stem} images")),
            n => dir.join(format!("{stem} images {n}")),
        };
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("unbounded names")
}

/// Removes what a run into `folder` may have written, then the folder if that left it
/// empty: only regular files named like the images or their temp files, never anything else.
fn clean_up(folder: &Path, stem: &str) {
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = (name.starts_with(&format!("{stem} - page")) && name.ends_with(".png"))
                || name.starts_with(".keel-partial-");
            if ours && entry.file_type().is_ok_and(|t| t.is_file()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(folder);
}

/// Saves the pages `ranges` lists (`None`: every page) of `src` as PNGs at `dpi` in a new
/// folder beside it; the folder and the number of images written.
pub fn run(
    src: &Path,
    ranges: Option<&str>,
    dpi: u32,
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
    // Cut like pdf_to_images cuts the image names, so the folder fits and clean_up knows them.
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
        current: tr("tool_jobs.saving_pages").replace("{name}", &name),
        ..Progress::default()
    });
    let result = keel_preview::pdf_to_images_cancellable(src, ranges, &folder, dpi, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|images| {
            // Cancelled after the images were written: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            Ok(images.len())
        });
    match result {
        Ok(count) => {
            report(Progress {
                total_items: 1,
                done_items: 1,
                current: tr("tool_jobs.saved_pages").replace("{name}", &name),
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
    fn dpi_takes_36_to_600() {
        assert_eq!(dpi(" 150 "), Some(150));
        assert_eq!(dpi("36"), Some(36));
        assert_eq!(dpi("600"), Some(600));
        for bad in ["", "35", "601", "-1", "abc", "1.5"] {
            assert_eq!(dpi(bad), None, "{bad}");
        }
    }

    #[test]
    fn images_refuse_non_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("x.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert!(run(&txt, None, 72, &quiet, &AtomicBool::new(false)).is_err());
        assert!(run(dir.path(), None, 72, &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x.txt"], "nothing made");
    }

    #[test]
    fn images_make_a_new_folder_and_never_overwrite() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let n = pages(&pdf).unwrap() as usize;
        let cancel = AtomicBool::new(false);
        let (first, count) = run(&pdf, None, 72, &quiet, &cancel).unwrap();
        assert_eq!((first, count), (dir.path().join("x images"), n));
        let (second, count) = run(&pdf, None, 72, &quiet, &cancel).unwrap();
        assert_eq!((second.clone(), count), (dir.path().join("x images 2"), n));
        assert_eq!(names(&second).len(), n);
        assert_eq!(names(&second)[0], "x - page 1.png");
    }

    #[test]
    fn images_with_ranges_name_the_pages() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        keel_preview::merge_pdfs(&[sample(), sample()], &pdf).unwrap();
        let n = pages(&pdf).unwrap();
        let spec = format!("{n}");
        let (folder, count) = run(&pdf, Some(&spec), 72, &quiet, &AtomicBool::new(false)).unwrap();
        assert_eq!(count, 1);
        assert_eq!(names(&folder), [format!("x - page {n}.png")]);
        // A bad range fails and leaves no folder.
        assert!(run(&pdf, Some("0"), 72, &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x images", "x.pdf"]);
    }

    #[test]
    fn cancel_after_images_leaves_nothing() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let cancel = AtomicBool::new(false);
        let report = |p: Progress| {
            if p.current.starts_with("Saving pages into") {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let error = run(&pdf, None, 72, &report, &cancel).unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }
}
