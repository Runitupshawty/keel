//! The caller's PDF size cap reaches the `isolate_pdf_text` child (its own process: the child
//! program is process-wide). A shell script stands in for the child and records its arguments.
#![cfg(unix)]

use keel_core::{TextCaps, TEXT_CAPS};
use keel_preview::{extract_text, isolate_pdf_text, TextError};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[test]
fn child_honours_the_callers_pdf_size_cap() {
    let dir = tempfile::tempdir().unwrap();
    let pdf = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pdf");
    let size = std::fs::metadata(&pdf).unwrap().len();
    let args = dir.path().join("args");
    let script = dir.path().join("child");
    let body = format!("printf '%s\\n' \"$@\" > '{}'; printf 0ok", args.display());
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    isolate_pdf_text(script);
    let cap = |max_pdf_bytes| TextCaps {
        max_pdf_bytes,
        ..TEXT_CAPS
    };
    // Smaller than the file: refused before any child runs.
    assert_eq!(
        extract_text(&pdf, "pdf", &cap(size - 1)),
        Err(TextError::TooLarge(size))
    );
    assert!(!args.exists());
    // Big enough: read, and the child is told this cap, not its own default.
    assert_eq!(extract_text(&pdf, "pdf", &cap(size)).unwrap().text, "ok");
    let got = std::fs::read_to_string(&args).unwrap();
    assert_eq!(got.lines().nth(4), Some(size.to_string().as_str()), "{got}");
}
