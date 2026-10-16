//! Save a PDF's page text as a .txt file from the file list: a new file beside the PDF, so no
//! existing file is ever replaced.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::is_pdf;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct TextDialog {
    src: PathBuf,
    pages: String,
    error: Option<String>,
}

impl TextDialog {
    pub fn new(src: PathBuf) -> Self {
        Self {
            src,
            pages: String::new(),
            error: None,
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut TextDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_text.title"));
    ui.label(d.src.file_name().unwrap_or_default().to_string_lossy());
    ui.horizontal(|ui| {
        ui.label(tr("pdf_text.pages"));
        ui.add(egui::TextEdit::singleline(&mut d.pages).hint_text(tr("pdf_text.pages_hint")));
    });
    ui.weak(tr("pdf_text.note"));
    if let Some(e) = &d.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("pdf_text.save"));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            let pages = d.pages.trim();
            match check_form(pages) {
                Ok(()) => {
                    out = Some(Action::PdfToTextRun {
                        src: d.src.clone(),
                        pages: (!pages.is_empty()).then(|| pages.to_owned()),
                    })
                }
                Err(e) => d.error = Some(e),
            }
        }
        *cancel |= ui.button(tr("pdf_text.cancel")).clicked();
    });
    out
}

/// Checks only the form of a page list (empty: every page). Pages past the end are reported
/// by the child, which knows the real page count.
fn check_form(pages: &str) -> Result<(), String> {
    if !pages.is_empty() {
        keel_preview::parse_ranges(pages, u32::MAX)?;
    }
    Ok(())
}

/// `stem` cut on a char boundary so the longest temp name, the child's
/// `.keel-partial-.<stem>.<pid> <n>.txt.keel-partial` (54 bytes besides the stem, with a pid
/// and a counter of up to 10 digits each), fits a 255-byte file name.
fn cut_stem(stem: &str) -> String {
    let mut end = stem.len().min(255 - 54);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem[..end].to_owned()
}

/// A hidden `.<stem>.<pid>.txt.keel-partial` in `dir` for the child to create, numbered until
/// neither it nor the child's own `.keel-partial-` file for it exists. Nothing is created.
fn partial_name(dir: &Path, stem: &str) -> PathBuf {
    let pid = std::process::id();
    for number in 1u32.. {
        let name = match number {
            1 => format!(".{stem}.{pid}.txt.keel-partial"),
            n => format!(".{stem}.{pid} {n}.txt.keel-partial"),
        };
        // The child's rule (keel_preview's partial_of); the name is short enough to be uncut.
        let inner = dir.join(format!(".keel-partial-{name}"));
        let partial = dir.join(name);
        if !partial.exists() && !inner.exists() {
            return partial;
        }
    }
    unreachable!("unbounded names")
}

/// Gives the finished `partial` the first free name of `<stem>.txt`, `<stem> 2.txt`… in `dir`,
/// never replacing a file: a hard link fails on a taken name, and where links are not
/// supported (FAT, exFAT, some SMB shares) `create_new` claims the name before the rename.
fn publish(partial: &Path, dir: &Path, stem: &str) -> std::io::Result<PathBuf> {
    use std::io::ErrorKind::AlreadyExists;
    for number in 1u64.. {
        let candidate = match number {
            1 => dir.join(format!("{stem}.txt")),
            n => dir.join(format!("{stem} {n}.txt")),
        };
        match std::fs::hard_link(partial, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(partial);
                return Ok(candidate);
            }
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(_) => {}
        }
        match std::fs::File::create_new(&candidate) {
            Ok(_) => {}
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        // Replaces only the empty file just created.
        return match std::fs::rename(partial, &candidate) {
            Ok(()) => Ok(candidate),
            Err(e) => {
                let _ = std::fs::remove_file(&candidate);
                Err(e)
            }
        };
    }
    unreachable!("unbounded names")
}

