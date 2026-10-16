//! Merge, split, rotate and remove pages of PDFs (`keel pdf`): whole pages copied with pdfium,
//! nothing re-rendered; and pages rendered to PNG images. Outputs never replace an existing file: each is written to a
//! `.keel-partial-` file in the same folder and renamed into place.

use crate::pdf::{LOCK, PDFIUM};
use pdfium_render::prelude::*;
use std::ffi::OsString;
use std::io::{self, Read};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// The `.keel-partial-` file `write_new` made and has not yet renamed or removed; one at a
/// time, as every caller holds pdfium's `LOCK`.
static OWNED_PARTIAL: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Removes the partial file this process made and still owns, if any: an edit child calls it
/// when its parent is gone. Never `out` itself, and never a partial `write_new` did not create.
/// The lock comes back held: kept until exit, `write_new` makes no new partial in between.
pub(crate) fn remove_owned_partial() -> std::sync::MutexGuard<'static, Option<PathBuf>> {
    let mut owned = OWNED_PARTIAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(partial) = owned.take() {
        let _ = std::fs::remove_file(partial);
    }
    owned
}

/// Set by an edit child: `made` then reports each file it creates, so its parent removes
/// exactly those if the child dies half-way (`run_child`).
pub(crate) static REPORT_MADE: AtomicBool = AtomicBool::new(false);

/// Starts a `made` report on the child's stderr; the path's bytes and a NUL follow.
const MADE: &[u8] = b"keel-made\t";

/// Reports `path` on stderr as `keel-made\t<path bytes>\0\n` when this is an edit child.
fn made(path: &Path) {
    if REPORT_MADE.load(Ordering::Relaxed) {
        use std::io::Write;
        let mut line = MADE.to_vec();
        line.extend_from_slice(path.as_os_str().as_encoded_bytes());
        line.extend_from_slice(b"\0\n");
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(&line).and_then(|()| stderr.flush());
    }
}

/// The paths `made` reported in a child's `stderr`; every other line is ignored.
fn made_paths(stderr: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut rest = stderr;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix(MADE) {
            // No NUL: the child died mid-report, and the path may be cut short.
            let Some(end) = tail.iter().position(|&b| b == 0) else {
                break;
            };
            if end > 0 {
                // SAFETY: the child is this same executable and wrote these with as_encoded_bytes.
                paths.push(PathBuf::from(unsafe {
                    OsString::from_encoded_bytes_unchecked(tail[..end].to_vec())
                }));
            }
            rest = &tail[end + 1..];
        }
        match rest.iter().position(|&b| b == b'\n') {
            Some(i) => rest = &rest[i + 1..],
            None => break,
        }
    }
    paths
}

/// `paths` for a child's stdin: each path's bytes and a NUL, then one more NUL.
fn encode_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_os_str().as_encoded_bytes());
        bytes.push(0);
    }
    bytes.push(0);
    bytes
}

/// The paths `encode_paths` wrote to `r`, read up to the closing NUL and no further; refused
/// when empty, unterminated or over 64 MiB.
pub(crate) fn read_paths(r: &mut impl Read) -> io::Result<Vec<PathBuf>> {
    const MAX: usize = 64 << 20;
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let (mut paths, mut entry, mut total) = (Vec::new(), Vec::new(), 0);
    // One byte per read, so nothing past the list is consumed (stdin is buffered anyway).
    let mut byte = [0];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Err(bad("the path list ends early")),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        total += 1;
        if total > MAX {
            return Err(bad("the path list is over 64 MiB"));
        }
        if byte[0] != 0 {
            entry.push(byte[0]);
        } else if entry.is_empty() {
            return match paths.is_empty() {
                true => Err(bad("no paths")),
                false => Ok(paths),
            };
        } else {
            let entry = std::mem::take(&mut entry);
            // SAFETY: the parent is this same executable and wrote these with as_encoded_bytes.
            paths.push(PathBuf::from(unsafe {
                OsString::from_encoded_bytes_unchecked(entry)
            }));
        }
    }
}

pub(crate) fn pdfium() -> Result<&'static Pdfium, String> {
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

/// `taken`, and also refused when `out`'s hidden partial is left from an earlier run, so a
/// multi-file job fails before writing its first file rather than halfway.
pub(crate) fn free(out: &Path) -> Result<(), String> {
    taken(out)?;
    let partial = partial_of(out)?;
    match partial.symlink_metadata() {
        Ok(_) => Err(format!(
            "{} already exists (left from an earlier run?)",
            partial.display()
        )),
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

/// The `.keel-partial-<name>` file `save` writes before renaming it to `out`, the name cut on
/// a char boundary to at most 241 bytes so the whole partial name fits 255 bytes.
pub(crate) fn partial_of(out: &Path) -> Result<PathBuf, String> {
    let name = out
        .file_name()
        .ok_or_else(|| format!("{}: not a file name", out.display()))?
        .to_string_lossy();
    // shortcut: two outputs sharing their first 241 bytes in one folder share a partial, so
    // create_new refuses the second while the first is written; hash the tail if that matters.
    let mut end = name.len().min(255 - 14);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Ok(out.with_file_name(format!(".keel-partial-{}", &name[..end])))
}

/// `stem` cut on a char boundary to at most 217 bytes, so `.keel-partial-` (14) + it + the
/// longest part suffix ` - pages 65535-65535.pdf` (24) fits a 255-byte file name.
pub fn part_stem(stem: &str) -> String {
    let mut end = stem.len().min(255 - 14 - 24);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem[..end].to_owned()
}

/// Saves `doc` as `out`, never replacing a file there.
pub(crate) fn save(doc: &PdfDocument, out: &Path) -> Result<(), String> {
    write_new(out, |file| {
        doc.save_to_writer(file).map_err(|error| error.to_string())
    })
}

/// Writes `out` with `write`, through a `.keel-partial-` file, never replacing a file there.
fn write_new(
    out: &Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<(), String>,
) -> Result<(), String> {
    // shortcut: check-then-rename, so a file created at `out` in between is replaced;
    // upgrade to a no-replace rename if that ever matters.
    taken(out)?;
    let partial = partial_of(out)?;
    // Held across the create, so `remove_owned_partial` never misses a partial just made.
    let mut owned = OWNED_PARTIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    *owned = Some(partial.clone());
    drop(owned);
    // shortcut: a child killed between create_new and this report leaves the partial; free()
    // names it on the next run. Report before create_new if that ever matters.
    made(&partial);
    let result = write(&mut file).and_then(|()| file.sync_all().map_err(|error| error.to_string()));
    drop(file);
    // Held across the rename and the cleanup, so remove_owned_partial never races either.
    let mut owned = OWNED_PARTIAL.lock().unwrap_or_else(|e| e.into_inner());
    let result =
        result.and_then(|()| std::fs::rename(&partial, out).map_err(|error| error.to_string()));
    let result = result.map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        format!("{}: {error}", out.display())
    });
    *owned = None;
    result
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

/// `merge_pdfs` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn merge_pdfs_cancellable(
    inputs: &[PathBuf],
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => merge_in_child(&program, inputs, out, cancel),
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => merge_pdfs(inputs, out),
    }
}

/// Runs `program --pdf-merge-child out`, `inputs` on its stdin, until it exits or `cancel`
/// is set.
fn merge_in_child(
    program: &Path,
    inputs: &[PathBuf],
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let args = [crate::pdf::MERGE_ARG.as_ref(), out.as_os_str()];
    let input = Some(encode_paths(inputs));
    count_in_child(program, &args, input, out, "the PDF merger", cancel)
}

