use crate::{Preview, Request, Rgba};
use pdfium_render::prelude::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, TryLockError};
use std::time::{Duration, Instant};

pub(crate) static PDFIUM: OnceLock<Option<Pdfium>> = OnceLock::new();
/// Held for every use of `PDFIUM`: pdfium is not thread-safe, and pdfium-render's own
/// `thread_safe` lock belongs to whoever made the `Pdfium`, so it guards nothing between the
/// threads sharing this one (text readers, abandoned ones included, and previews).
pub(crate) static LOCK: Mutex<()> = Mutex::new(());
/// The program `isolate_pdf_text` reads (and `merge_pdfs_cancellable` merges) PDFs with (a
/// RwLock so tests can change it).
pub(crate) static CHILD: RwLock<Option<PathBuf>> = RwLock::new(None);
/// The child's own argument for `pdf_text_child`.
const CHILD_ARG: &str = "--pdf-text-child";
/// The merge child's argument: `--pdf-merge-child <out> <in1> <in2>...`.
pub(crate) const MERGE_ARG: &str = "--pdf-merge-child";
/// The images-to-PDF child's argument: `--pdf-from-images-child <out> <in1> <in2>...`.
pub(crate) const FROM_IMAGES_ARG: &str = "--pdf-from-images-child";
/// The split child's argument: `--pdf-split-child <input> <out_dir> [ranges]`.
pub(crate) const SPLIT_ARG: &str = "--pdf-split-child";
/// The images child's argument: `--pdf-images-child <input> <out_dir> <dpi> [ranges]`.
pub(crate) const IMAGES_ARG: &str = "--pdf-images-child";
/// The rotate child's argument: `--pdf-rotate-child <input> <out> <degrees> [pages]`.
pub(crate) const ROTATE_ARG: &str = "--pdf-rotate-child";
/// The page-number child's argument: `--pdf-number-child <input> <out> <start> [pages]`.
pub(crate) const NUMBER_ARG: &str = "--pdf-number-child";
/// The stamp child's argument: `--pdf-stamp-child <input> <out> <at> <size> <text> [pages]`.
pub(crate) const STAMP_ARG: &str = "--pdf-stamp-child";
/// The remove-pages child's argument: `--pdf-remove-pages-child <input> <out> <pages>`.
pub(crate) const REMOVE_ARG: &str = "--pdf-remove-pages-child";
/// The extract-pages child's argument: `--pdf-extract-child <input> <out> <pages>`.
pub(crate) const EXTRACT_ARG: &str = "--pdf-extract-child";
/// The insert-pages child's argument: `--pdf-insert-child <base> <out> <from> <at> [pages]`.
pub(crate) const INSERT_ARG: &str = "--pdf-insert-child";
/// The PDF-to-text-file child's argument: `--pdf-text-file-child <input> <out> [pages]`.
pub(crate) const TEXT_FILE_ARG: &str = "--pdf-text-file-child";
/// How long past the text cap a child may run before it is killed. Must stay below keel_core's
/// `ABANDON_AFTER` (5 s), so the child is killed and the reader returns before the job gives up.
const CHILD_GRACE: Duration = Duration::from_secs(3);
/// How long a preview waits for a text reader or another preview to let go of pdfium.
const PREVIEW_WAIT: Duration = Duration::from_secs(10);

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn accepts(ext: &str) -> bool {
    ext == "pdf"
}

pub(crate) fn init(dll_dir: &Path) {
    // pdfium.dll / libpdfium.dylib / libpdfium.so; a failed bind leaves PDFs `Missing`.
    PDFIUM.get_or_init(|| {
        Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dll_dir))
            .ok()
            .map(Pdfium::new)
    });
}

pub(crate) fn render(req: &Request) -> Preview {
    let Some(pdfium) = PDFIUM.get().and_then(Option::as_ref) else {
        return Preview::Missing(missing());
    };
    // A render hung in pdfium holds the lock for good: give up instead of queueing forever.
    let Some(_pdfium) = lock_within(PREVIEW_WAIT) else {
        return Preview::Error("PDF reader busy".into());
    };
    match render_inner(req, pdfium) {
        Ok(preview) => preview,
        Err(error) => Preview::Error(error),
    }
}

