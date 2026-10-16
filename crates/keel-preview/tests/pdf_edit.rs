//! `keel pdf`: merge, split, rotate and remove pages with pdfium (skipped when scripts/fetch-deps has not put
//! pdfium in target/deps).

use keel_core::TEXT_CAPS;
use keel_preview::{
    extract_pages, extract_text, init_pdfium, insert_pages, merge_pdfs, number_pages, pdf_to_text,
    preview, remove_pages, rotate_pdf, split_pdf, stamp_pages, Preview, Request,
};
use keel_vfs::{Entry, Kind, VPath};
use std::path::{Path, PathBuf};

fn pdfium_dir() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/deps");
    pdfium_render::prelude::Pdfium::pdfium_platform_library_name_at_path(&dir)
        .exists()
        .then_some(dir)
}

/// pdfium bound, or false (the test is skipped).
fn ready() -> bool {
    match pdfium_dir() {
        Some(dir) => {
            init_pdfium(&dir);
            true
        }
        None => {
            eprintln!("skipped: no pdfium in target/deps (run scripts/fetch-deps)");
            false
        }
    }
}

/// A PDF of `pages` pages, page i showing "`tag` page i" (offsets computed, as pdfium
/// reads them).
fn pdf(path: &Path, tag: &str, pages: usize) {
    pdf_with_image(path, tag, pages, 0);
}

/// [`pdf`], every page also drawing one shared `side` x `side` grey image (none when 0).
fn pdf_with_image(path: &Path, tag: &str, pages: usize, side: usize) {
    let image = 4 + 2 * pages;
    let (xobject, draw) = if side > 0 {
        (
            format!(" /XObject << /Im1 {image} 0 R >>"),
            " q 100 0 0 100 0 0 cm /Im1 Do Q",
        )
    } else {
        (String::new(), "")
    };
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            kids.join(" ")
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    for i in 0..pages {
        let stream = format!("BT /F1 12 Tf 20 100 Td ({tag} page {}) Tj ET{draw}", i + 1);
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 3 0 R >>{xobject} >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    if side > 0 {
        // Noise from a linear congruential generator, so pdfium cannot shrink it on save.
        let mut seed = 1u32;
        let pixels: String = (0..side * side)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (b'A' + (seed >> 16) as u8 % 26) as char
            })
            .collect();
        objects.push(format!(
            "<< /Type /XObject /Subtype /Image /Width {side} /Height {side} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n{pixels}\nendstream",
            pixels.len()
        ));
    }
    write_pdf(path, &objects);
}

/// Writes `objects` (object 1 the catalog) as a PDF with a correct xref.
fn write_pdf(path: &Path, objects: &[String]) {
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for o in offsets {
        out.push_str(&format!("{o:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    std::fs::write(path, out).unwrap();
}

fn page_count(path: &Path) -> u32 {
    let req = Request {
        entry: Entry {
            path: VPath::local(path),
            name: "x.pdf".into(),
            kind: Kind::File,
            size: std::fs::metadata(path).unwrap().len(),
            modified: None,
            hidden: false,
            is_link: false,
            encrypted: false,
            ext: "pdf".into(),
        },
        bytes_path: path.to_owned(),
        page: 0,
        max_px: 16,
        fit_width: false,
    };
    match preview(&req) {
        Preview::Pdf { pages, .. } => pages,
        other => panic!("{}: {other:?}", path.display()),
    }
}

fn text(path: &Path) -> String {
    extract_text(path, "pdf", &TEXT_CAPS).unwrap().text
}

#[test]
fn merge_keeps_every_page_in_order() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
    pdf(&a, "Alpha", 2);
    pdf(&b, "Bravo", 1);
    let out = dir.path().join("merged.pdf");
    assert_eq!(merge_pdfs(&[a, b], &out), Ok(3));
    assert_eq!(page_count(&out), 3);
    let text = text(&out);
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} in {text}"));
    assert!(at("Alpha page 1") < at("Alpha page 2"), "{text}");
    assert!(at("Alpha page 2") < at("Bravo page 1"), "{text}");
    // No partial file is left behind.
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
    assert_eq!(names.len(), 3, "{names:?}");
}

#[test]
fn split_writes_one_file_per_range() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("report.pdf");
    pdf(&input, "Charlie", 3);
    let out = dir.path().join("parts");
    std::fs::create_dir(&out).unwrap();
    let written = split_pdf(&input, Some("1,2-3"), &out).unwrap();
    assert_eq!(
        written,
        [
            out.join("report - page 1.pdf"),
            out.join("report - pages 2-3.pdf")
        ]
    );
    assert_eq!(page_count(&written[0]), 1);
    assert_eq!(page_count(&written[1]), 2);
    assert!(text(&written[1]).contains("Charlie page 3"));
    // A bad range writes nothing.
    assert!(split_pdf(&input, Some("2-9"), &out).is_err());
    // Neither does a split whose outputs exist.
    assert!(split_pdf(&input, Some("1"), &out)
        .unwrap_err()
        .contains("already exists"));
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
}

