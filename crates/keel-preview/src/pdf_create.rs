//! `keel pdf from-images`: a new PDF with one page per image.

use crate::pdf::LOCK;
use crate::pdf_edit::{pdfium, save};
use pdfium_render::prelude::*;
use std::path::{Path, PathBuf};

const MAX_PIXELS: u64 = 100_000_000;
const MAX_SIDE: u32 = 30_000;
/// The largest page side a PDF allows (200 inches).
const MAX_PAGE: f32 = 14_400.0;

/// The page size of a `w` x `h` pixel image: its pixels at 96 dpi, scaled down keeping the
/// shape so neither side passes 14,400 pt.
fn page_size(w: u32, h: u32) -> (f32, f32) {
    let (w, h) = (w as f32 * 0.75, h as f32 * 0.75);
    let scale = (MAX_PAGE / w.max(h)).min(1.0);
    (w * scale, h * scale)
}

/// The image `path` decoded, refusing a file that is not an image or one too large.
fn read_image(path: &Path) -> Result<image::DynamicImage, String> {
    let not_image = || format!("{}: not an image the PDF maker can read", path.display());
    let open = || {
        image::ImageReader::open(path)
            .map_err(|error| format!("{}: {error}", path.display()))?
            .with_guessed_format()
            .map_err(|error| format!("{}: {error}", path.display()))
    };
    let (w, h) = open()?.into_dimensions().map_err(|_| not_image())?;
    if u64::from(w) * u64::from(h) > MAX_PIXELS || w.max(h) > MAX_SIDE {
        return Err(format!("{}: image too large", path.display()));
    }
    open()?.decode().map_err(|_| not_image())
}

/// Writes one page per image of `inputs`, in order, to the new PDF `out`; the page count.
/// Nothing is written when an input fails, and a file at `out` is never replaced.
pub fn images_to_pdf(inputs: &[PathBuf], out: &Path) -> Result<u32, String> {
    if inputs.is_empty() {
        return Err("no images to make a PDF from".into());
    }
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = pdfium.create_new_pdf().map_err(|error| error.to_string())?;
    for input in inputs {
        let image = read_image(input)?;
        let (w, h) = page_size(image.width(), image.height());
        let fail = |error: PdfiumError| format!("{}: {error}", input.display());
        let mut page = doc
            .pages_mut()
            .create_page_at_end(PdfPagePaperSize::Custom(
                PdfPoints::new(w),
                PdfPoints::new(h),
            ))
            .map_err(fail)?;
        page.objects_mut()
            .create_image_object(
                PdfPoints::ZERO,
                PdfPoints::ZERO,
                &image,
                Some(PdfPoints::new(w)),
                Some(PdfPoints::new(h)),
            )
            .map_err(fail)?;
    }
    save(&doc, out)?;
    Ok(inputs.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::{images_to_pdf, page_size};
    use pdfium_render::prelude::PdfPageObjectsCommon;
    use std::path::Path;

    /// pdfium bound from target/deps, or false (the test is skipped).
    fn ready() -> bool {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/deps");
        if !pdfium_render::prelude::Pdfium::pdfium_platform_library_name_at_path(&dir).exists() {
            eprintln!("skipped: no pdfium in target/deps (run scripts/fetch-deps)");
            return false;
        }
        crate::pdf::init(&dir);
        true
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
    fn page_size_is_96_dpi_capped_at_14400_points() {
        assert_eq!(page_size(200, 100), (150.0, 75.0));
        assert_eq!(page_size(30_000, 15_000), (14_400.0, 7_200.0));
    }

    #[test]
    fn images_to_pdf_makes_one_page_per_image() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (png, jpg) = (dir.path().join("a.png"), dir.path().join("b.jpg"));
        image::RgbImage::new(200, 100).save(&png).unwrap();
        image::RgbImage::new(50, 150).save(&jpg).unwrap();
        let out = dir.path().join("out.pdf");
        assert_eq!(images_to_pdf(&[png, jpg], &out), Ok(2));
        let pdfium = crate::pdf_edit::pdfium().unwrap();
        let _lock = crate::pdf::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = pdfium.load_pdf_from_file(&out, None).unwrap();
        assert_eq!(doc.pages().len(), 2);
        let page = doc.pages().get(0).unwrap();
        let ratio = page.width().value / page.height().value;
        assert!((ratio - 2.0).abs() < 0.02, "{ratio}");
        assert_eq!(page.objects().len(), 1);
    }

    #[test]
    fn images_to_pdf_never_replaces_a_file() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        image::RgbImage::new(20, 10).save(&png).unwrap();
        let out = dir.path().join("out.pdf");
        std::fs::write(&out, b"keep me").unwrap();
        assert!(images_to_pdf(&[png], &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"keep me");
    }

    #[test]
    fn images_to_pdf_refuses_a_file_that_is_not_an_image() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        image::RgbImage::new(20, 10).save(&png).unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "just some words, no picture here").unwrap();
        let out = dir.path().join("out.pdf");
        let error = images_to_pdf(&[png, text], &out).unwrap_err();
        assert!(
            error.ends_with("notes.txt: not an image the PDF maker can read"),
            "{error}"
        );
        assert_eq!(names(dir.path()), ["a.png", "notes.txt"]);
    }

    #[test]
    fn too_large_images_are_refused_before_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let wide = dir.path().join("wide.png");
        image::GrayImage::new(30_001, 1).save(&wide).unwrap();
        let error = super::read_image(&wide).unwrap_err();
        assert!(error.ends_with("wide.png: image too large"), "{error}");
    }

    #[test]
    fn images_to_pdf_needs_an_image() {
        let dir = tempfile::tempdir().unwrap();
        assert!(images_to_pdf(&[], &dir.path().join("out.pdf")).is_err());
    }
}
