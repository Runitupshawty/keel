//! Merge PDFs from the file list: the pages of the selected PDFs, in the order shown, into
//! a new PDF beside the first one, never replacing an existing file.

use crate::i18n::tr;
use crate::keys::Action;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A local PDF file (any case of `.pdf`).
pub fn is_pdf(path: &VPath) -> bool {
    path.to_local_path().is_some_and(|p| {
        !p.is_dir() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
    })
}

pub struct MergeDialog {
    src: Vec<PathBuf>,
    name: String,
}

impl MergeDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            name: "Merged.pdf".to_owned(),
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut MergeDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("pdf_merge.title"));
    ui.label(tr("pdf_merge.order"));
    let mut swap = None;
    let last = d.src.len().saturating_sub(1);
    for (i, path) in d.src.iter().enumerate() {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(i > 0, egui::Button::new(tr("pdf_merge.up")))
                .clicked()
            {
                swap = Some(i - 1);
            }
            if ui
                .add_enabled(i < last, egui::Button::new(tr("pdf_merge.down")))
                .clicked()
            {
                swap = Some(i);
            }
            ui.label(path.file_name().unwrap_or_default().to_string_lossy());
        });
    }
    if let Some(i) = swap {
        d.src.swap(i, i + 1);
    }
    ui.horizontal(|ui| {
        ui.label(tr("pdf_merge.name"));
        ui.text_edit_singleline(&mut d.name);
    });
    ui.weak(tr("pdf_merge.note"));
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("pdf_merge.merge"));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::MergePdfsInto {
                src: d.src.clone(),
                name: d.name.clone(),
            });
        }
        *cancel |= ui.button(tr("pdf_merge.cancel")).clicked();
    });
    out
}

/// `name` as a file name ending in `.pdf`; empty names and paths are refused.
pub(crate) fn output_name(name: &str) -> Result<String> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "{}", tr("tool_jobs.name_empty"));
    anyhow::ensure!(
        !name.contains(['/', '\\']) && name != "." && name != "..",
        "{}",
        tr("tool_jobs.name_slash").replace("{name}", name)
    );
    let name = if name.to_ascii_lowercase().ends_with(".pdf") {
        name.to_owned()
    } else {
        format!("{name}.pdf")
    };
    // The temp names add `.` + `.keel-partial` and `.keel-partial-` (28 bytes), and a taken
    // name gains ` NN` (3): refuse before anything is made, so no error names a hidden file.
    const MAX: usize = 255 - 28 - 3;
    anyhow::ensure!(
        name.len() <= MAX,
        "{}",
        tr("tool_jobs.name_too_long").replace("{max}", &MAX.to_string())
    );
    Ok(name)
}