#[test]
fn split_without_ranges_writes_one_file_per_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("deck.pdf");
    pdf(&input, "Delta", 3);
    let written = split_pdf(&input, None, dir.path()).unwrap();
    assert_eq!(written.len(), 3);
    for (i, file) in written.iter().enumerate() {
        assert_eq!(*file, dir.path().join(format!("deck - page {}.pdf", i + 1)));
        assert_eq!(page_count(file), 1);
        assert!(text(file).contains(&format!("Delta page {}", i + 1)));
    }
}

#[test]
fn merge_never_overwrites_an_existing_file() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"));
    pdf(&a, "Echo", 1);
    pdf(&b, "Foxtrot", 1);
    let out = dir.path().join("taken.pdf");
    std::fs::write(&out, b"keep me").unwrap();
    let error = merge_pdfs(&[a.clone(), b], &out).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(std::fs::read(&out).unwrap(), b"keep me");
    // An unreadable input names the file and leaves nothing behind.
    let bad = dir.path().join("bad.pdf");
    std::fs::write(&bad, b"not a pdf").unwrap();
    let out = dir.path().join("new.pdf");
    let error = merge_pdfs(&[a, bad], &out).unwrap_err();
    assert!(error.contains("bad.pdf"), "{error}");
    assert!(!out.exists());
}

/// Each page's `/Rotate`, in object order (the page order of the PDFs `pdf` writes, which
/// pdfium keeps when it saves them uncompressed).
fn rotations(path: &Path) -> Vec<u32> {
    let bytes = std::fs::read(path).unwrap();
    String::from_utf8_lossy(&bytes)
        .split("endobj")
        .map(|obj| obj.replace(' ', ""))
        .filter(|obj| obj.contains("/Type/Page") && !obj.contains("/Type/Pages"))
        .map(|obj| match obj.split_once("/Rotate") {
            Some((_, rest)) => {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap()
            }
            None => 0,
        })
        .collect()
}

#[test]
fn rotate_turns_only_the_listed_pages() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("scan.pdf");
    pdf(&input, "Golf", 4);
    let out = dir.path().join("turned.pdf");
    // Overlapping ranges count each page once.
    assert_eq!(rotate_pdf(&input, Some("2-3,3"), 90, &out), Ok(2));
    assert_eq!(rotations(&out), [0, 90, 90, 0]);
    assert_eq!(page_count(&out), 4);
    // No --pages: every page.
    let all = dir.path().join("all.pdf");
    assert_eq!(rotate_pdf(&input, None, 270, &all), Ok(4));
    assert_eq!(rotations(&all), [270; 4]);
    // The input is untouched.
    assert_eq!(rotations(&input), [0; 4]);
}

#[test]
fn rotate_adds_to_the_current_rotation() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Hotel", 2);
    let once = dir.path().join("once.pdf");
    assert_eq!(rotate_pdf(&input, Some("1"), 90, &once), Ok(1));
    let twice = dir.path().join("twice.pdf");
    assert_eq!(rotate_pdf(&once, None, 90, &twice), Ok(2));
    assert_eq!(rotations(&twice), [180, 90]);
    let round = dir.path().join("round.pdf");
    assert_eq!(rotate_pdf(&twice, Some("1-"), 180, &round), Ok(2));
    assert_eq!(rotations(&round), [0, 270]);
}