/// Runs a child that writes `out` and prints a count; a cancelled or crashed child's
/// half-written `.keel-partial-` file is removed.
fn count_in_child(
    program: &Path,
    args: &[&std::ffi::OsStr],
    input: Option<Vec<u8>>,
    out: &Path,
    what: &str,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let cleanup = |made: &[PathBuf]| {
        // Only the partial this child reported: one of the same name may be another job's.
        let partial = partial_of(out).ok();
        for path in made.iter().filter(|p| partial.as_ref() == Some(*p)) {
            let _ = std::fs::remove_file(path);
        }
    };
    // Exit 0: the child already renamed or removed its partial, so nothing to clean up.
    run_child(program, args, input, what, cancel, cleanup)?
        .trim()
        .parse()
        .map_err(|_| format!("{what} crashed"))
}

/// `run_child`'s cleanup for split and images: the files the child reported in `out_dir`
/// (its partial in flight and the parts or PNGs written so far) are removed.
fn remove_made(out_dir: &Path) -> impl FnOnce(&[PathBuf]) + '_ {
    move |made| {
        for path in made.iter().filter(|p| p.parent() == Some(out_dir)) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `rotate_pdf` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn rotate_pdf_cancellable(
    input: &Path,
    pages: Option<&str>,
    degrees: u32,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let degrees = degrees.to_string();
            let mut args = vec![
                crate::pdf::ROTATE_ARG.as_ref(),
                input.as_os_str(),
                out.as_os_str(),
                degrees.as_ref(),
            ];
            args.extend(pages.map(std::ffi::OsStr::new));
            count_in_child(&program, &args, None, out, "the PDF rotator", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => rotate_pdf(input, pages, degrees, out),
    }
}

/// `number_pages` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn number_pages_cancellable(
    input: &Path,
    pages: Option<&str>,
    start: u32,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let start = start.to_string();
            let mut args = vec![
                crate::pdf::NUMBER_ARG.as_ref(),
                input.as_os_str(),
                out.as_os_str(),
                start.as_ref(),
            ];
            args.extend(pages.map(std::ffi::OsStr::new));
            count_in_child(&program, &args, None, out, "the PDF page numberer", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => number_pages(input, pages, start, out),
    }
}

/// `stamp_pages` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn stamp_pages_cancellable(
    input: &Path,
    pages: Option<&str>,
    text: &str,
    at: &str,
    size: u32,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let size = size.to_string();
            let mut args = vec![
                crate::pdf::STAMP_ARG.as_ref(),
                input.as_os_str(),
                out.as_os_str(),
                at.as_ref(),
                size.as_ref(),
                text.as_ref(),
            ];
            args.extend(pages.map(std::ffi::OsStr::new));
            count_in_child(&program, &args, None, out, "the PDF stamper", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => stamp_pages(input, pages, text, at, size, out),
    }
}

/// `remove_pages` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn remove_pages_cancellable(
    input: &Path,
    pages: &str,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let args = [
                crate::pdf::REMOVE_ARG.as_ref(),
                input.as_os_str(),
                out.as_os_str(),
                pages.as_ref(),
            ];
            count_in_child(&program, &args, None, out, "the PDF page remover", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => remove_pages(input, pages, out),
    }
}

/// `extract_pages` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn extract_pages_cancellable(
    input: &Path,
    pages: &str,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let args = [
                crate::pdf::EXTRACT_ARG.as_ref(),
                input.as_os_str(),
                out.as_os_str(),
                pages.as_ref(),
            ];
            count_in_child(&program, &args, None, out, "the PDF page extractor", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => extract_pages(input, pages, out),
    }
}

/// `insert_pages` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn insert_pages_cancellable(
    base: &Path,
    from: &Path,
    at: u32,
    pages: Option<&str>,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => {
            let at = at.to_string();
            let mut args = vec![
                crate::pdf::INSERT_ARG.as_ref(),
                base.as_os_str(),
                out.as_os_str(),
                from.as_os_str(),
                at.as_ref(),
            ];
            args.extend(pages.map(std::ffi::OsStr::new));
            count_in_child(&program, &args, None, out, "the PDF page inserter", cancel)
        }
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => insert_pages(base, from, at, pages, out),
    }
}

/// `split_pdf` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests). A
/// cancelled or crashed child's parts and `.keel-partial-` file are removed.
pub fn split_pdf_cancellable(
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => split_in_child(&program, input, ranges, out_dir, cancel),
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => split_pdf(input, ranges, out_dir),
    }
}

/// Runs `program --pdf-split-child input out_dir [ranges]` until it exits or `cancel` is set.
fn split_in_child(
    program: &Path,
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    let mut args = vec![
        crate::pdf::SPLIT_ARG.as_ref(),
        input.as_os_str(),
        out_dir.as_os_str(),
    ];
    args.extend(ranges.map(std::ffi::OsStr::new));
    let cleanup = remove_made(out_dir);
    let text = run_child(program, &args, None, "the PDF splitter", cancel, cleanup)?;
    Ok(text.lines().map(PathBuf::from).collect())
}

/// `pdf_to_images` in the `isolate_pdf_text` child when there is one, so `cancel` kills it
/// and pdfium's lock stays free for previews; in this process otherwise (tests). A
/// cancelled or crashed child's PNGs and `.keel-partial-` file are removed.
pub fn pdf_to_images_cancellable(
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
    dpi: u32,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => images_in_child(&program, input, ranges, out_dir, dpi, cancel),
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => pdf_to_images(input, ranges, out_dir, dpi),
    }
}

/// `pdf_to_text` in the `isolate_pdf_text` child when there is one, so `cancel` kills it and
/// pdfium's lock stays free for previews; in this process otherwise (tests). A
/// cancelled or crashed child's `.keel-partial-` file is removed.
pub fn pdf_to_text_cancellable(
    input: &Path,
    pages: Option<&str>,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => text_file_in_child(&program, input, pages, out, cancel),
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => pdf_to_text(input, pages, out),
    }
}

/// Runs `program --pdf-text-file-child input out [pages]` until it exits or `cancel` is set.
fn text_file_in_child(
    program: &Path,
    input: &Path,
    pages: Option<&str>,
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let mut args = vec![
        crate::pdf::TEXT_FILE_ARG.as_ref(),
        input.as_os_str(),
        out.as_os_str(),
    ];
    args.extend(pages.map(std::ffi::OsStr::new));
    count_in_child(program, &args, None, out, "the PDF text reader", cancel)
}

/// `images_to_pdf` in the `isolate_pdf_text` child when there is one, so `cancel` kills it
/// and pdfium's lock stays free for previews; in this process otherwise (tests).
pub fn images_to_pdf_cancellable(
    inputs: &[PathBuf],
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let child = crate::pdf::CHILD
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match child {
        Some(program) => from_images_in_child(&program, inputs, out, cancel),
        None if cancel.load(Ordering::Relaxed) => Err("operation cancelled".into()),
        None => crate::images_to_pdf(inputs, out),
    }
}

/// Runs `program --pdf-from-images-child out`, `inputs` on its stdin, until it exits or
/// `cancel` is set.
fn from_images_in_child(
    program: &Path,
    inputs: &[PathBuf],
    out: &Path,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    let args = [crate::pdf::FROM_IMAGES_ARG.as_ref(), out.as_os_str()];
    let input = Some(encode_paths(inputs));
    count_in_child(program, &args, input, out, "the PDF maker", cancel)
}

/// Runs `program --pdf-images-child input out_dir dpi [ranges]` until it exits or `cancel`
/// is set.
fn images_in_child(
    program: &Path,
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
    dpi: u32,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    let dpi = dpi.to_string();
    let mut args = vec![
        crate::pdf::IMAGES_ARG.as_ref(),
        input.as_os_str(),
        out_dir.as_os_str(),
        dpi.as_ref(),
    ];
    args.extend(ranges.map(std::ffi::OsStr::new));
    let cleanup = remove_made(out_dir);
    let text = run_child(
        program,
        &args,
        None,
        "the PDF page renderer",
        cancel,
        cleanup,
    )?;
    Ok(text.lines().map(PathBuf::from).collect())
}