/// `lock()`, or None when `LOCK` stays held for `wait`.
fn lock_within(wait: Duration) -> Option<MutexGuard<'static, ()>> {
    let deadline = Instant::now() + wait;
    loop {
        match LOCK.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Where pdfium belongs: next to the program that runs (keel, or keel-daemon for the web
/// client, whose PDFs used to point at keel.exe).
fn missing() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let name = exe.as_deref().and_then(Path::file_name);
        let name = name.map_or("keel".into(), |n| n.to_string_lossy());
        format!("PDF previews need pdfium next to {name} (run scripts/fetch-deps)")
    })
}

fn render_inner(req: &Request, pdfium: &Pdfium) -> Result<Preview, String> {
    let document = pdfium
        .load_pdf_from_file(&req.bytes_path, None)
        .map_err(|error| error.to_string())?;
    let pages = document.pages().len() as u32;
    if req.page >= pages {
        return Err(format!("page {} is out of range", req.page));
    }
    let page = document
        .pages()
        .get(req.page as u16)
        .map_err(|error| error.to_string())?;
    // Fit box: the page's longer side lands on max_px; panel previews fit the width.
    let max_px = req.max_px.max(1) as f32;
    let side = if req.fit_width {
        page.width().value
    } else {
        page.width().value.max(page.height().value)
    };
    let bitmap = page
        .render_with_config(&PdfRenderConfig::new().scale_page_by_factor(max_px / side.max(1.0)))
        .map_err(|error| error.to_string())?;
    let image = bitmap.as_image().to_rgba8();
    Ok(Preview::Pdf {
        pages,
        page: req.page,
        image: Rgba {
            w: image.width(),
            h: image.height(),
            data: image.into_raw(),
        },
    })
}

/// A PDF's text, page by page, until the sink is full or out of time (Task 62). Without
/// pdfium the PDF has no reader here.
pub(crate) fn text(path: &Path, out: &mut crate::extract::Sink) -> Result<(), crate::TextError> {
    let Some(pdfium) = PDFIUM.get().and_then(Option::as_ref) else {
        return Err(crate::TextError::Kind);
    };
    let _pdfium = lock();
    // A fixed reason: pdfium's error code, never a message about the file.
    let failed = |error: PdfiumError| {
        crate::TextError::Failed(match error {
            PdfiumError::PdfiumLibraryInternalError(code) => format!("pdfium error {code:?}"),
            _ => "not a valid PDF".into(),
        })
    };
    let document = pdfium.load_pdf_from_file(path, None).map_err(failed)?;
    for page in document.pages().iter() {
        let text = page.text().map_err(failed)?;
        if !out.line(&text.all()) {
            break;
        }
    }
    Ok(())
}

/// From now on `extract_text` reads PDFs in a child process, `program --pdf-text-child
/// <path> <max_chars> <time_ms> <max_pdf_bytes>`, whose `main` calls `pdf_text_child` first: a pdfium crash
/// or hang then ends only the child (`TextError::Failed`), never the window or the daemon.
pub fn isolate_pdf_text(program: PathBuf) {
    *CHILD.write().unwrap_or_else(|e| e.into_inner()) = Some(program);
}