#[test]
fn rotate_refuses_other_angles() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "India", 1);
    let out = dir.path().join("out.pdf");
    for degrees in [0, 45, 360, 450] {
        assert_eq!(
            rotate_pdf(&input, None, degrees, &out),
            Err("rotate by 90, 180 or 270 degrees".into())
        );
    }
    assert!(!out.exists());
    if !ready() {
        return;
    }
    // A bad range writes nothing either.
    assert!(rotate_pdf(&input, Some("2"), 90, &out).is_err());
    assert!(!out.exists());
}

#[test]
fn remove_pages_keeps_the_rest_in_order() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Juliet", 5);
    let out = dir.path().join("out.pdf");
    assert_eq!(remove_pages(&input, "4,1-2,2", &out), Ok(2));
    assert_eq!(page_count(&out), 2);
    let text = text(&out);
    for gone in ["Juliet page 1", "Juliet page 2", "Juliet page 4"] {
        assert!(!text.contains(gone), "{gone} in {text}");
    }
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} in {text}"));
    assert!(at("Juliet page 3") < at("Juliet page 5"), "{text}");
    assert_eq!(page_count(&input), 5);
}

#[test]
fn remove_pages_refuses_to_remove_every_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Kilo", 3);
    let out = dir.path().join("out.pdf");
    for spec in ["1-", "1-3", "3,1-2"] {
        assert_eq!(
            remove_pages(&input, spec, &out),
            Err("that would remove every page".into())
        );
    }
    assert!(!out.exists());
    assert!(remove_pages(&input, "4", &out).is_err());
    assert!(!out.exists());
}

#[test]
fn extract_pages_keeps_the_given_order_and_repeats() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Mike", 3);
    let out = dir.path().join("out.pdf");
    assert_eq!(extract_pages(&input, "3,1-2,2", &out), Ok(4));
    assert_eq!(page_count(&out), 4);
    let text = text(&out);
    let mut from = 0;
    for page in [3, 1, 2, 2] {
        let want = format!("Mike page {page}");
        let at = text[from..]
            .find(&want)
            .unwrap_or_else(|| panic!("{want} after {from} in {text}"));
        from += at + want.len();
    }
    assert_eq!(page_count(&input), 3);
}

#[test]
fn extract_reorder_copies_shared_resources_once() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf_with_image(&input, "Mike", 2, 200);
    let out = dir.path().join("out.pdf");
    assert_eq!(extract_pages(&input, "2,1", &out), Ok(2));
    let text = text(&out);
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} in {text}"));
    assert!(at("Mike page 2") < at("Mike page 1"), "{text}");
    let (input_len, out_len) = (
        std::fs::metadata(&input).unwrap().len(),
        std::fs::metadata(&out).unwrap().len(),
    );
    // pdfium saves the 40000-byte image deflated to about 25000 bytes: one copy stays under
    // the input's size, two pass it.
    assert!(out_len < input_len, "{out_len} bytes from {input_len}");
}

#[test]
fn extract_with_repeats_keeps_order() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf_with_image(&input, "Mike", 2, 20);
    let out = dir.path().join("out.pdf");
    assert_eq!(extract_pages(&input, "1,2,1", &out), Ok(3));
    assert_eq!(page_count(&out), 3);
    let text = text(&out);
    let mut from = 0;
    for page in [1, 2, 1] {
        let want = format!("Mike page {page}");
        let at = text[from..]
            .find(&want)
            .unwrap_or_else(|| panic!("{want} after {from} in {text}"));
        from += at + want.len();
    }
}

