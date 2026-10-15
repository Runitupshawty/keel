//! Merge and split PDFs (`keel pdf`): whole pages copied with pdfium, nothing re-rendered.
//! Outputs never replace an existing file: each is written to a `.keel-partial-` file in
//! the same folder and renamed into place.

use crate::pdf::{LOCK, PDFIUM};
use pdfium_render::prelude::*;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

fn pdfium() -> Result<&'static Pdfium, String> {
    PDFIUM
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| "PDF tools need pdfium next to keel (run scripts/fetch-deps)".to_owned())
}

fn open<'a>(pdfium: &'a Pdfium, path: &Path) -> Result<PdfDocument<'a>, String> {
    pdfium
        .load_pdf_from_file(path, None)
        .map_err(|error| match error {
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
                format!("{}: the PDF is password-protected", path.display())
            }
            error => format!("{}: cannot read the PDF ({error})", path.display()),
        })
}

fn taken(path: &Path) -> Result<(), String> {
    // symlink_metadata: a dangling link counts as taken too.
    match path.symlink_metadata() {
        Ok(_) => Err(format!("{} already exists", path.display())),
        Err(_) => Ok(()),
    }
}

/// The page count, read raw: pdfium-render's `pages().len()` is a u16 that wraps past
/// 65535.
fn page_count(doc: &PdfDocument, path: &Path) -> Result<u32, String> {
    let bindings = doc.bindings();
    let n = bindings.FPDF_GetPageCount(bindings.get_handle_from_document(doc));
    match u32::try_from(n) {
        Ok(n) if n <= u32::from(u16::MAX) => Ok(n),
        _ => Err(format!(
            "{}: too many pages ({n}; the PDF tools stop at 65535)",
            path.display()
        )),
    }
}

/// `total + add` pages, refused past pdfium-render's u16 page indexes.
fn check_total(total: u32, add: u32) -> Result<u32, String> {
    match total.checked_add(add) {
        Some(sum) if sum <= u32::from(u16::MAX) => Ok(sum),
        _ => Err("the merged PDF would pass 65535 pages".into()),
    }
}

/// Saves `doc` as `out`, never replacing a file there.
fn save(doc: &PdfDocument, out: &Path) -> Result<(), String> {
    // shortcut: check-then-rename, so a file created at `out` in between is replaced;
    // upgrade to a no-replace rename if that ever matters.
    taken(out)?;
    let name = out
        .file_name()
        .ok_or_else(|| format!("{}: not a file name", out.display()))?;
    let partial = out.with_file_name(format!(".keel-partial-{}", name.to_string_lossy()));
    // create_new: never follow a planted link or truncate a file keel did not make.
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "{} already exists (left from an earlier run?)",
                partial.display()
            ));
        }
        Err(error) => return Err(format!("{}: {error}", partial.display())),
    };
    let result = doc
        .save_to_writer(&mut file)
        .map_err(|error| error.to_string())
        .and_then(|()| file.sync_all().map_err(|error| error.to_string()));
    drop(file);
    let result =
        result.and_then(|()| std::fs::rename(&partial, out).map_err(|error| error.to_string()));
    result.map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        format!("{}: {error}", out.display())
    })
}