/// The child's side of `isolate_pdf_text`: when this process was started as
/// `--pdf-text-child ...`, binds pdfium beside the executable, reads the PDF, writes the
/// result to stdout and exits; as `--pdf-merge-child <out>` it merges the inputs listed on
/// stdin into `out` for `merge_pdfs_cancellable` instead, as `--pdf-from-images-child <out>`
/// (inputs on stdin too) it makes a PDF from images for `images_to_pdf_cancellable`, as `--pdf-split-child <input> <out_dir>
/// [ranges]` it splits for `split_pdf_cancellable`, as `--pdf-images-child <input> <out_dir>
/// <dpi> [ranges]` it renders pages for `pdf_to_images_cancellable`, as `--pdf-rotate-child <input> <out>
/// <degrees> [pages]` it rotates for `rotate_pdf_cancellable`, as `--pdf-stamp-child <input>
/// <out> <at> <size> <text> [pages]` it stamps for `stamp_pages_cancellable`, as `--pdf-remove-pages-child
/// <input> <out> <pages>` it removes pages for `remove_pages_cancellable`, as
/// `--pdf-extract-child <input> <out> <pages>` it extracts pages for
/// `extract_pages_cancellable`, as `--pdf-text-file-child <input> <out> [pages]` it writes
/// the text to a file for `pdf_to_text_cancellable`; otherwise returns at once.
pub fn pdf_text_child() {
    use std::io::Write;
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(MERGE_ARG.as_ref()) {
        merge_child(false, args.collect());
    }
    if first.as_deref() == Some(FROM_IMAGES_ARG.as_ref()) {
        merge_child(true, args.collect());
    }
    if first.as_deref() == Some(SPLIT_ARG.as_ref()) {
        split_child(None, args.collect());
    }
    if first.as_deref() == Some(IMAGES_ARG.as_ref()) {
        // `<input> <out_dir> <dpi> [ranges]`: take the dpi out, the rest is split's shape.
        let mut args: Vec<std::ffi::OsString> = args.collect();
        let Some(dpi) = args.get(2).and_then(|a| a.to_str()?.parse().ok()) else {
            std::process::exit(64);
        };
        args.remove(2);
        split_child(Some(dpi), args);
    }
    if first.as_deref() == Some(ROTATE_ARG.as_ref()) {
        pages_child(PagesOp::Rotate, args.collect());
    }
    if first.as_deref() == Some(NUMBER_ARG.as_ref()) {
        pages_child(PagesOp::Number, args.collect());
    }
    if first.as_deref() == Some(STAMP_ARG.as_ref()) {
        pages_child(PagesOp::Stamp, args.collect());
    }
    if first.as_deref() == Some(REMOVE_ARG.as_ref()) {
        pages_child(PagesOp::Remove, args.collect());
    }
    if first.as_deref() == Some(EXTRACT_ARG.as_ref()) {
        pages_child(PagesOp::Extract, args.collect());
    }
    if first.as_deref() == Some(INSERT_ARG.as_ref()) {
        pages_child(PagesOp::Insert, args.collect());
    }
    if first.as_deref() == Some(TEXT_FILE_ARG.as_ref()) {
        pages_child(PagesOp::Text, args.collect());
    }
    if first.as_deref() != Some(CHILD_ARG.as_ref()) {
        return;
    }
    let (Some(path), Some(max_chars), Some(time_ms), Some(max_pdf_bytes)) = (
        args.next().map(PathBuf::from),
        args.next().and_then(|a| a.to_str()?.parse().ok()),
        args.next().and_then(|a| a.to_str()?.parse().ok()),
        args.next().and_then(|a| a.to_str()?.parse().ok()),
    ) else {
        std::process::exit(64);
    };
    // The child ends itself when its parent is gone (nobody left to kill it): a pdfium call
    // hung on one page never gets back to the time check between pages.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(time_ms) + CHILD_GRACE + Duration::from_secs(1));
        std::process::exit(5);
    });
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        init(dir);
    }
    let cap = keel_core::TextCaps {
        max_chars,
        max_pdf_bytes,
        time: Duration::from_millis(time_ms),
        ..keel_core::TEXT_CAPS
    };
    // Exit codes: 0 the text (after a truncated flag), 2 failed (the reason), 3 no reader,
    // 4 too large (the size), 5 out of time (the watchdog above).
    let (code, out) = match crate::extract::extract_text(&path, "pdf", &cap) {
        Ok(e) => (0, format!("{}{}", u8::from(e.truncated), e.text)),
        Err(crate::TextError::Failed(why)) => (2, why),
        Err(crate::TextError::Kind) => (3, String::new()),
        Err(crate::TextError::TooLarge(n)) => (4, n.to_string()),
    };
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush());
    std::process::exit(if written.is_ok() { code } else { 1 });
}

/// Calls `on_gone` on a thread once `r` hits EOF or an error. The edit children pass their
/// stdin, a pipe the parent holds open (after any input list), and `on_gone` removes the
/// child's own `.keel-partial-` file and exits, so a child whose parent is gone neither
/// renames into place nor leaves a partial behind.
fn exit_when_parent_gone(
    r: impl std::io::Read + Send + 'static,
    on_gone: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut r = r;
        let mut buffer = [0; 64];
        loop {
            match r.read(&mut buffer) {
                Ok(0) => break,
                Err(e) if e.kind() != std::io::ErrorKind::Interrupted => break,
                _ => {}
            }
        }
        on_gone();
    });
}

/// An edit child's `on_gone`: its own half-written partial removed, then exit 6.
fn gone() {
    let _held = crate::pdf_edit::remove_owned_partial();
    std::process::exit(6);
}