#[test]
fn extract_pages_refuses_a_page_past_the_end_and_leaves_nothing() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "November", 5);
    let out = dir.path().join("out.pdf");
    assert_eq!(
        extract_pages(&input, "1,9", &out),
        Err("page 9 is past the end (the PDF has 5 pages)".into())
    );
    for spec in ["", "0", "2-1", "x"] {
        assert!(extract_pages(&input, spec, &out).is_err(), "{spec}");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn extract_pages_never_replaces_an_existing_file() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Oscar", 2);
    let taken = dir.path().join("taken.pdf");
    std::fs::write(&taken, b"keep me").unwrap();
    let error = extract_pages(&input, "1", &taken).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn edits_never_overwrite_an_existing_file() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Lima", 2);
    let before = std::fs::read(&input).unwrap();
    let taken = dir.path().join("taken.pdf");
    std::fs::write(&taken, b"keep me").unwrap();
    for out in [&taken, &input] {
        let error = rotate_pdf(&input, None, 90, out).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
        let error = remove_pages(&input, "1", out).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
    }
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    assert_eq!(std::fs::read(&input).unwrap(), before);
    // Nothing else was written, not even a partial file.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn rotate_and_remove_cancellable_run_in_process_without_a_child() {
    use keel_preview::{remove_pages_cancellable, rotate_pdf_cancellable};
    use std::sync::atomic::AtomicBool;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Kilo", 3);
    let (turned, cut) = (dir.path().join("turned.pdf"), dir.path().join("cut.pdf"));
    // Already cancelled: refused before anything is written.
    let cancelled = AtomicBool::new(true);
    let refused = Err("operation cancelled".to_owned());
    assert_eq!(
        rotate_pdf_cancellable(&input, None, 90, &turned, &cancelled),
        refused
    );
    assert_eq!(
        remove_pages_cancellable(&input, "1", &cut, &cancelled),
        refused
    );
    assert!(!turned.exists() && !cut.exists());
    if !ready() {
        return;
    }
    let go = AtomicBool::new(false);
    assert_eq!(
        rotate_pdf_cancellable(&input, Some("2-"), 90, &turned, &go),
        Ok(2)
    );
    assert_eq!(rotations(&turned), [0, 90, 90]);
    assert_eq!(remove_pages_cancellable(&input, "1", &cut, &go), Ok(2));
    assert_eq!(page_count(&cut), 2);
}

/// Asserts `wanted` appear in `path`'s text in that order.
fn assert_order(path: &Path, wanted: &[&str]) {
    let text = text(path);
    let mut from = 0;
    for want in wanted {
        let at = text[from..]
            .find(want)
            .unwrap_or_else(|| panic!("{want} after {from} in {text}"));
        from += at + want.len();
    }
}

#[test]
fn insert_pages_puts_the_other_pdfs_pages_after_the_given_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Papa", 3);
    pdf(&other, "Quebec", 2);
    let out = dir.path().join("out.pdf");
    assert_eq!(insert_pages(&base, &other, 1, None, &out), Ok(5));
    assert_eq!(page_count(&out), 5);
    assert_order(
        &out,
        &[
            "Papa page 1",
            "Quebec page 1",
            "Quebec page 2",
            "Papa page 2",
            "Papa page 3",
        ],
    );
    assert_eq!((page_count(&base), page_count(&other)), (3, 2));
}

#[test]
fn insert_pages_at_zero_goes_first_and_at_the_end_appends() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Romeo", 2);
    pdf(&other, "Sierra", 1);
    let (first, last) = (dir.path().join("first.pdf"), dir.path().join("last.pdf"));
    assert_eq!(insert_pages(&base, &other, 0, None, &first), Ok(3));
    assert_order(&first, &["Sierra page 1", "Romeo page 1", "Romeo page 2"]);
    assert_eq!(insert_pages(&base, &other, 2, None, &last), Ok(3));
    assert_order(&last, &["Romeo page 1", "Romeo page 2", "Sierra page 1"]);
}

#[test]
fn insert_pages_takes_listed_pages_in_typed_order() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Tango", 2);
    pdf(&other, "Uniform", 3);
    let out = dir.path().join("out.pdf");
    assert_eq!(insert_pages(&base, &other, 1, Some("3,1,3"), &out), Ok(5));
    assert_eq!(page_count(&out), 5);
    assert_order(
        &out,
        &[
            "Tango page 1",
            "Uniform page 3",
            "Uniform page 1",
            "Uniform page 3",
            "Tango page 2",
        ],
    );
}

#[test]
fn insert_pages_refuses_a_position_past_the_end_and_writes_nothing() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Victor", 2);
    pdf(&other, "Whiskey", 2);
    let out = dir.path().join("out.pdf");
    assert_eq!(
        insert_pages(&base, &other, 3, None, &out),
        Err(format!(
            "{}: --at 3 is past the end (it has 2 pages)",
            base.display()
        ))
    );
    assert_eq!(
        insert_pages(&base, &other, 1, Some("1,9"), &out),
        Err(format!(
            "{}: --pages: page 9 is past the end (the PDF has 2 pages)",
            other.display()
        ))
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn insert_pages_names_the_base_pdf_for_a_bad_at() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Xray", 3);
    pdf(&other, "Yankee", 3);
    let out = dir.path().join("out.pdf");
    let error = insert_pages(&base, &other, 5, None, &out).unwrap_err();
    assert!(error.contains("base.pdf"), "{error}");
    assert!(error.contains("--at"), "{error}");
    assert!(!out.exists());
}