/// Creates the first free `name`, `stem 2.pdf`, `stem 3.pdf`… in `dir` with `create_new`,
/// so no existing file is ever chosen; the empty file is ours to replace.
pub(crate) fn reserve(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let stem = &name[..name.len() - ".pdf".len()];
    for number in 1.. {
        let p = match number {
            1 => dir.join(name),
            n => dir.join(format!("{stem} {n}.pdf")),
        };
        match std::fs::File::create_new(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("unbounded names")
}

/// Merges `src`, in order, into a new PDF named after `out_name` beside `src[0]`; its path.
pub fn run(
    src: &[PathBuf],
    out_name: &str,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    anyhow::ensure!(src.len() >= 2, "{}", tr("tool_jobs.merge_need_two"));
    for path in src {
        anyhow::ensure!(
            is_pdf(&VPath::local(path)),
            "{}",
            tr("tool_jobs.not_local_pdf").replace("{path}", &path.display().to_string())
        );
    }
    let name = output_name(out_name)?;
    let dir = src[0]
        .parent()
        .context(tr("tool_jobs.first_pdf_no_folder"))?
        .to_path_buf();
    let out = reserve(&dir, &name).with_context(|| {
        tr("tool_jobs.could_not_create_in")
            .replace("{name}", &name)
            .replace("{dir}", &dir.display().to_string())
    })?;
    let file = out.file_name().unwrap_or_default().to_string_lossy();
    report(Progress {
        total_items: 1,
        current: tr("tool_jobs.merging").replace("{file}", &file),
        ..Progress::default()
    });
    let partial = dir.join(format!(".{file}.keel-partial"));
    let result = keel_preview::merge_pdfs_cancellable(src, &partial, cancel)
        .map_err(anyhow::Error::msg)
        .and_then(|_| {
            // Cancelled after the merge finished: still leave nothing behind.
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            std::fs::rename(&partial, &out).map_err(Into::into)
        });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&out);
        return Err(e.context(tr("tool_jobs.merge_failed").replace("{file}", &file)));
    }
    report(Progress {
        total_items: 1,
        done_items: 1,
        current: tr("tool_jobs.merged").replace("{file}", &file),
        ..Progress::default()
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_merge_dialog_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let shows = |lang: &str, labels: [&str; 3]| {
            crate::i18n::set(lang);
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut MergeDialog| {
                    super::ui(ui, d, &mut false);
                },
                MergeDialog::new(vec!["a.pdf".into(), "b.pdf".into()]),
            );
            labels.map(|l| h.query_by_label(l).is_some())
        };
        let es = ["Combinar PDF", "Nombre:", "Cancelar"];
        let en = ["Merge PDFs", "Name:", "Cancel"];
        assert_eq!(shows("es", es), [true; 3]);
        assert_eq!(shows("es", en), [false; 3]);
        assert_eq!(shows("en", en), [true; 3]);
    }

    fn quiet(_: Progress) {}

    fn merge(src: &[PathBuf]) -> Result<PathBuf> {
        run(src, "Merged", &quiet, &AtomicBool::new(false))
    }

    fn sample() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-preview/tests/fixtures/sample.pdf")
    }

    /// Page count of `pdf`, by merging it alone into a scratch file.
    fn pages(pdf: &Path) -> Result<u32, String> {
        let scratch = tempfile::tempdir().unwrap();
        keel_preview::merge_pdfs(&[pdf.to_path_buf()], &scratch.path().join("count.pdf"))
    }

    /// pdfium bound from `target/deps` (scripts/fetch-deps), or false: page checks skipped.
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

    #[test]
    fn merge_refuses_one_file_and_non_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, txt) = (
            dir.path().join("a.pdf"),
            dir.path().join("B.PDF"),
            dir.path().join("c.txt"),
        );
        for p in [&a, &b, &txt] {
            std::fs::write(p, b"x").unwrap();
        }
        assert!(merge(std::slice::from_ref(&a)).is_err());
        assert!(merge(&[a.clone(), txt]).is_err());
        assert!(is_pdf(&VPath::local(&b)));
        for bad in ["", "  ", "x/y", "x\\y"] {
            assert!(run(
                &[a.clone(), b.clone()],
                bad,
                &quiet,
                &AtomicBool::new(false)
            )
            .is_err());
        }
        assert_eq!(output_name("Report").unwrap(), "Report.pdf");
        assert_eq!(output_name("Report.PDF").unwrap(), "Report.PDF");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 3, "nothing written");
    }

    #[test]
    fn merge_never_overwrites_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
        std::fs::write(&a, b"junk, not a pdf").unwrap();
        std::fs::write(&b, b"more junk").unwrap();
        std::fs::write(dir.path().join("Merged.pdf"), b"keep").unwrap();
        assert!(merge(&[a.clone(), b.clone()]).is_err());
        assert_eq!(
            std::fs::read(dir.path().join("Merged.pdf")).unwrap(),
            b"keep"
        );
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !left
                .iter()
                .any(|n| n.contains("keel-partial") || n == "Merged 2.pdf"),
            "{left:?}"
        );
        // The reserved name skips the existing file.
        assert_eq!(
            reserve(dir.path(), "Merged.pdf").unwrap(),
            dir.path().join("Merged 2.pdf")
        );
        assert_eq!(
            std::fs::read(dir.path().join("Merged.pdf")).unwrap(),
            b"keep"
        );
        if !pdfium() {
            return;
        }
        std::fs::copy(sample(), &a).unwrap();
        std::fs::copy(sample(), &b).unwrap();
        assert_eq!(merge(&[a, b]).unwrap(), dir.path().join("Merged 3.pdf"));
        assert_eq!(
            std::fs::read(dir.path().join("Merged.pdf")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn a_long_name_is_refused_before_anything_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let error = run(&[a, b], &"n".repeat(240), &quiet, &AtomicBool::new(false)).unwrap_err();
        assert!(error.to_string().contains("too long"), "{error:#}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        assert!(output_name(&"n".repeat(220)).is_ok());
    }

    #[test]
    fn cancel_after_the_merge_leaves_no_output() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
        std::fs::copy(sample(), &a).unwrap();
        std::fs::copy(sample(), &b).unwrap();
        let cancel = AtomicBool::new(false);
        let report = |p: Progress| {
            if p.current.starts_with("Merging into") {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        assert!(run(&[a, b], "Merged", &report, &cancel).is_err());
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !left
                .iter()
                .any(|n| n.starts_with("Merged") || n.contains("keel-partial")),
            "{left:?}"
        );
    }

    #[test]
    fn merges_two_pdfs_in_order() {
        if !pdfium() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
        std::fs::copy(sample(), &a).unwrap();
        std::fs::copy(sample(), &b).unwrap();
        let out = merge(&[a, b]).unwrap();
        assert_eq!(out, dir.path().join("Merged.pdf"));
        assert_eq!(pages(&out).unwrap(), 2 * pages(&sample()).unwrap());
    }
}
