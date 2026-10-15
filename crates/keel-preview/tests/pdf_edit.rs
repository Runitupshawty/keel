//! `keel pdf`: merge and split with pdfium (skipped when scripts/fetch-deps has not put
//! pdfium in target/deps).

use keel_core::TEXT_CAPS;
use keel_preview::{extract_text, init_pdfium, merge_pdfs, preview, split_pdf, Preview, Request};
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
        let stream = format!("BT /F1 12 Tf 20 100 Td ({tag} page {}) Tj ET", i + 1);
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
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