#[test]
fn insert_pages_names_the_other_pdf_for_a_bad_pages_entry() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Xray", 3);
    pdf(&other, "Yankee", 3);
    let out = dir.path().join("out.pdf");
    let error = insert_pages(&base, &other, 1, Some("5"), &out).unwrap_err();
    assert!(error.contains("other.pdf"), "{error}");
    assert!(error.contains("--pages"), "{error}");
    assert!(!error.contains("base.pdf"), "{error}");
    assert!(!out.exists());
}

#[test]
fn insert_pages_never_replaces_an_existing_output() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (base, other) = (dir.path().join("base.pdf"), dir.path().join("other.pdf"));
    pdf(&base, "Xray", 2);
    pdf(&other, "Yankee", 1);
    let before = std::fs::read(&base).unwrap();
    let taken = dir.path().join("taken.pdf");
    std::fs::write(&taken, b"keep me").unwrap();
    for out in [&taken, &base] {
        let error = insert_pages(&base, &other, 1, None, out).unwrap_err();
        assert!(error.contains("already exists"), "{error}");
    }
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    assert_eq!(std::fs::read(&base).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
}

/// The words of page `page` of `path`, read with `pdf_to_text`.
fn page_words(path: &Path, page: u32) -> Vec<String> {
    let txt = path.with_extension(format!("{page}.txt"));
    pdf_to_text(path, Some(&page.to_string()), &txt).unwrap();
    let text = std::fs::read_to_string(&txt).unwrap();
    std::fs::remove_file(&txt).unwrap();
    text.split_whitespace().map(str::to_owned).collect()
}

#[test]
fn number_pages_puts_each_number_on_its_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
    pdf(&input, "Zulu", 3);
    assert_eq!(number_pages(&input, None, 1, &out), Ok(3));
    assert_eq!(page_count(&out), 3);
    for page in 1..=3 {
        let words = page_words(&out, page);
        // "Zulu page N" already holds N once; the page number adds the second.
        let n = page.to_string();
        assert_eq!(words.iter().filter(|w| **w == n).count(), 2, "{words:?}");
    }
    // At 72 dpi a point is a pixel: the 300 x 200 page's number is inked around x 150, its
    // baseline 36 up (y 164), and the bottom corners stay blank.
    let pngs = dir.path().join("pngs");
    std::fs::create_dir(&pngs).unwrap();
    let png = &keel_preview::pdf_to_images(&out, Some("1"), &pngs, 72).unwrap()[0];
    let page = image::open(png).unwrap().to_luma8();
    let inked = |xs: std::ops::Range<u32>, ys: std::ops::Range<u32>| {
        xs.flat_map(|x| ys.clone().map(move |y| (x, y)))
            .any(|(x, y)| page.get_pixel(x, y)[0] < 128)
    };
    assert!(inked(140..160, 150..166));
    assert!(!inked(0..120, 140..200) && !inked(180..300, 140..200));
}

#[test]
fn number_pages_start_and_pages_select_what_is_numbered() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
    pdf(&input, "Alpha", 3);
    assert_eq!(number_pages(&input, Some("2-"), 10, &out), Ok(2));
    assert_eq!(page_words(&out, 1), page_words(&input, 1));
    assert!(page_words(&out, 2).contains(&"11".to_owned()));
    assert!(page_words(&out, 3).contains(&"12".to_owned()));
    let past = dir.path().join("past.pdf");
    let error = number_pages(&input, None, u32::MAX - 1, &past).unwrap_err();
    assert!(error.contains("would pass"), "{error}");
}

