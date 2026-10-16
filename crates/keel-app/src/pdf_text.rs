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
            // The list's form is checked here; pages past the end by the child (parse_ranges).
            match (!pages.is_empty())
                .then(|| keel_preview::parse_ranges(pages, u32::from(u16::MAX)))
                .transpose()
            {
                Ok(_) => {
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

/// `stem` cut on a char boundary so the longest temp name, `.keel-partial-.<stem> NNNNN.txt
/// .keel-partial` (38 bytes besides the stem), fits a 255-byte file name.
fn cut_stem(stem: &str) -> String {
    let mut end = stem.len().min(255 - 38);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem[..end].to_owned()
}

/// Creates the first free `<stem>.txt`, `<stem> 2.txt`… in `dir` with `create_new`, so no
/// existing file is ever chosen; the empty file is ours to replace.
fn reserve(dir: &Path, stem: &str) -> std::io::Result<PathBuf> {
    for number in 1.. {
        let p = match number {
            1 => dir.join(format!("{stem}.txt")),
            n => dir.join(format!("{stem} {n}.txt")),
        };
        match std::fs::File::create_new(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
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
        "Not a local PDF: {}",
        src.display()
    );
    let dir = src.parent().context("The PDF has no folder")?;
    let stem = cut_stem(
        &src.file_stem()
            .map_or("document".into(), |s| s.to_string_lossy()),
    );
    let out = reserve(dir, &stem)
        .with_context(|| format!("Could not create a text file in {}", dir.display()))?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: format!("Writing {file}"),
        ..Progress::default()
    });
    let partial = dir.join(format!(".{file}.keel-partial"));
    let result = keel_preview::pdf_to_text_cancellable(src, pages, &partial, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|count| {
            // Cancelled after the text was written: still leave nothing behind.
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
        assert_eq!(
            reserve(dir.path(), "x").unwrap(),
            dir.path().join("x 2.txt")
        );
        assert_eq!(
            reserve(dir.path(), "x").unwrap(),
            dir.path().join("x 3.txt")
        );
        assert_eq!(std::fs::read(dir.path().join("x.txt")).unwrap(), b"mine");
        let long = "é".repeat(200);
        let cut = cut_stem(&long);
        assert!(cut.len() <= 217 && long.starts_with(&cut));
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