/// Runs `program args`, `input` written to its stdin, until it exits or `cancel` is set
/// (then kills it); stdout on exit 0, the error stdout names on exit 2. `cleanup` runs on
/// every other end (cancel, a signal, an unknown exit code, a wait error), given the files
/// the child reported making (`made`): the child cleans up after itself only on 0 and 2.
fn run_child(
    program: &Path,
    args: &[&std::ffi::OsStr],
    input: Option<Vec<u8>>,
    what: &str,
    cancel: &AtomicBool,
    cleanup: impl FnOnce(&[PathBuf]),
) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(program);
    command
        .args(args)
        // Open until this returns, after `input`: the child sees EOF when this process is gone.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group: a terminal's Ctrl-C ends keel only, and the child, seeing its
    // stdin close, removes its own partial file instead of dying half-way through it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{what} did not start: {e}"))?;
    let stdin = child.stdin.take();
    // Written on a thread, so a child that never reads cannot block a cancel; the thread hands
    // the pipe back to keep it open. A failed write means the child is gone, and its exit
    // status says how (a child short of its list exits 64, reported as a crash).
    let _stdin = std::thread::spawn(move || {
        let mut stdin = stdin;
        if let (Some(pipe), Some(input)) = (stdin.as_mut(), input) {
            use std::io::Write;
            let _ = pipe.write_all(&input).and_then(|()| pipe.flush());
        }
        stdin
    });
    // Drain both pipes on threads so a full pipe never stalls the child.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let ended = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Err("operation cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("{what}: {e}"));
            }
        }
    };
    let error = match ended {
        Ok(status) => {
            let text = String::from_utf8_lossy(&stdout.join().unwrap_or_default()).into_owned();
            match status.code() {
                Some(0) => return Ok(text),
                Some(2) => return Err(text.trim_end().to_owned()),
                // A signal, or anything the child never says.
                _ => format!("{what} crashed"),
            }
        }
        Err(error) => error,
    };
    // The child is keel itself, with no children of its own: its stderr ends when it does.
    cleanup(&made_paths(&stderr.join().unwrap_or_default()));
    Err(error)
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
    let stem = part_stem(
        &input
            .file_stem()
            .map_or("document".into(), |stem| stem.to_string_lossy()),
    );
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
        free(out)?;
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
        made(out);
        written.push(out.clone());
    }
    Ok(written)
}

/// Renders the pages `ranges` lists (`"1-3,5,7-"`, 1-based; `None`: every page) of `input`
/// at `dpi` (36 to 600) to one new PNG per page in `out_dir`, named `<stem> - page 5.png`;
/// the files written. Fails before writing anything when one already exists, and removes
/// the PNGs it wrote when a later page fails.
pub fn pdf_to_images(
    input: &Path,
    ranges: Option<&str>,
    out_dir: &Path,
    dpi: u32,
) -> Result<Vec<PathBuf>, String> {
    if !(36..=600).contains(&dpi) {
        return Err(format!("the resolution must be 36 to 600 dpi, not {dpi}"));
    }
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let doc = open(pdfium, input)?;
    let pages = page_count(&doc, input)?;
    if pages == 0 {
        return Err(format!("{} has no pages", input.display()));
    }
    let mut numbers: Vec<u32> = match ranges {
        Some(spec) => parse_ranges(spec, pages)?.into_iter().flatten().collect(),
        None => (1..=pages).collect(),
    };
    let mut seen = std::collections::HashSet::new();
    numbers.retain(|page| seen.insert(*page));
    // part_stem leaves room for ` - pages 65535-65535.pdf`, longer than ` - page 65535.png`.
    let stem = part_stem(
        &input
            .file_stem()
            .map_or("document".into(), |stem| stem.to_string_lossy()),
    );
    let outs: Vec<PathBuf> = numbers
        .iter()
        .map(|page| out_dir.join(format!("{stem} - page {page}.png")))
        .collect();
    for out in &outs {
        free(out)?;
    }
    let mut written = Vec::new();
    for (page, out) in numbers.iter().zip(&outs) {
        if let Err(error) = page_png(&doc, *page, dpi, out) {
            for file in &written {
                let _ = std::fs::remove_file(file);
            }
            return Err(error);
        }
        made(out);
        written.push(out.clone());
    }
    Ok(written)
}

/// The most text `pdf_to_text` writes.
const MAX_TEXT_BYTES: u64 = 256 * 1024 * 1024;

/// Writes the text of the pages `pages` lists (`"1-3,5,7-"`, 1-based; `None`: every page) of
/// `input` to the new UTF-8 file `out`, line ends as `\n` and a form feed after every page
/// (as pdftotext does); the pages written. Never replaces a file, and leaves nothing on failure.
pub fn pdf_to_text(input: &Path, pages: Option<&str>, out: &Path) -> Result<u32, String> {
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (doc, count) = open_for_edit(pdfium, input)?;
    let listed = listed_pages(pages, count)?;
    write_new(out, |file| {
        use std::io::Write;
        let mut writer = std::io::BufWriter::new(file);
        let mut total = 0u64;
        for &index in &listed {
            let failed = |error: PdfiumError| format!("page {}: {error}", u32::from(index) + 1);
            let page = doc.pages().get(index).map_err(failed)?;
            let mut text = page_text(&doc, &page, MAX_TEXT_BYTES - total)
                .map_err(|error| format!("page {}: {error}", u32::from(index) + 1))?;
            text.push('\x0c');
            total += text.len() as u64;
            if total > MAX_TEXT_BYTES {
                return Err("the text is over 256 MiB".into());
            }
            writer
                .write_all(text.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        writer.flush().map_err(|error| error.to_string())
    })?;
    Ok(listed.len() as u32)
}

/// Every character of `page` as text, line ends as `\n`; refused, before anything is read,
/// when it could pass `budget` bytes. Not `text().all()`: that clips to the rotated page box
/// and drops the whole page on one bad UTF-16 unit.
fn page_text(doc: &PdfDocument, page: &PdfPage, budget: u64) -> Result<String, String> {
    struct Closed<'a>(&'a dyn PdfiumLibraryBindings, FPDF_TEXTPAGE);
    impl Drop for Closed<'_> {
        fn drop(&mut self) {
            self.0.FPDFText_ClosePage(self.1);
        }
    }
    let b = doc.bindings();
    let tp = b.FPDFText_LoadPage(b.get_handle_from_page(page));
    if tp.is_null() {
        return Err("cannot read its text".into());
    }
    let tp = Closed(b, tp);
    let n = b.FPDFText_CountChars(tp.1);
    let Ok(count) = u64::try_from(n) else {
        return Err("cannot count its characters".into());
    };
    // A UTF-16 unit is at most 3 UTF-8 bytes.
    if count * 3 > budget {
        return Err("the text is over 256 MiB".into());
    }
    let mut buf = vec![0u16; count as usize + 1];
    b.FPDFText_GetText(tp.1, 0, n, buf.as_mut_ptr());
    drop(tp);
    // The last unit stays 0, so there is always a NUL to cut at.
    let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    Ok(unix_lines(&String::from_utf16_lossy(&buf[..end])))
}