#[test]
fn number_pages_never_replaces_an_existing_output() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Bravo", 3);
    let taken = dir.path().join("taken.pdf");
    std::fs::write(&taken, b"keep me").unwrap();
    let error = number_pages(&input, None, 1, &taken).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    let out = dir.path().join("out.pdf");
    assert_eq!(
        number_pages(&input, Some("5"), 1, &out),
        Err("page 5 is past the end (the PDF has 3 pages)".into())
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

/// A one-page PDF with nothing drawn, its page dictionary holding `boxes` (a /MediaBox and
/// optionally /CropBox and /Rotate).
fn blank_page(path: &Path, boxes: &str) {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!("<< /Type /Page /Parent 2 0 R {boxes} /Contents 4 0 R >>"),
        "<< /Length 0 >>\nstream\n\nendstream".to_owned(),
    ];
    write_pdf(path, &objects);
}

/// Numbers page 1 of a [`blank_page`] with `boxes` as 47 and renders it at 72 dpi (a point a
/// pixel), as a viewer shows it: /Rotate and the CropBox applied.
fn numbered_render(dir: &Path, name: &str, boxes: &str) -> image::GrayImage {
    let (input, out) = (
        dir.join(format!("{name}.pdf")),
        dir.join(format!("{name} n.pdf")),
    );
    blank_page(&input, boxes);
    assert_eq!(number_pages(&input, None, 47, &out), Ok(1));
    let pngs = dir.join(name);
    std::fs::create_dir(&pngs).unwrap();
    let png = &keel_preview::pdf_to_images(&out, Some("1"), &pngs, 72).unwrap()[0];
    image::open(png).unwrap().to_luma8()
}

/// Asserts `page` has ink, all of it in the bottom 15% and centred within 10% of the width.
fn assert_inked_bottom_centre(page: &image::GrayImage, what: &str) {
    let (w, h) = page.dimensions();
    let ink: Vec<(u32, u32)> = page
        .enumerate_pixels()
        .filter(|(_, _, p)| p[0] < 128)
        .map(|(x, y, _)| (x, y))
        .collect();
    assert!(!ink.is_empty(), "{what}: no number drawn");
    assert!(
        ink.iter().all(|&(_, y)| y as f32 >= h as f32 * 0.85),
        "{what}: ink above the bottom band of {w}x{h}: {:?}",
        ink.iter().map(|p| p.1).min()
    );
    let (lo, hi) = (
        ink.iter().map(|p| p.0).min().unwrap(),
        ink.iter().map(|p| p.0).max().unwrap(),
    );
    let centre = (lo + hi) as f32 / 2.0;
    assert!(
        (centre - w as f32 / 2.0).abs() <= w as f32 * 0.1,
        "{what}: ink centred at x {centre} of {w}"
    );
}

#[test]
fn number_pages_reads_on_the_shown_bottom_of_rotated_pages() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // A tall page for the band and centre checks, a square one to compare the drawn number.
    let mut upright = None;
    for rotate in [0, 90, 180, 270] {
        let tall = numbered_render(
            dir.path(),
            &format!("tall {rotate}"),
            &format!("/MediaBox [0 0 300 500] /Rotate {rotate}"),
        );
        let expected = if rotate % 180 == 0 {
            (300, 500)
        } else {
            (500, 300)
        };
        assert_eq!(tall.dimensions(), expected, "rotate {rotate}");
        assert_inked_bottom_centre(&tall, &format!("rotate {rotate}"));
        let square = numbered_render(
            dir.path(),
            &format!("square {rotate}"),
            &format!("/MediaBox [0 0 300 300] /Rotate {rotate}"),
        );
        assert_inked_bottom_centre(&square, &format!("square rotate {rotate}"));
        let ink: Vec<bool> = square.pixels().map(|p| p[0] < 128).collect();
        let upright = upright.get_or_insert_with(|| ink.clone());
        // Sideways or upside down, "47" would ink other pixels; allow rounding at the edges.
        let differ = ink
            .iter()
            .zip(upright.iter())
            .filter(|(a, b)| a != b)
            .count();
        let inked = upright.iter().filter(|&&a| a).count();
        assert!(
            differ * 5 <= inked,
            "rotate {rotate}: {differ} of {inked} pixels differ"
        );
    }
}