/// The merge child, or the images-to-PDF child when `from_images`: `args` is `<out>`, and
/// stdin lists the inputs (`read_paths`; no argv limit). Exit codes: 0 made (the page count
/// on stdout), 2 failed (the reason), 6 the parent is gone, 64 bad arguments or input list.
/// No watchdog: a merge may run long, and the parent kills it on cancel.
fn merge_child(from_images: bool, args: Vec<std::ffi::OsString>) -> ! {
    use std::io::Write;
    let [out] = &args[..] else {
        std::process::exit(64);
    };
    let out = Path::new(out);
    let mut stdin = std::io::stdin();
    let Ok(inputs) = crate::pdf_edit::read_paths(&mut stdin) else {
        std::process::exit(64);
    };
    exit_when_parent_gone(stdin, gone);
    crate::pdf_edit::REPORT_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        init(dir);
    }
    let made = if from_images {
        crate::images_to_pdf(&inputs, out)
    } else {
        crate::pdf_edit::merge_pdfs(&inputs, out)
    };
    let (code, text) = match made {
        Ok(pages) => (0, pages.to_string()),
        Err(why) => (2, why),
    };
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
    std::process::exit(if written.is_ok() { code } else { 1 });
}

/// The split child (`dpi` None) or the images child (`dpi` Some, renders pages to PNGs at
/// it): `args` is `<input> <out_dir> [ranges]`. Exit codes: 0 done (each written path on its
/// own line), 2 failed (the reason), 6 the parent is gone, 64 bad arguments.
fn split_child(dpi: Option<u32>, args: Vec<std::ffi::OsString>) -> ! {
    use std::io::Write;
    let (input, out_dir, ranges) = match &args[..] {
        [input, out_dir] => (input, out_dir, None),
        [input, out_dir, ranges] => match ranges.to_str() {
            Some(ranges) => (input, out_dir, Some(ranges)),
            None => std::process::exit(64),
        },
        _ => std::process::exit(64),
    };
    exit_when_parent_gone(std::io::stdin(), gone);
    crate::pdf_edit::REPORT_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        init(dir);
    }
    // shortcut: paths go back as lossy UTF-8 lines, so a name with a newline or invalid
    // UTF-8 comes back wrong; the files are still written. Upgrade to NUL-separated bytes then.
    let (input, out_dir) = (Path::new(input), Path::new(out_dir));
    let result = match dpi {
        None => crate::pdf_edit::split_pdf(input, ranges, out_dir),
        Some(dpi) => crate::pdf_edit::pdf_to_images(input, ranges, out_dir, dpi),
    };
    let (code, text) = match result {
        Ok(paths) => (
            0,
            paths.iter().map(|p| format!("{}\n", p.display())).collect(),
        ),
        Err(why) => (2, why),
    };
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
    std::process::exit(if written.is_ok() { code } else { 1 });
}

/// What `pages_child` does with the pages it is given.
#[derive(Clone, Copy, PartialEq)]
enum PagesOp {
    Rotate,
    Number,
    Stamp,
    Remove,
    Extract,
    Insert,
    Text,
}