/// `s` with `\r\n` and a lone `\r` as `\n`, in one pass.
fn unix_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            chars.next_if_eq(&'\n');
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Writes page `page` (1-based) of `doc` to the new PNG `out` at `dpi`, scaled down so no
/// side passes 10,000 pixels and the picture stays under 100 megapixels.
fn page_png(doc: &PdfDocument, page: u32, dpi: u32, out: &Path) -> Result<(), String> {
    const MAX_SIDE: f32 = 10_000.0;
    const MAX_PIXELS: f32 = 100_000_000.0;
    let fail = |error: String| format!("{}: {error}", out.display());
    // page_count refuses past u16::MAX and parse_ranges keeps every page within it.
    let pdf_page = doc
        .pages()
        .get((page - 1) as PdfPageIndex)
        .map_err(|error| fail(error.to_string()))?;
    let (w, h) = (
        pdf_page.width().value.max(1.0),
        pdf_page.height().value.max(1.0),
    );
    let scale = (dpi as f32 / 72.0)
        .min(MAX_SIDE / w.max(h))
        .min((MAX_PIXELS / (w * h)).sqrt());
    let image = pdf_page
        .render_with_config(&PdfRenderConfig::new().scale_page_by_factor(scale))
        .map_err(|error| fail(error.to_string()))?
        .as_image();
    write_new(out, |file| {
        use std::io::Write;
        let mut writer = std::io::BufWriter::new(file);
        image
            .write_to(&mut writer, image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        writer.flush().map_err(|error| error.to_string())
    })
}

/// The 0-based indexes of the pages `spec` lists (`None`: every page), each once, in order.
fn listed_pages(spec: Option<&str>, pages: u32) -> Result<Vec<PdfPageIndex>, String> {
    let pages: Vec<u32> = match spec {
        Some(spec) => parse_ranges(spec, pages)?.into_iter().flatten().collect(),
        None => (1..=pages).collect(),
    };
    // page_count refuses past u16::MAX and parse_ranges keeps every page within it.
    let mut listed: Vec<PdfPageIndex> = pages
        .into_iter()
        .map(|page| (page - 1) as PdfPageIndex)
        .collect();
    listed.sort_unstable();
    listed.dedup();
    Ok(listed)
}

/// Opens `input` for an edit: the document and its page count, refusing a PDF with no
/// pages.
fn open_for_edit<'a>(pdfium: &'a Pdfium, input: &Path) -> Result<(PdfDocument<'a>, u32), String> {
    let doc = open(pdfium, input)?;
    let pages = page_count(&doc, input)?;
    if pages == 0 {
        return Err(format!("{} has no pages", input.display()));
    }
    Ok((doc, pages))
}

/// Writes `input` to the new file `out` with the pages of `pages` (`"1-3,5,7-"`, 1-based;
/// `None`: every page) turned clockwise by `degrees` (90, 180 or 270) on top of their
/// current rotation; the number of pages turned.
pub fn rotate_pdf(
    input: &Path,
    pages: Option<&str>,
    degrees: u32,
    out: &Path,
) -> Result<u32, String> {
    if !matches!(degrees, 90 | 180 | 270) {
        return Err("rotate by 90, 180 or 270 degrees".into());
    }
    taken(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (doc, count) = open_for_edit(pdfium, input)?;
    let listed = listed_pages(pages, count)?;
    for &index in &listed {
        let mut page = doc
            .pages()
            .get(index)
            .map_err(|error| format!("{}: page {}: {error}", input.display(), index + 1))?;
        let current = page.rotation().map_or(0, |r| r.as_degrees() as u32);
        page.set_rotation(match (current + degrees) % 360 {
            90 => PdfPageRenderRotation::Degrees90,
            180 => PdfPageRenderRotation::Degrees180,
            270 => PdfPageRenderRotation::Degrees270,
            _ => PdfPageRenderRotation::None,
        });
    }
    save(&doc, out)?;
    Ok(listed.len() as u32)
}

/// Writes `input` to the new file `out` with a page number at the bottom centre of the pages
/// of `pages` (`"1-3,5,7-"`, 1-based; `None`: every page): page k gets `start + k - 1`, so
/// numbers follow the page's place in the document. The number of pages numbered.
pub fn number_pages(
    input: &Path,
    pages: Option<&str>,
    start: u32,
    out: &Path,
) -> Result<u32, String> {
    free(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut doc, count) = open_for_edit(pdfium, input)?;
    let listed = listed_pages(pages, count)?;
    // listed is never empty and sorted, so its last index numbers highest.
    if start
        .checked_add(u32::from(listed[listed.len() - 1]))
        .is_none()
    {
        return Err(format!("numbers from {start} would pass {}", u32::MAX));
    }
    let font = doc.fonts_mut().helvetica();
    let fail = |index: PdfPageIndex, error: PdfiumError| {
        format!("{}: page {}: {error}", input.display(), index + 1)
    };
    for &index in &listed {
        let mut page = doc.pages().get(index).map_err(|e| fail(index, e))?;
        let number = start + u32::from(index);
        let text = PdfPageTextObject::new(&doc, number, font, PdfPoints::new(10.0))
            .map_err(|e| fail(index, e))?;
        place(&mut page, text, Edge::Bottom).map_err(|e| fail(index, e))?;
    }
    save(&doc, out)?;
    Ok(listed.len() as u32)
}

/// Where [`place`] puts text on the page as a viewer shows it.
#[derive(Clone, Copy)]
enum Edge {
    Top,
    Center,
    Bottom,
}

/// Adds `text` to `page`, horizontally centred on the shown box (pdfium's bounding box:
/// the CropBox clipped to the MediaBox) at `edge`, turned to read upright under /Rotate.
fn place<'a>(
    page: &mut PdfPage<'a>,
    mut text: PdfPageTextObject<'a>,
    edge: Edge,
) -> Result<(), PdfiumError> {
    let size = text.bounds()?;
    let (mut w, mut h) = (size.width().value, size.height().value);
    // The glyph box sits around the baseline origin (descenders below it): move it to start
    // at the origin, which the placement below assumes.
    text.translate(-size.left(), -size.bottom())?;
    let shown = page.boundaries().bounding()?.bounds;
    let (left, bottom) = (shown.left().value, shown.bottom().value);
    let (right, top) = (shown.right().value, shown.top().value);
    let rotation = page.rotation()?;
    let (wide, tall) = match rotation {
        PdfPageRenderRotation::Degrees90 | PdfPageRenderRotation::Degrees270 => {
            (top - bottom, right - left)
        }
        _ => (right - left, top - bottom),
    };
    // Shrink text wider or taller than the shown page so it lands fully inside it.
    let side = 18f32.min(wide / 4.0).max(0.0);
    if w > wide - 2.0 * side || h > tall {
        let k = ((wide - 2.0 * side) / w).min(tall / h);
        text.scale(k, k)?;
        (w, h) = (w * k, h * k);
    }
    let m = 36f32.min((tall - h) / 2.0).max(0.0);
    // How far above the shown bottom edge the baseline sits, measured up the shown page.
    let up = match edge {
        Edge::Bottom => m,
        Edge::Top => tall - m - h,
        Edge::Center => (tall - h) / 2.0,
    };
    // /Rotate turns the page clockwise on screen, so the shown bottom is the unrotated
    // bottom, right, top or left edge; the text is turned to read upright there.
    let (x, y) = match rotation {
        PdfPageRenderRotation::None => ((left + right - w) / 2.0, bottom + up),
        PdfPageRenderRotation::Degrees90 => {
            text.rotate_counter_clockwise_degrees(90.0)?;
            (right - up, (bottom + top - w) / 2.0)
        }
        PdfPageRenderRotation::Degrees180 => {
            text.rotate_counter_clockwise_degrees(180.0)?;
            ((left + right + w) / 2.0, top - up)
        }
        PdfPageRenderRotation::Degrees270 => {
            text.rotate_clockwise_degrees(90.0)?;
            (left + up, (bottom + top + w) / 2.0)
        }
    };
    text.translate(PdfPoints::new(x), PdfPoints::new(y))?;
    page.objects_mut().add_text_object(text)?;
    Ok(())
}

