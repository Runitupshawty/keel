//! Make a PDF from images in the file list: one page per selected image, in the order
//! shown, in a new PDF beside the first image, never replacing an existing file.

use crate::i18n::tr;
use crate::keys::Action;
use crate::pdf_merge::{output_name, reserve};
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct ImagesPdfDialog {
    src: Vec<PathBuf>,
    name: String,
}

impl ImagesPdfDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            name: "Images.pdf".to_owned(),
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut ImagesPdfDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_from_images.title"));
    ui.label(tr("pdf_from_images.order"));
    let mut swap = None;
    let last = d.src.len().saturating_sub(1);
    for (i, path) in d.src.iter().enumerate() {
        ui.horizontal(|ui| {
            let up = egui::Button::new(tr("pdf_from_images.up"));
            if ui.add_enabled(i > 0, up).clicked() {
                swap = Some(i - 1);
            }
            let down = egui::Button::new(tr("pdf_from_images.down"));
            if ui.add_enabled(i < last, down).clicked() {
                swap = Some(i);
            }
            ui.label(path.file_name().unwrap_or_default().to_string_lossy());
        });
    }
    if let Some(i) = swap {
        d.src.swap(i, i + 1);
    }
    ui.horizontal(|ui| {
        ui.label(tr("pdf_from_images.name"));
        ui.text_edit_singleline(&mut d.name);
    });
    ui.weak(tr("pdf_from_images.note"));
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("pdf_from_images.make"));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::ImagesToPdfInto {
                src: d.src.clone(),
                name: d.name.clone(),
            });
        }
        *cancel |= ui.button(tr("pdf_from_images.cancel")).clicked();
    });
    out
}

/// Makes a PDF of `src`, one page per image in order, named after `out_name` beside
/// `src[0]`; its path.
pub fn run(
    src: &[PathBuf],
    out_name: &str,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    anyhow::ensure!(!src.is_empty(), "{}", tr("tool_jobs.images_need_one"));
    for path in src {
        anyhow::ensure!(
            crate::image_convert::supported(&VPath::local(path)) && !path.is_dir(),
            "{}",
            tr("tool_jobs.not_local_image").replace("{path}", &path.display().to_string())
        );
    }
    let name = output_name(out_name)?;
    let dir = src[0]
        .parent()
        .context(tr("tool_jobs.first_image_no_folder"))?
        .to_path_buf();
    let out = reserve(&dir, &name).with_context(|| {
        tr("tool_jobs.could_not_create_in")
            .replace("{name}", &name)
            .replace("{dir}", &dir.display().to_string())
    })?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.making").replace("{file}", &file),
        ..Progress::default()
    });
    let partial = dir.join(format!(".{file}.keel-partial"));
    let result = keel_preview::images_to_pdf_cancellable(src, &partial, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|_| {
            // Cancelled after the PDF was made: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            std::fs::rename(&partial, &out).map_err(Into::into)
        });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&out);
        return Err(e.context(tr("tool_jobs.make_failed").replace("{file}", &file)));
    }
    report(Progress {
        total_items: 1,
        done_items: 1,
        current: tr("tool_jobs.made").replace("{file}", &file),
        ..Progress::default()
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn quiet(_: Progress) {}

    fn make(src: &[PathBuf]) -> Result<PathBuf> {
        run(src, "Images", &quiet, &AtomicBool::new(false))
    }

    fn png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let path = dir.join(name);
        image::RgbImage::new(w, h).save(&path).unwrap();
        path
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Page count of `pdf`, by merging it alone into a scratch file.
    fn pages(pdf: &Path) -> Result<u32, String> {
        let scratch = tempfile::tempdir().unwrap();
        keel_preview::merge_pdfs(&[pdf.to_path_buf()], &scratch.path().join("count.pdf"))
    }

    /// pdfium bound from `target/deps` (scripts/fetch-deps), or false: the test is skipped.
    fn pdfium() -> bool {
        keel_preview::init_pdfium(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/deps"));
        let sample =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf");
        match pages(&sample) {
            Err(e) if e.contains("need pdfium") => {
                eprintln!("skipped: {e}");
                false
            }
            _ => true,
        }
    }

    #[test]
    fn makes_a_pdf_from_two_images_in_order() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let b = png(dir.path(), "b.png", 20, 10);
        let a = png(dir.path(), "a.png", 10, 20);
        let out = make(&[b, a]).unwrap();
        assert_eq!(out, dir.path().join("Images.pdf"));
        assert_eq!(pages(&out).unwrap(), 2);
        assert_eq!(names(dir.path()), ["Images.pdf", "a.png", "b.png"]);
    }

    #[test]
    fn never_overwrites_and_cleans_up_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Images.pdf"), b"keep").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        // Not an image: refused before anything is made.
        assert!(make(&[dir.path().join("notes.txt")]).is_err());
        // An image name with junk inside: fails in the maker, and its reserved name goes.
        std::fs::write(dir.path().join("junk.png"), b"not a png").unwrap();
        assert!(make(&[dir.path().join("junk.png")]).is_err());
        assert_eq!(names(dir.path()), ["Images.pdf", "junk.png", "notes.txt"]);
        assert_eq!(
            std::fs::read(dir.path().join("Images.pdf")).unwrap(),
            b"keep"
        );
        if !pdfium() {
            return;
        }
        let a = png(dir.path(), "a.png", 8, 8);
        assert_eq!(make(&[a]).unwrap(), dir.path().join("Images 2.pdf"));
        assert_eq!(
            std::fs::read(dir.path().join("Images.pdf")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn cancel_leaves_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let a = png(dir.path(), "a.png", 8, 8);
        // Cancelled before it starts.
        let cancel = AtomicBool::new(true);
        assert!(run(std::slice::from_ref(&a), "Images", &quiet, &cancel).is_err());
        assert_eq!(names(dir.path()), ["a.png"]);
        // Cancelled while making it.
        let cancel = AtomicBool::new(false);
        let report = |p: Progress| {
            if p.current.starts_with("Making") {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        assert!(run(&[a], "Images", &report, &cancel).is_err());
        assert_eq!(names(dir.path()), ["a.png"]);
    }
}