/// The rotate child (`Rotate`: `<input> <out> <degrees> [pages]`), the page-number child
/// (`Number`: `<input> <out> <start> [pages]`), the stamp child (`Stamp`: `<input> <out> <at>
/// <size> <text> [pages]`), or the remove- or
/// extract-pages child (`<input> <out> <pages>`), or the text-file child (`Text`: `<input>
/// <out> [pages]`), or the insert-pages child (`Insert`: `<base> <out> <from> <at> [pages]`).
/// Exit codes: 0 done (the count `rotate_pdf`, `number_pages`, `stamp_pages`, `remove_pages`,
/// `extract_pages`, `insert_pages` or `pdf_to_text` returns, on stdout), 2 failed (the reason), 6 the parent
/// is gone, 64 bad arguments.
fn pages_child(op: PagesOp, args: Vec<std::ffi::OsString>) -> ! {
    use std::io::Write;
    let [input, out, rest @ ..] = &args[..] else {
        std::process::exit(64);
    };
    let (from, rest) = match (op, rest) {
        (PagesOp::Insert, [from, rest @ ..]) => (Some(Path::new(from)), rest),
        _ => (None, rest),
    };
    let rest: Vec<Option<&str>> = rest.iter().map(|a| a.to_str()).collect();
    // `Stamp`'s `<at> <text>`, its `<size>` going in `degrees`.
    let (stamp, rest) = match (op, &rest[..]) {
        (PagesOp::Stamp, [Some(at), size, Some(text), pages @ ..]) => {
            (Some((*at, *text)), [&[*size][..], pages].concat())
        }
        (PagesOp::Stamp, _) => std::process::exit(64),
        _ => (None, rest.clone()),
    };
    // `degrees` is the insert position for `Insert` and the first number for `Number`.
    let job = match (op, &rest[..]) {
        (PagesOp::Rotate | PagesOp::Number | PagesOp::Stamp | PagesOp::Insert, [Some(degrees)]) => {
            degrees.parse().ok().map(|d| (d, None))
        }
        (
            PagesOp::Rotate | PagesOp::Number | PagesOp::Stamp | PagesOp::Insert,
            [Some(degrees), Some(pages)],
        ) => degrees.parse().ok().map(|d| (d, Some(*pages))),
        (PagesOp::Text, []) => Some((0, None)),
        (PagesOp::Remove | PagesOp::Extract | PagesOp::Text, [Some(pages)]) => {
            Some((0, Some(*pages)))
        }
        _ => None,
    };
    let Some((degrees, pages)) = job else {
        std::process::exit(64);
    };
    exit_when_parent_gone(std::io::stdin(), gone);
    crate::pdf_edit::REPORT_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        init(dir);
    }
    let (input, out) = (Path::new(input), Path::new(out));
    let done = match op {
        PagesOp::Rotate => crate::pdf_edit::rotate_pdf(input, pages, degrees, out),
        PagesOp::Number => crate::pdf_edit::number_pages(input, pages, degrees, out),
        PagesOp::Stamp => {
            let Some((at, text)) = stamp else {
                std::process::exit(64);
            };
            crate::pdf_edit::stamp_pages(input, pages, text, at, degrees, out)
        }
        PagesOp::Remove => crate::pdf_edit::remove_pages(input, pages.unwrap_or_default(), out),
        PagesOp::Extract => crate::pdf_edit::extract_pages(input, pages.unwrap_or_default(), out),
        PagesOp::Insert => {
            let Some(from) = from else {
                std::process::exit(64);
            };
            crate::pdf_edit::insert_pages(input, from, degrees, pages, out)
        }
        PagesOp::Text => crate::pdf_edit::pdf_to_text(input, pages, out),
    };
    let (code, text) = match done {
        Ok(count) => (0, count.to_string()),
        Err(why) => (2, why),
    };
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
    std::process::exit(if written.is_ok() { code } else { 1 });
}

/// A PDF's text read by the `isolate_pdf_text` child; None when there is none (read here).
pub(crate) fn text_in_child(
    path: &Path,
    cap: &keel_core::TextCaps,
) -> Option<Result<crate::Extracted, crate::TextError>> {
    use crate::TextError::{Failed, Kind, TooLarge};
    let program = CHILD.read().unwrap_or_else(|e| e.into_inner()).clone()?;
    let mut command = Command::new(program);
    command
        .arg(CHILD_ARG)
        .arg(path)
        .arg(cap.max_chars.to_string())
        .arg(cap.time.as_millis().to_string())
        .arg(cap.max_pdf_bytes.to_string());
    let crashed = || Failed("the PDF reader crashed".into());
    Some(
        match crate::video::run_until(command, cap.time + CHILD_GRACE) {
            Err(_) => Err(Failed("the PDF reader did not start".into())),
            Ok(None) => Err(Failed("timed out".into())),
            Ok(Some((status, out, _))) => match (status.code(), out.split_first()) {
                (Some(0), Some((flag, text))) => Ok(crate::Extracted {
                    text: String::from_utf8_lossy(text).into_owned(),
                    truncated: *flag == b'1',
                }),
                (Some(2), _) => Err(Failed(String::from_utf8_lossy(&out).into_owned())),
                (Some(3), _) => Err(Kind),
                (Some(4), _) => Err(TooLarge(String::from_utf8_lossy(&out).parse().unwrap_or(0))),
                // A signal (the crash this guards against), or anything the child never says.
                _ => Err(crashed()),
            },
        },
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn child_is_killed_before_the_job_abandons_it() {
        // keel_core's text_job ABANDON_AFTER: a child outliving it counts as an abandoned reader.
        assert!(super::CHILD_GRACE < Duration::from_secs(5));
    }

    #[test]
    fn exit_when_parent_gone_fires_on_eof() {
        let (tx, rx) = std::sync::mpsc::channel();
        super::exit_when_parent_gone(std::io::Cursor::new(Vec::new()), move || {
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn preview_lock_wait_gives_up() {
        let held = super::lock();
        let waited = std::thread::spawn(|| super::lock_within(Duration::from_millis(50)).is_none());
        assert!(waited.join().unwrap());
        drop(held);
        assert!(super::lock_within(Duration::from_secs(5)).is_some());
    }

    #[test]
    fn missing_pdfium_names_the_running_program() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy();
        assert!(super::missing().contains(&*name), "{}", super::missing());
    }
}