#[test]
fn number_pages_follow_an_offset_crop_box() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cropped = numbered_render(
        dir.path(),
        "cropped",
        "/MediaBox [0 0 612 792] /CropBox [0 400 612 792]",
    );
    assert_eq!(cropped.dimensions(), (612, 392));
    assert_inked_bottom_centre(&cropped, "CropBox [0 400 612 792]");
    let centred = numbered_render(dir.path(), "centred", "/MediaBox [-306 -396 306 396]");
    assert_eq!(centred.dimensions(), (612, 792));
    assert_inked_bottom_centre(&centred, "MediaBox [-306 -396 306 396]");
}

#[test]
fn number_pages_fit_a_tiny_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tiny = numbered_render(dir.path(), "tiny", "/MediaBox [0 0 200 30]");
    assert_eq!(tiny.dimensions(), (200, 30));
    assert!(
        tiny.pixels().any(|p| p[0] < 128),
        "no number on a 30pt page"
    );
}

#[test]
fn number_pages_start_checks_only_listed_pages() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
    pdf(&input, "Kilo", 3);
    assert_eq!(number_pages(&input, Some("1"), u32::MAX, &out), Ok(1));
    assert!(page_words(&out, 1).contains(&u32::MAX.to_string()));
    let past = dir.path().join("past.pdf");
    assert_eq!(
        number_pages(&input, Some("2"), u32::MAX, &past),
        Err(format!("numbers from {} would pass {}", u32::MAX, u32::MAX))
    );
    assert!(!past.exists());
}

#[test]
fn stamp_pages_puts_the_text_on_each_listed_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
    pdf(&input, "Lima", 3);
    assert_eq!(
        stamp_pages(&input, Some("1,3"), "  CONFIDENTIAL ", "center", 24, &out),
        Ok(2)
    );
    assert_eq!(page_count(&out), 3);
    let stamped = |page| page_words(&out, page).contains(&"CONFIDENTIAL".to_owned());
    assert!(stamped(1) && stamped(3));
    assert!(!stamped(2));
    assert_eq!(page_words(&out, 2), page_words(&input, 2));
    let bad = dir.path().join("bad.pdf");
    assert_eq!(
        stamp_pages(&input, Some("4"), "x", "center", 24, &bad),
        Err("page 4 is past the end (the PDF has 3 pages)".into())
    );
    assert!(!bad.exists());
}

/// Stamps "TOP" at the top of page 1 of a [`blank_page`] with `boxes` and renders it at 72
/// dpi, as a viewer shows it.
fn stamped_render(dir: &Path, name: &str, boxes: &str) -> image::GrayImage {
    stamp_render(dir, name, boxes, "TOP", "top", 24)
}

/// Stamps `text` at `at` in `size` points on page 1 of a [`blank_page`] with `boxes` and
/// renders it at 72 dpi (a point a pixel), as a viewer shows it.
fn stamp_render(
    dir: &Path,
    name: &str,
    boxes: &str,
    text: &str,
    at: &str,
    size: u32,
) -> image::GrayImage {
    let (input, out) = (
        dir.join(format!("{name}.pdf")),
        dir.join(format!("{name} s.pdf")),
    );
    blank_page(&input, boxes);
    assert_eq!(stamp_pages(&input, None, text, at, size, &out), Ok(1));
    let pngs = dir.join(name);
    std::fs::create_dir(&pngs).unwrap();
    let png = &keel_preview::pdf_to_images(&out, Some("1"), &pngs, 72).unwrap()[0];
    image::open(png).unwrap().to_luma8()
}

#[test]
fn stamp_pages_reads_upright_on_rotated_pages() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let upright = stamped_render(dir.path(), "upright", "/MediaBox [0 0 300 300]");
    let turned = stamped_render(dir.path(), "turned", "/MediaBox [0 0 300 300] /Rotate 90");
    for (page, what) in [(&upright, "rotate 0"), (&turned, "rotate 90")] {
        let ink: Vec<(u32, u32)> = page
            .enumerate_pixels()
            .filter(|(_, _, p)| p[0] < 128)
            .map(|(x, y, _)| (x, y))
            .collect();
        assert!(!ink.is_empty(), "{what}: no stamp drawn");
        // The shown top band, centred across.
        assert!(
            ink.iter().all(|&(_, y)| y < 75),
            "{what}: ink below the top band"
        );
        let (lo, hi) = (
            ink.iter().map(|p| p.0).min().unwrap(),
            ink.iter().map(|p| p.0).max().unwrap(),
        );
        let centre = (lo + hi) as f32 / 2.0;
        assert!(
            (centre - 150.0).abs() <= 30.0,
            "{what}: centred at x {centre}"
        );
    }
    // Sideways, "TOP" would ink other pixels; allow rounding at the edges.
    let differ = upright
        .pixels()
        .zip(turned.pixels())
        .filter(|(a, b)| (a[0] < 128) != (b[0] < 128))
        .count();
    let inked = upright.pixels().filter(|p| p[0] < 128).count();
    assert!(differ * 5 <= inked, "{differ} of {inked} pixels differ");
}