/// Why `text` cannot be stamped with the built-in font (see `stamp_text_problem`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StampTextProblem {
    Empty,
    TooLong,
    Undrawable(char),
}

/// `None` when the built-in font can stamp the trimmed `text`: 1 to 200 characters, each
/// printable in WinAnsi (Latin-1 and the cp1252 extras such as the euro and smart quotes).
pub fn stamp_text_problem(text: &str) -> Option<StampTextProblem> {
    const CP1252: &str = "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ";
    let text = text.trim();
    if text.is_empty() {
        return Some(StampTextProblem::Empty);
    }
    if text.chars().count() > 200 {
        return Some(StampTextProblem::TooLong);
    }
    text.chars()
        .find(|&c| !matches!(c, ' '..='~' | '\u{a0}'..='\u{ff}') && !CP1252.contains(c))
        .map(StampTextProblem::Undrawable)
}

/// The trimmed `text` when the built-in font can draw it (`stamp_text_problem`).
fn stamp_text(text: &str) -> Result<&str, String> {
    match stamp_text_problem(text) {
        None => Ok(text.trim()),
        Some(StampTextProblem::Empty) => Err("--text is empty".into()),
        Some(StampTextProblem::TooLong) => Err("--text is longer than 200 characters".into()),
        Some(StampTextProblem::Undrawable(c)) => {
            Err(format!("--text: the built-in font cannot draw {c:?}"))
        }
    }
}

/// Writes `input` to the new file `out` with `text` in `size`-point Helvetica on the pages
/// of `pages` (`"1-3,5,7-"`, 1-based; `None`: every page), centred across the page at `at`
/// (`top`, `center` or `bottom`) as a viewer shows it. The number of pages stamped.
pub fn stamp_pages(
    input: &Path,
    pages: Option<&str>,
    text: &str,
    at: &str,
    size: u32,
    out: &Path,
) -> Result<u32, String> {
    let text = stamp_text(text)?;
    let edge = match at {
        "top" => Edge::Top,
        "center" => Edge::Center,
        "bottom" => Edge::Bottom,
        _ => return Err(format!("--at {at}: use top, center or bottom")),
    };
    if !(4..=200).contains(&size) {
        return Err(format!("--size {size}: use 4 to 200 points"));
    }
    free(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut doc, count) = open_for_edit(pdfium, input)?;
    let listed = listed_pages(pages, count)?;
    let font = doc.fonts_mut().helvetica();
    let fail = |index: PdfPageIndex, error: PdfiumError| {
        format!("{}: page {}: {error}", input.display(), index + 1)
    };
    for &index in &listed {
        let mut page = doc.pages().get(index).map_err(|e| fail(index, e))?;
        let object = PdfPageTextObject::new(&doc, text, font, PdfPoints::new(size as f32))
            .map_err(|e| fail(index, e))?;
        place(&mut page, object, edge).map_err(|e| fail(index, e))?;
    }
    save(&doc, out)?;
    Ok(listed.len() as u32)
}