/// Writes the text of the `pages` (`"1-3,5,7-"`; `None`: every page) of `src` to a new .txt
/// beside it; the new file and the number of pages written.
pub fn run(
    src: &Path,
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
    let dir = src.parent().context(tr("tool_jobs.no_folder"))?;
    let stem = cut_stem(
        &src.file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let partial = partial_name(dir, &stem);
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.writing").replace("{file}", &format!("{stem}.txt")),
        ..Progress::default()
    });
    let result = keel_preview::pdf_to_text_cancellable(src, pages, &partial, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|count| {
            // Cancelled after the text was written: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            let out = publish(&partial, dir, &stem).with_context(|| {
                tr("tool_jobs.text_save_failed").replace("{dir}", &dir.display().to_string())
            })?;
            Ok((out, count))
        });
    match result {
        Ok((out, count)) => {
            let file = out.file_name().unwrap_or_default().to_string_lossy();
            report(Progress {
                total_items: 1,
                done_items: 1,
                current: tr("tool_jobs.wrote").replace("{file}", &file),
                ..Progress::default()
            });
            Ok((out, count))
        }
        Err(e) => {
            // Only the partial is ours; a published name is never removed.
            let _ = std::fs::remove_file(&partial);
            Err(e.context(tr("tool_jobs.write_failed").replace("{file}", &format!("{stem}.txt"))))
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
    fn writes_the_text_beside_the_pdf() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let n = pages(&pdf).unwrap();
        let cancel = AtomicBool::new(false);
        let (out, count) = run(&pdf, None, &quiet, &cancel).unwrap();
        assert_eq!((out.clone(), count), (dir.path().join("x.txt"), n));
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            text.matches('\x0c').count(),
            n as usize,
            "a form feed per page"
        );
        let (second, count) = run(&pdf, Some("1"), &quiet, &cancel).unwrap();
        assert_eq!((second, count), (dir.path().join("x 2.txt"), 1));
        // A bad range fails and leaves nothing new.
        assert!(run(&pdf, Some("0"), &quiet, &cancel).is_err());
        assert_eq!(names(dir.path()), ["x 2.txt", "x.pdf", "x.txt"]);
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.txt"), b"mine").unwrap();
        for (n, want) in [(2, "x 2.txt"), (3, "x 3.txt")] {
            let partial = partial_name(dir.path(), "x");
            std::fs::write(&partial, format!("text {n}")).unwrap();
            assert_eq!(
                publish(&partial, dir.path(), "x").unwrap(),
                dir.path().join(want)
            );
            assert!(!partial.exists(), "partial gone");
            assert_eq!(
                std::fs::read_to_string(dir.path().join(want)).unwrap(),
                format!("text {n}")
            );
        }
        assert_eq!(std::fs::read(dir.path().join("x.txt")).unwrap(), b"mine");
        assert_eq!(names(dir.path()), ["x 2.txt", "x 3.txt", "x.txt"]);
        let long = "é".repeat(200);
        let cut = cut_stem(&long);
        assert!(cut.len() <= 201 && long.starts_with(&cut));
        let pid = u32::MAX;
        let inner = format!(".keel-partial-.{cut}.{pid} {}.txt.keel-partial", u32::MAX);
        assert!(inner.len() <= 255, "{}", inner.len());
    }

    #[test]
    fn a_stale_partial_is_stepped_over() {
        let dir = tempfile::tempdir().unwrap();
        let first = partial_name(dir.path(), "x");
        std::fs::write(&first, b"stale").unwrap();
        let second = partial_name(dir.path(), "x");
        assert_ne!(first, second);
        let inner = dir.path().join(format!(
            ".keel-partial-{}",
            second.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&inner, b"stale").unwrap();
        let third = partial_name(dir.path(), "x");
        assert!(third != first && third != second);
    }

    #[test]
    fn nothing_visible_until_the_text_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        assert!(run(&pdf, None, &quiet, &AtomicBool::new(true)).is_err());
        assert_eq!(names(dir.path()), ["x.pdf"]);
        assert!(run(&pdf, Some("0"), &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x.pdf"]);
        // A report of the name being written while the child runs, before anything exists.
        let seen = std::cell::RefCell::new(Vec::new());
        let report = |_: Progress| seen.borrow_mut().push(names(dir.path()));
        let _ = run(&pdf, Some("0"), &report, &AtomicBool::new(false));
        assert_eq!(seen.borrow()[0], ["x.pdf"], "no x.txt before the child");
    }

    #[test]
    fn the_dialog_checks_only_the_form() {
        for ok in ["", "70000", "1-3,5", "7-"] {
            assert_eq!(check_form(ok), Ok(()), "{ok}");
        }
        for bad in ["0", "a", "3-1"] {
            assert!(check_form(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cancel_before_start_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("x.pdf");
        std::fs::copy(sample(), &pdf).unwrap();
        let error = run(&pdf, None, &quiet, &AtomicBool::new(true)).unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error:#}");
        assert_eq!(names(dir.path()), ["x.pdf"]);
    }

    #[test]
    fn text_refuses_non_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("x.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert!(run(&txt, None, &quiet, &AtomicBool::new(false)).is_err());
        assert_eq!(names(dir.path()), ["x.txt"], "nothing made");
    }
}