/// The dark pixels of `page`, as (x, y).
fn ink(page: &image::GrayImage) -> Vec<(u32, u32)> {
    page.enumerate_pixels()
        .filter(|(_, _, p)| p[0] < 128)
        .map(|(x, y, _)| (x, y))
        .collect()
}

#[test]
fn stamp_pages_keeps_descenders_on_the_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let letter = "/MediaBox [0 0 612 792]";
    let low = stamp_render(dir.path(), "low", letter, "Copy", "bottom", 200);
    let high = stamp_render(dir.path(), "high", letter, "Copy", "top", 200);
    let (low, high) = (ink(&low), ink(&high));
    assert!(!low.is_empty() && !high.is_empty(), "no stamp drawn");
    // The p and y descenders stop above the bottom edge, as far up as the cap clears the top.
    let below = 791 - low.iter().map(|p| p.1).max().unwrap();
    let above = high.iter().map(|p| p.1).min().unwrap();
    assert!(below >= 20, "descenders {below} px above the bottom edge");
    assert!(above >= 20, "cap {above} px below the top edge");
    assert!(
        below.abs_diff(above) <= 8,
        "bottom gap {below}, top gap {above}"
    );
}

#[test]
fn stamp_pages_shrinks_text_wider_than_the_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let page = stamp_render(
        dir.path(),
        "wide",
        "/MediaBox [0 0 612 792]",
        "CONFIDENTIAL CONFIDENTIAL",
        "center",
        200,
    );
    let ink = ink(&page);
    assert!(ink.iter().any(|p| p.0 < 204), "no ink in the left third");
    assert!(ink.iter().any(|p| p.0 >= 408), "no ink in the right third");
    assert!(
        ink.iter().all(|p| p.0 >= 8 && p.0 < 604),
        "ink at the side edges"
    );
}

#[test]
fn stamp_pages_fits_text_taller_than_a_small_page() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let page = stamp_render(
        dir.path(),
        "small",
        "/MediaBox [0 0 100 60]",
        "Hi",
        "top",
        200,
    );
    let ink = ink(&page);
    assert!(!ink.is_empty(), "no stamp drawn");
    let width = page.width();
    assert!(
        ink.iter().all(|p| p.0 >= 4 && p.0 + 4 < width),
        "ink at the side edges"
    );
}

#[test]
fn stamp_pages_refuses_text_the_font_cannot_draw() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
    pdf(&input, "Mike", 1);
    for (text, bad) in [("日本", "'日'"), ("a\tb", "'\\t'")] {
        let error = stamp_pages(&input, None, text, "center", 24, &out).unwrap_err();
        assert!(
            error.starts_with("--text") && error.contains(bad),
            "{error}"
        );
        assert!(!out.exists());
    }
    assert_eq!(
        stamp_pages(&input, None, "   ", "center", 24, &out),
        Err("--text is empty".into())
    );
    let long = "x".repeat(201);
    assert!(stamp_pages(&input, None, &long, "center", 24, &out).is_err());
    assert!(stamp_pages(&input, None, "x", "left", 24, &out).is_err());
    assert!(stamp_pages(&input, None, "x", "center", 3, &out).is_err());
    assert!(!out.exists());
    // Latin-1 and the cp1252 extras draw.
    assert_eq!(
        stamp_pages(&input, None, "Café “draft” – €5", "bottom", 12, &out),
        Ok(1)
    );
}

#[test]
fn stamp_pages_never_replaces_an_existing_output() {
    if !ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.pdf");
    pdf(&input, "Oscar", 2);
    let taken = dir.path().join("taken.pdf");
    std::fs::write(&taken, b"keep me").unwrap();
    let error = stamp_pages(&input, None, "DRAFT", "center", 24, &taken).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