/// Writes `input` to the new file `out` without the pages of `pages` (`"1-3,5,7-"`,
/// 1-based); the number of pages left. Refuses to remove every page.
pub fn remove_pages(input: &Path, pages: &str, out: &Path) -> Result<u32, String> {
    taken(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (doc, count) = open_for_edit(pdfium, input)?;
    let listed = listed_pages(Some(pages), count)?;
    if listed.len() as u32 >= count {
        return Err("that would remove every page".into());
    }
    // Highest first, so the indexes still to delete stay put.
    for &index in listed.iter().rev() {
        doc.pages()
            .get(index)
            .and_then(PdfPage::delete)
            .map_err(|error| format!("{}: page {}: {error}", input.display(), index + 1))?;
    }
    save(&doc, out)?;
    Ok(count - listed.len() as u32)
}

/// Writes the new file `out` with the pages of `input` that `pages` lists (`"3,1-2,5"`,
/// 1-based), in the order given, repeats kept; the number of pages written.
pub fn extract_pages(input: &Path, pages: &str, out: &Path) -> Result<u32, String> {
    free(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (doc, count) = open_for_edit(pdfium, input)?;
    let ranges = parse_ranges(pages, count)?;
    let extracted = pdfium.create_new_pdf().map_err(|error| error.to_string())?;
    let mut total = 0;
    let mut indexes = Vec::new();
    for range in ranges {
        total = check_total(total, range.end() - range.start() + 1)?;
        // page_count refuses past u16::MAX and parse_ranges keeps every page within it.
        indexes.extend(range.map(|page| (page - 1) as std::ffi::c_int));
    }
    import_batched(&extracted, &doc, count, indexes, 0, || {
        format!("{}: cannot copy its pages", input.display())
    })?;
    save(&extracted, out)?;
    Ok(total)
}

/// Copies `src`'s pages at `indexes` (0-based, in that order, repeats kept; each below
/// `src_count`) into `dest` before its page `at`. `error` gives the message when pdfium
/// refuses a batch (either document can be at fault).
fn import_batched(
    dest: &PdfDocument,
    src: &PdfDocument,
    src_count: u32,
    indexes: Vec<std::ffi::c_int>,
    mut at: std::ffi::c_int,
    error: impl Fn() -> String,
) -> Result<(), String> {
    // One pdfium import per batch copies the fonts and images its pages share once; a page
    // repeated within one import would share its annotations, so a repeat starts a new batch.
    let bindings = dest.bindings();
    let mut in_batch = vec![false; src_count as usize];
    let mut batch: Vec<std::ffi::c_int> = Vec::new();
    for index in indexes.into_iter().map(Some).chain([None]) {
        if let Some(i) = index.filter(|&i| !in_batch[i as usize]) {
            in_batch[i as usize] = true;
            batch.push(i);
            continue;
        }
        for &i in &batch {
            in_batch[i as usize] = false;
        }
        let len = batch.len() as std::ffi::c_int;
        let imported = bindings.FPDF_ImportPagesByIndex_vec(
            bindings.get_handle_from_document(dest),
            bindings.get_handle_from_document(src),
            std::mem::replace(&mut batch, index.into_iter().collect()),
            at,
        );
        if imported == 0 {
            return Err(error());
        }
        at += len;
        if let Some(i) = index {
            in_batch[i as usize] = true;
        }
    }
    Ok(())
}

/// Writes the new file `out`: `base`'s pages with the pages of `from` that `pages` lists
/// (`"3,1-2,5"`, 1-based, in the order given, repeats kept; `None`: every page) inserted
/// after `base`'s page `at` (0: before the first). The number of pages written.
pub fn insert_pages(
    base: &Path,
    from: &Path,
    at: u32,
    pages: Option<&str>,
    out: &Path,
) -> Result<u32, String> {
    free(out)?;
    let pdfium = pdfium()?;
    let _pdfium = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (doc, count) = open_for_edit(pdfium, base)?;
    let (other, other_count) = open_for_edit(pdfium, from)?;
    if at > count {
        return Err(format!(
            "{}: --at {at} is past the end (it has {count} pages)",
            base.display()
        ));
    }
    let mut total = count;
    let mut indexes = Vec::new();
    let ranges = parse_ranges(pages.unwrap_or("1-"), other_count)
        .map_err(|e| format!("{}: --pages: {e}", from.display()))?;
    for range in ranges {
        total = check_total(total, range.end() - range.start() + 1)?;
        // page_count refuses past u16::MAX and parse_ranges keeps every page within it.
        indexes.extend(range.map(|page| (page - 1) as std::ffi::c_int));
    }
    import_batched(
        &doc,
        &other,
        other_count,
        indexes,
        at as std::ffi::c_int,
        || {
            format!(
                "cannot insert the pages of {} into {}",
                from.display(),
                base.display()
            )
        },
    )?;
    save(&doc, out)?;
    Ok(total)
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
    use super::{check_total, merge_pdfs, parse_ranges, part_stem, pdf_to_images, pdf_to_text};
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
    fn long_stems_are_cut_to_fit_part_names() {
        for stem in ["a".repeat(300), "\u{e9}".repeat(150), "a\u{e9}".repeat(100)] {
            let cut = part_stem(&stem);
            assert!(cut.len() <= 217 && cut.len() >= 216, "{}", cut.len());
            assert!(stem.starts_with(&cut));
        }
        assert_eq!(part_stem("report"), "report");
        let fits = "a".repeat(217);
        assert_eq!(part_stem(&fits), fits);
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

    /// A `#!/bin/sh` script standing in for the merge child.
    #[cfg(unix)]
    fn fake_child(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("child.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn merge_with(body: &str, cancel: &std::sync::atomic::AtomicBool) -> Result<u32, String> {
        let dir = tempfile::tempdir().unwrap();
        let child = fake_child(dir.path(), body);
        super::merge_in_child(&child, &[sample()], &dir.path().join("out.pdf"), cancel)
    }

    #[cfg(unix)]
    #[test]
    fn merge_child_is_killed_on_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let result = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            merge_with("exec sleep 30", &cancel)
        });
        assert_eq!(result, Err("operation cancelled".into()));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn merge_child_error_is_reported() {
        let cancel = Default::default();
        let result = merge_with("echo 'x.pdf: cannot read the PDF'; exit 2", &cancel);
        assert_eq!(result, Err("x.pdf: cannot read the PDF".into()));
        assert_eq!(merge_with("echo 7", &cancel), Ok(7));
    }

    #[cfg(unix)]
    #[test]
    fn merge_child_crash_is_reported() {
        let result = merge_with("kill -9 $$", &Default::default());
        assert_eq!(result, Err("the PDF merger crashed".into()));
    }

    /// A sh line reporting `path` as `made` does.
    #[cfg(unix)]
    fn report(path: &Path) -> String {
        format!(r"printf 'keel-made\t%s\0\n' '{}' >&2", path.display())
    }

    /// `cancel` set after `ms` while `run` runs.
    #[cfg(unix)]
    fn cancel_after<T>(ms: u64, run: impl FnOnce(&std::sync::atomic::AtomicBool) -> T) -> T {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cancel = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(ms));
                cancel.store(true, Ordering::Relaxed);
            });
            run(&cancel)
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_crashed_child_never_removes_a_partial_it_did_not_make() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pdf");
        let partial = super::partial_of(&out).unwrap();
        // Another job's partial, being written while this child dies before making its own.
        std::fs::write(&partial, b"other job").unwrap();
        for body in ["exit 9", "kill -9 $$", "echo not-a-count"] {
            let child = fake_child(dir.path(), &format!("echo 'pdfium: noise' >&2; {body}"));
            let result = super::merge_in_child(&child, &[sample()], &out, &Default::default());
            assert_eq!(result, Err("the PDF merger crashed".into()), "{body}");
            assert_eq!(std::fs::read(&partial).unwrap(), b"other job", "{body}");
        }
        let child = fake_child(dir.path(), "exec sleep 30");
        let result = cancel_after(100, |cancel| {
            super::merge_in_child(&child, &[sample()], &out, cancel)
        });
        assert_eq!(result, Err("operation cancelled".into()));
        assert_eq!(std::fs::read(&partial).unwrap(), b"other job");
    }

    #[cfg(unix)]
    #[test]
    fn a_crashed_child_removes_the_partial_it_reported() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pdf");
        let partial = super::partial_of(&out).unwrap();
        let made = format!(
            "printf half > '{}'; {}",
            partial.display(),
            report(&partial)
        );
        let child = fake_child(dir.path(), &format!("{made}; kill -9 $$"));
        let result = super::merge_in_child(&child, &[sample()], &out, &Default::default());
        assert_eq!(result, Err("the PDF merger crashed".into()));
        assert!(!partial.exists());
        let child = fake_child(dir.path(), &format!("{made}; exec sleep 30"));
        let result = cancel_after(500, |cancel| {
            super::merge_in_child(&child, &[sample()], &out, cancel)
        });
        assert_eq!(result, Err("operation cancelled".into()));
        assert!(!partial.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_crashed_split_child_removes_its_parts() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out_dir) = (dir.path().join("in.pdf"), dir.path().join("parts"));
        std::fs::create_dir(&out_dir).unwrap();
        let keep = out_dir.join("unrelated.pdf");
        std::fs::write(&keep, b"keep").unwrap();
        // Reported but outside out_dir: never removed.
        let outside = dir.path().join("outside.pdf");
        std::fs::write(&outside, b"keep").unwrap();
        let made = [
            out_dir.join("in - page 1.pdf"),
            out_dir.join("in - page 2.pdf"),
            out_dir.join(".keel-partial-in - page 3.pdf"),
        ];
        let mut body = report(&outside);
        for path in &made {
            body += &format!("; printf x > '{}'; {}", path.display(), report(path));
        }
        let child = fake_child(dir.path(), &format!("{body}; echo noise >&2; kill -9 $$"));
        let cancel = Default::default();
        let split = super::split_in_child(&child, &input, None, &out_dir, &cancel);
        assert_eq!(split, Err("the PDF splitter crashed".into()));
        assert!(made.iter().all(|path| !path.exists()));
        let child = fake_child(dir.path(), &format!("{body}; kill -9 $$"));
        let images = super::images_in_child(&child, &input, None, &out_dir, 72, &cancel);
        assert_eq!(images, Err("the PDF page renderer crashed".into()));
        assert!(made.iter().all(|path| !path.exists()));
        assert!(keep.exists() && outside.exists());
    }

    #[test]
    fn made_paths_skip_other_lines_and_a_cut_report() {
        let stderr = b"warning\nkeel-made\ta\nb\0\nnot keel-made\tc\0\nkeel-made\td";
        assert_eq!(super::made_paths(stderr), vec![PathBuf::from("a\nb")]);
    }

    #[cfg(unix)]
    #[test]
    fn split_child_args_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        // The child echoes its arguments, one per line, as the paths it wrote.
        let child = fake_child(dir.path(), r#"printf '%s\n' "$@""#);
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("parts"));
        let cancel = Default::default();
        let lines = super::split_in_child(&child, &input, Some("1-2,4"), &out, &cancel).unwrap();
        let expect: Vec<PathBuf> = vec![
            crate::pdf::SPLIT_ARG.into(),
            input.clone(),
            out.clone(),
            "1-2,4".into(),
        ];
        assert_eq!(lines, expect);
        let lines = super::split_in_child(&child, &input, None, &out, &cancel).unwrap();
        assert_eq!(lines.len(), 3);
        let fails = fake_child(dir.path(), "echo 'in.pdf: bad page range'; exit 2");
        let result = super::split_in_child(&fails, &input, None, &out, &cancel);
        assert_eq!(result, Err("in.pdf: bad page range".into()));
    }

    #[cfg(unix)]
    #[test]
    fn images_child_args_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let child = fake_child(dir.path(), r#"printf '%s\n' "$@""#);
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("images"));
        let cancel = Default::default();
        let lines = super::images_in_child(&child, &input, Some("2-"), &out, 150, &cancel).unwrap();
        let expect: Vec<PathBuf> = vec![
            crate::pdf::IMAGES_ARG.into(),
            input.clone(),
            out.clone(),
            "150".into(),
            "2-".into(),
        ];
        assert_eq!(lines, expect);
        let lines = super::images_in_child(&child, &input, None, &out, 72, &cancel).unwrap();
        assert_eq!(lines.len(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn text_child_args_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let body = format!(r#"printf '%s\n' "$@" > '{}'; echo 3"#, args.display());
        let child = fake_child(dir.path(), &body);
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("in.txt"));
        let cancel = Default::default();
        let pages = super::text_file_in_child(&child, &input, Some("1-3"), &out, &cancel);
        assert_eq!(pages, Ok(3));
        let expect = format!(
            "{}\n{}\n{}\n1-3\n",
            crate::pdf::TEXT_FILE_ARG,
            input.display(),
            out.display()
        );
        assert_eq!(std::fs::read_to_string(&args).unwrap(), expect);
        super::text_file_in_child(&child, &input, None, &out, &cancel).unwrap();
        assert_eq!(std::fs::read_to_string(&args).unwrap().lines().count(), 3);
        let fails = fake_child(dir.path(), "echo 'in.pdf: bad page range'; exit 2");
        let result = super::text_file_in_child(&fails, &input, None, &out, &cancel);
        assert_eq!(result, Err("in.pdf: bad page range".into()));
    }

    #[test]
    fn text_cancelled_before_it_starts_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.txt");
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let result = super::pdf_to_text_cancellable(&sample(), None, &out, &cancel);
        assert_eq!(result, Err("operation cancelled".into()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn from_images_child_args_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        // The child prints how many arguments it got, as the page count.
        let child = fake_child(dir.path(), r#"echo $#"#);
        let out = dir.path().join("out.pdf");
        let inputs = [dir.path().join("a.png"), dir.path().join("b.png")];
        let cancel = Default::default();
        let pages = super::from_images_in_child(&child, &inputs, &out, &cancel).unwrap();
        assert_eq!(pages, 2, "flag and out; the inputs go over stdin");
        // The child echoes its arguments, then the input list it reads, NULs shown as `|`.
        let size = super::encode_paths(&inputs).len();
        let echo = fake_child(
            dir.path(),
            &format!(r#"printf '%s|' "$@"; head -c {size} | tr '\0' '|'; exit 2"#),
        );
        let error = super::from_images_in_child(&echo, &inputs, &out, &cancel).unwrap_err();
        let expect = format!(
            "{}|{}|{}|{}||",
            crate::pdf::FROM_IMAGES_ARG,
            out.display(),
            inputs[0].display(),
            inputs[1].display()
        );
        assert_eq!(error, expect);
    }

    #[cfg(unix)]
    #[test]
    fn many_long_inputs_reach_the_child() {
        let dir = tempfile::tempdir().unwrap();
        // 5000 paths of about 250 bytes: past macOS's 1 MiB ARG_MAX on argv.
        let inputs: Vec<PathBuf> = (0..5000)
            .map(|i| dir.path().join(format!("{i:05}-{}.pdf", "x".repeat(240))))
            .collect();
        let size = super::encode_paths(&inputs).len();
        assert!(size > 1_200_000, "{size}");
        // The child counts the list bytes it read as its page count.
        let child = fake_child(dir.path(), &format!("head -c {size} | wc -c"));
        let out = dir.path().join("out.pdf");
        let read = super::merge_in_child(&child, &inputs, &out, &Default::default());
        assert_eq!(read, Ok(size as u32));
    }

    #[test]
    fn path_list_round_trips_over_the_pipe() {
        let mut paths = vec![
            PathBuf::from("/tmp/with spaces/a b.pdf"),
            PathBuf::from("/tmp/new\nline.pdf"),
            PathBuf::from("relative.png"),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(
                b"/tmp/bad-\xff.pdf",
            )));
        }
        let mut bytes = super::encode_paths(&paths);
        // Anything after the closing NUL is left for the parent-gone watch.
        bytes.extend_from_slice(b"rest");
        let mut r = std::io::Cursor::new(bytes);
        assert_eq!(super::read_paths(&mut r).unwrap(), paths);
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut r, &mut rest).unwrap();
        assert_eq!(rest, "rest");
    }

    #[test]
    fn an_empty_or_unterminated_path_list_is_refused() {
        let read = |bytes: &[u8]| super::read_paths(&mut std::io::Cursor::new(bytes.to_vec()));
        assert!(read(b"").is_err());
        assert!(read(b"\0").is_err(), "an empty list");
        assert!(read(&super::encode_paths(&[])).is_err());
        assert!(read(b"a.pdf").is_err(), "no NUL");
        assert!(read(b"a.pdf\0").is_err(), "no closing NUL");
        assert_eq!(read(b"a.pdf\0\0").unwrap(), [PathBuf::from("a.pdf")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_runs_in_a_process_group_of_its_own() {
        let pgid_of = |pid: &str| {
            let out = std::process::Command::new("ps")
                .args(["-o", "pgid=", "-p", pid])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let script = ["-c".as_ref(), "ps -o pgid= -p $$; echo $$".as_ref()];
        let text =
            super::run_child(Path::new("/bin/sh"), &script, None, "sh", &cancel, |_| {}).unwrap();
        let [child_group, child] = text.split_whitespace().collect::<Vec<_>>()[..] else {
            panic!("{text:?}");
        };
        assert_eq!(child_group, child, "the child leads its own group");
        assert_ne!(child_group, pgid_of(&std::process::id().to_string()));
    }

    #[test]
    fn owned_partial_is_removed_but_a_planted_one_is_not() {
        // pdfium's lock, as every write_new caller holds it: no other write_new runs meanwhile.
        let _pdfium = crate::pdf::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pdf");
        let partial = super::partial_of(&out).unwrap();
        let gone = || {
            std::thread::spawn(|| drop(super::remove_owned_partial()))
                .join()
                .unwrap()
        };
        // The parent goes while the child writes: the partial goes, nothing is renamed.
        let result = super::write_new(&out, |file| {
            std::io::Write::write_all(file, b"half").unwrap();
            assert!(partial.exists());
            gone();
            assert!(!partial.exists());
            Ok(())
        });
        assert!(result.is_err());
        assert!(!out.exists() && !partial.exists());
        // A partial planted before create_new is never owned, so never removed.
        std::fs::write(&partial, b"keep").unwrap();
        assert!(super::write_new(&out, |_| Ok(())).is_err());
        gone();
        assert_eq!(std::fs::read(&partial).unwrap(), b"keep");
        // Once renamed, the finished file is not the partial and stays.
        std::fs::remove_file(&partial).unwrap();
        super::write_new(&out, |file| {
            std::io::Write::write_all(file, b"done").map_err(|e| e.to_string())
        })
        .unwrap();
        gone();
        assert_eq!(std::fs::read(&out).unwrap(), b"done");
    }

    #[test]
    fn images_cancelled_before_they_start_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let result = super::pdf_to_images_cancellable(&sample(), None, dir.path(), 150, &cancel);
        assert_eq!(result, Err("operation cancelled".into()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn images_refuse_a_leftover_partial_before_writing() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let two = dir.path().join("two.pdf");
        merge_pdfs(&[sample(), sample()], &two).unwrap();
        let out = dir.path().join("images");
        std::fs::create_dir(&out).unwrap();
        let partial = out.join(".keel-partial-two - page 2.png");
        std::fs::write(&partial, b"keep").unwrap();
        let error = pdf_to_images(&two, Some("1-2"), &out, 72).unwrap_err();
        assert!(error.contains("earlier run"), "{error}");
        assert!(!out.join("two - page 1.png").exists());
        assert_eq!(std::fs::read(&partial).unwrap(), b"keep");
    }

    #[test]
    fn split_refuses_a_leftover_partial_before_writing() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let two = dir.path().join("two.pdf");
        merge_pdfs(&[sample(), sample()], &two).unwrap();
        let out = dir.path().join("parts");
        std::fs::create_dir(&out).unwrap();
        let partial = out.join(".keel-partial-two - page 2.pdf");
        std::fs::write(&partial, b"keep").unwrap();
        let error = super::split_pdf(&two, Some("1,2"), &out).unwrap_err();
        assert!(error.contains("earlier run"), "{error}");
        assert!(!out.join("two - page 1.pdf").exists());
        assert_eq!(std::fs::read(&partial).unwrap(), b"keep");
    }

    #[test]
    fn split_cancelled_before_it_starts_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let result = super::split_pdf_cancellable(&sample(), None, dir.path(), &cancel);
        assert_eq!(result, Err("operation cancelled".into()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn extract_pages_cancellable_cancelled_before_start_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pdf");
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let result = super::extract_pages_cancellable(&sample(), "1", &out, &cancel);
        assert_eq!(result, Err("operation cancelled".into()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn corrupt() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corrupt.pdf")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn pdf_to_images_writes_one_png_per_page() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pages = merge_pdfs(&[sample()], &dir.path().join("count.pdf")).unwrap();
        let out = dir.path().join("images");
        std::fs::create_dir(&out).unwrap();
        let written = pdf_to_images(&sample(), None, &out, 144).unwrap();
        assert_eq!(written.len(), pages as usize);
        assert_eq!(written[0], out.join("sample - page 1.png"));
        assert_eq!(names(&out).len(), pages as usize);
        let points = {
            let pdfium = super::pdfium().unwrap();
            let _lock = crate::pdf::LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let doc = super::open(pdfium, &sample()).unwrap();
            let width = doc.pages().get(0).unwrap().width().value;
            width
        };
        let image = image::open(&written[0]).unwrap();
        let expect = points * 2.0;
        assert!(
            (image.width() as f32 - expect).abs() <= 2.0,
            "{} vs {expect}",
            image.width()
        );
    }

    #[test]
    fn pdf_to_images_takes_page_ranges() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let two = dir.path().join("two.pdf");
        merge_pdfs(&[sample(), sample()], &two).unwrap();
        let out = dir.path().join("images");
        std::fs::create_dir(&out).unwrap();
        // Page 2 listed twice: written once, page 1 not at all.
        let written = pdf_to_images(&two, Some("2,2-"), &out, 72).unwrap();
        assert_eq!(written, vec![out.join("two - page 2.png")]);
        assert_eq!(names(&out), vec!["two - page 2.png".to_owned()]);
        assert!(pdf_to_images(&two, Some("3"), &out, 72).is_err());
        assert_eq!(names(&out), vec!["two - page 2.png".to_owned()]);
    }

    #[test]
    fn pdf_to_images_refuses_existing_names_and_writes_nothing() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pages = merge_pdfs(&[sample()], &dir.path().join("count.pdf")).unwrap();
        let out = dir.path().join("images");
        std::fs::create_dir(&out).unwrap();
        let last = out.join(format!("sample - page {pages}.png"));
        std::fs::write(&last, b"keep").unwrap();
        let error = pdf_to_images(&sample(), None, &out, 72).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(names(&out), vec![format!("sample - page {pages}.png")]);
        assert_eq!(std::fs::read(&last).unwrap(), b"keep");
    }

    #[test]
    fn pdf_to_images_refuses_bad_dpi() {
        let dir = tempfile::tempdir().unwrap();
        for dpi in [0, 35, 601, u32::MAX] {
            let error = pdf_to_images(&sample(), None, dir.path(), dpi).unwrap_err();
            assert!(error.contains("36 to 600"), "{error}");
        }
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn pdf_to_images_corrupt_pdf_leaves_no_files() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(pdf_to_images(&corrupt(), None, dir.path(), 150).is_err());
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn text_writes_each_page_and_a_form_feed() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let two = dir.path().join("two.pdf");
        let pages = merge_pdfs(&[sample(), sample()], &two).unwrap();
        let out = dir.path().join("two.txt");
        assert_eq!(pdf_to_text(&two, None, &out), Ok(pages));
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.matches('\x0c').count(), pages as usize, "{text:?}");
        assert!(text.ends_with('\x0c'));
        assert!(!text.contains('\r'));
        assert_eq!(text.matches("Keel").count(), 2, "{text:?}");
        assert_eq!(names(dir.path()), vec!["two.pdf", "two.txt"]);
    }

    #[test]
    fn text_of_a_page_range() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let two = dir.path().join("two.pdf");
        merge_pdfs(&[sample(), sample()], &two).unwrap();
        let out = dir.path().join("two.txt");
        assert_eq!(pdf_to_text(&two, Some("2"), &out), Ok(1));
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.matches('\x0c').count(), 1, "{text:?}");
        assert_eq!(text.matches("Keel").count(), 1, "{text:?}");
    }

    #[test]
    fn text_never_replaces_a_file() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sample.txt");
        std::fs::write(&out, b"keep").unwrap();
        let error = pdf_to_text(&sample(), None, &out).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(std::fs::read(&out).unwrap(), b"keep");
        assert_eq!(names(dir.path()), vec!["sample.txt"]);
    }

    #[test]
    fn text_refuses_a_bad_range() {
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sample.txt");
        for spec in ["0", "9999", "x", ""] {
            assert!(pdf_to_text(&sample(), Some(spec), &out).is_err(), "{spec}");
        }
        assert!(pdf_to_text(&corrupt(), None, &out).is_err());
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn text_of_a_rotated_page_is_whole() {
        use pdfium_render::prelude::*;
        if !ready() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let rotated = dir.path().join("rotated.pdf");
        {
            let _pdfium = crate::pdf::LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut doc = super::pdfium().unwrap().create_new_pdf().unwrap();
            let font = doc.fonts_mut().helvetica();
            let mut page = doc
                .pages_mut()
                .create_page_at_end(PdfPagePaperSize::Custom(
                    PdfPoints::new(612.0),
                    PdfPoints::new(792.0),
                ))
                .unwrap();
            for (y, text) in [(750.0, "TopLine"), (50.0, "BottomLine")] {
                page.objects_mut()
                    .create_text_object(
                        PdfPoints::new(72.0),
                        PdfPoints::new(y),
                        text,
                        font,
                        PdfPoints::new(12.0),
                    )
                    .unwrap();
            }
            page.set_rotation(PdfPageRenderRotation::Degrees90);
            doc.save_to_file(&rotated).unwrap();
        }
        let out = dir.path().join("rotated.txt");
        assert_eq!(pdf_to_text(&rotated, None, &out), Ok(1));
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("TopLine"), "{text:?}");
        assert!(text.contains("BottomLine"), "{text:?}");
    }

    #[test]
    fn text_cap_is_checked_before_reading() {
        if !ready() {
            return;
        }
        let _pdfium = crate::pdf::LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = super::pdfium()
            .unwrap()
            .load_pdf_from_file(&sample(), None)
            .unwrap();
        let page = doc.pages().get(0).unwrap();
        assert!(super::page_text(&doc, &page, u64::MAX)
            .unwrap()
            .contains("Keel"));
        let error = super::page_text(&doc, &page, 1).unwrap_err();
        assert!(error.contains("256 MiB"), "{error}");
    }

    #[test]
    fn page_text_keeps_crlf_as_one_line_end() {
        assert_eq!(super::unix_lines("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(super::unix_lines("\r\r\n\n\r"), "\n\n\n\n");
        assert_eq!(super::unix_lines("no breaks"), "no breaks");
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