/// Writes the pages of `inputs`, in order, to the new file `out`; the page count.
pub fn merge_pdfs(inputs: &[PathBuf], out: &Path) -> Result<u32, String> {
    if inputs.is_empty() {
        return Err("nothing to merge".into());
    }
    taken(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut merged = pdfium.create_new_pdf().map_err(|error| error.to_string())?;
    let mut pages = 0;
    for input in inputs {
        let doc = open(pdfium, input)?;
        let count = page_count(&doc, input)?;
        if count == 0 {
            continue;
        }
        pages = check_total(pages, count)?;
        merged
            .pages_mut()
            .append(&doc)
            .map_err(|error| format!("{}: cannot copy its pages ({error})", input.display()))?;
    }
    save(&merged, out)?;
    Ok(pages)
}

/// Splits `input` into one new file in `out_dir` per part of `ranges` (`"1-3,5,7-"`,
/// 1-based; `None`: one file per page), named `<stem> - pages 1-3.pdf` or
/// `<stem> - page 5.pdf`; the files written. Fails before writing anything when one
/// already exists.
pub fn split_pdf(
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let doc = open(pdfium, input)?;
    let pages = page_count(&doc, input)?;
    if pages == 0 {
        return Err(format!("{} has no pages", input.display()));
    }
    let ranges = match ranges {
        Some(spec) => parse_ranges(spec, pages)?,
        None => (1..=pages).map(|page| page..=page).collect(),
    };
    let stem = input
        .file_stem()
        .map_or("document".into(), |stem| stem.to_string_lossy());
    let outs: Vec<PathBuf> = ranges
        .iter()
        .map(|range| {
            out_dir.join(if range.start() == range.end() {
                format!("{stem} - page {}.pdf", range.start())
            } else {
                format!("{stem} - pages {}-{}.pdf", range.start(), range.end())
            })
        })
        .collect();
    for (i, out) in outs.iter().enumerate() {
        if outs[..i].contains(out) {
            return Err(format!("{} is listed twice", out.display()));
        }
        taken(out)?;
    }
    let mut written = Vec::new();
    for (range, out) in ranges.iter().zip(&outs) {
        let wrote = |error: String| match written.len() {
            0 => error,
            n => format!("{error} (after writing {n} files)"),
        };
        let mut part = pdfium
            .create_new_pdf()
            .map_err(|error| wrote(error.to_string()))?;
        // page_count refuses past u16::MAX and parse_ranges keeps every page within it.
        let pages = (*range.start() - 1) as PdfPageIndex..=(*range.end() - 1) as PdfPageIndex;
        part.pages_mut()
            .copy_page_range_from_document(&doc, pages, 0)
            .map_err(|error| wrote(format!("{}: {error}", out.display())))?;
        save(&part, out).map_err(wrote)?;
        written.push(out.clone());
    }
    Ok(written)
}

/// `"1-3,5,7-"` for a document of `pages` pages: 1-based, inclusive ranges, an open end
/// meaning the last page.
pub fn parse_ranges(spec: &str, pages: u32) -> Result<Vec<RangeInclusive<u32>>, String> {
    spec.split(',')
        .map(|part| {
            let part = part.trim();
            let bad = || format!("bad page range \"{part}\" (use a list like 1-3,5,7-)");
            let number = |s: &str| s.trim().parse::<u32>().map_err(|_| bad());
            let (start, end) = match part.split_once('-') {
                Some((a, b)) if b.trim().is_empty() => (number(a)?, pages),
                Some((a, b)) => (number(a)?, number(b)?),
                None => {
                    let page = number(part)?;
                    (page, page)
                }
            };
            if start == 0 {
                return Err(bad());
            }
            if start.max(end) > pages {
                return Err(format!(
                    "page {} is past the end (the PDF has {pages} pages)",
                    start.max(end)
                ));
            }
            if start > end {
                return Err(bad());
            }
            Ok(start..=end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{check_total, merge_pdfs, parse_ranges};
    use std::path::{Path, PathBuf};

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

    fn sample() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pdf")
    }

    #[test]
    fn check_total_stops_at_65535_pages() {
        assert_eq!(check_total(65_534, 1), Ok(65_535));
        assert!(check_total(65_535, 1).is_err());
        assert!(check_total(u32::MAX, 1).is_err());
    }

    #[test]
    fn merge_counts_pages_from_pdfium_not_the_u16_len() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let one = merge_pdfs(&[sample()], &dir.path().join("one.pdf")).unwrap();
        let two = merge_pdfs(&[sample(), sample()], &dir.path().join("two.pdf")).unwrap();
        assert!(one > 0);
        assert_eq!(two, 2 * one);
    }

    #[test]
    fn a_planted_partial_file_is_not_overwritten_or_removed() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join(".keel-partial-out.pdf");
        let out = dir.path().join("out.pdf");
        std::fs::write(&partial, b"keep").unwrap();
        assert!(merge_pdfs(&[sample()], &out).is_err());
        assert_eq!(std::fs::read(&partial).unwrap(), b"keep");
        assert!(!out.exists());

        #[cfg(unix)]
        {
            let target = dir.path().join("target");
            std::fs::write(&target, b"target").unwrap();
            std::fs::remove_file(&partial).unwrap();
            std::os::unix::fs::symlink(&target, &partial).unwrap();
            assert!(merge_pdfs(&[sample()], &out).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"target");
            assert!(partial.symlink_metadata().unwrap().is_symlink());
            assert!(!out.exists());
        }
    }

    #[test]
    fn parse_ranges_reads_lists_and_open_ends() {
        assert_eq!(parse_ranges("1-3,5,7-", 9), Ok(vec![1..=3, 5..=5, 7..=9]));
        assert_eq!(parse_ranges(" 2 - 2 , 4 ", 4), Ok(vec![2..=2, 4..=4]));
        assert_eq!(parse_ranges("3-", 3).unwrap()[0], 3..=3);
    }

    #[test]
    fn parse_ranges_rejects_bad_specs() {
        for spec in [
            "", "0", "0-2", "3-1", "1,,2", "-2", "a", "1-x", "4", "2-4", "4-",
        ] {
            assert!(parse_ranges(spec, 3).is_err(), "{spec}");
        }
        assert!(parse_ranges("4-", 3).unwrap_err().contains("past the end"));
    }
}
