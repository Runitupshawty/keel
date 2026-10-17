//! Content functions (`content:`, `utf8content:`, `ansicontent:`, `utf16content:`,
//! `utf16becontent:`) read real files from a temporary folder.

use std::path::{Path, PathBuf};

use keel_query::{parse, DateProp, ErrorKind, Options, Props};

/// One item: a path on disk.
struct Row {
    name: String,
    path: String,
    dir: bool,
    os: Option<PathBuf>,
}

impl Row {
    fn new(path: &Path) -> Self {
        Self {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            dir: path.is_dir(),
            os: None,
        }
    }
}

impl Props for Row {
    fn name(&self) -> &str {
        &self.name
    }
    fn path(&self) -> &str {
        &self.path
    }
    fn os_path(&self) -> Option<&Path> {
        self.os.as_deref()
    }
    fn is_dir(&self) -> bool {
        self.dir
    }
    fn size(&self) -> Option<u64> {
        None
    }
    fn allocated(&self) -> Option<u64> {
        None
    }
    fn date(&self, _: DateProp) -> Option<i64> {
        None
    }
    fn attributes(&self) -> Option<u32> {
        None
    }
}

/// A fresh folder for one test.
fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("keel-query-content-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> Row {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    Row::new(&p)
}

fn hit(query: &str, row: &Row) -> bool {
    parse(query, &Options::default())
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .matches(row)
}

fn utf16(s: &str, be: bool) -> Vec<u8> {
    s.encode_utf16()
        .flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() })
        .collect()
}

#[test]
fn content_finds_text_in_a_file_ignoring_case() {
    let d = dir("case");
    let f = file(&d, "a.txt", b"Hello Invoice 42");
    assert!(hit("content:invoice", &f));
    assert!(hit("content:\"invoice 42\"", &f));
    assert!(hit("utf8content:INVOICE", &f));
    assert!(hit("content:", &f));
    assert!(!hit("content:missing", &f));
    assert!(!hit("!content:invoice", &f));
    assert!(!hit("case:content:invoice", &f));
    let o = Options {
        match_case: true,
        ..Options::default()
    };
    assert!(!parse("content:invoice", &o).unwrap().matches(&f));
    assert!(hit("case:content:Invoice", &f));
    // No wildcards: `*` is a character like any other.
    assert!(!hit("content:hel*42", &f));
    // Cheaper terms still decide first, and the rest of the query applies.
    assert!(hit("ext:txt content:hello", &f));
    assert!(!hit("ext:pdf content:hello", &f));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn content_matches_across_a_chunk_boundary() {
    let d = dir("chunk");
    let mut bytes = vec![b'x'; 1_048_576 - 3];
    bytes.extend_from_slice(b"needle");
    bytes.extend(std::iter::repeat_n(b'y', 100));
    let f = file(&d, "big.txt", &bytes);
    assert!(hit("content:needle", &f));
    assert!(!hit("content:needles", &f));
    // A two-byte character split by the boundary still decodes.
    let mut bytes = vec![b'x'; 1_048_575];
    bytes.extend_from_slice("é!".as_bytes());
    let f = file(&d, "split.txt", &bytes);
    assert!(hit("diacritics:content:xé!", &f));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn utf16_content_reads_little_and_big_endian() {
    let d = dir("utf16");
    let le = file(&d, "le.txt", &utf16("Quarterly Report", false));
    let be = file(&d, "be.txt", &utf16("Quarterly Report", true));
    assert!(hit("utf16content:report", &le));
    assert!(!hit("utf16content:report", &be));
    assert!(hit("utf16becontent:report", &be));
    assert!(!hit("utf16becontent:report", &le));
    assert!(!hit("content:report", &le));
    let mut bom = vec![0xff, 0xfe];
    bom.extend(utf16("Quarterly Report", false));
    let bom = file(&d, "bom.txt", &bom);
    assert!(hit("content:quarterly", &bom));
    let mut bom_be = vec![0xfe, 0xff];
    bom_be.extend(utf16("Quarterly Report", true));
    let bom_be = file(&d, "bom-be.txt", &bom_be);
    assert!(hit("content:quarterly", &bom_be));
    // A surrogate pair split by the chunk boundary.
    let mut big = vec![0xff, 0xfe];
    big.extend(utf16(&"x".repeat(524_286), false));
    big.extend(utf16("🙂ok", false));
    let big = file(&d, "big16.txt", &big);
    assert!(hit("content:x🙂ok", &big));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn ansicontent_reads_latin1_bytes() {
    let d = dir("ansi");
    let f = file(&d, "cafe.txt", b"caf\xe9");
    assert!(hit("ansicontent:café", &f));
    assert!(hit("diacritics:ansicontent:café", &f));
    assert!(!hit("diacritics:utf8content:café", &f));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn content_never_matches_folders_or_unreadable_files() {
    let d = dir("unreadable");
    let sub = d.join("invoice");
    std::fs::create_dir(&sub).unwrap();
    let folder = Row::new(&sub);
    assert!(!hit("content:", &folder));
    assert!(!hit("content:invoice", &folder));
    let missing = Row {
        name: "gone.txt".into(),
        path: d.join("gone.txt").to_string_lossy().into_owned(),
        dir: false,
        os: None,
    };
    assert!(!hit("content:", &missing));
    assert!(!hit("content:x", &missing));
    #[cfg(unix)]
    {
        let fifo = d.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        if made {
            let row = Row {
                name: "pipe".into(),
                path: fifo.to_string_lossy().into_owned(),
                dir: false,
                os: None,
            };
            // Opening a FIFO with no writer would block forever.
            assert!(!hit("content:", &row));
            assert!(!hit("content:x", &row));
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn textplain_is_still_unsupported() {
    let e = parse("textplain:x", &Options::default()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported);
    assert!(e.message.contains("not yet supported"), "{}", e.message);
}

#[test]
fn content_never_reads_a_lossy_path() {
    let d = dir("lossy");
    // A real file literally named with U+FFFD holds the needle; the row's string path is
    // that same name but it may be the lossy copy of another name, so it must not be read.
    let real = file(&d, "caf\u{FFFD}.txt", b"needle");
    assert!(!hit("content:needle", &real));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn content_reads_the_os_path_when_given() {
    let d = dir("ospath");
    let p = d.join("real.txt");
    std::fs::write(&p, b"the needle is here").unwrap();
    let row = Row {
        name: "shown.txt".into(),
        path: d.join("shown.txt").to_string_lossy().into_owned(),
        dir: false,
        os: Some(p),
    };
    assert!(hit("content:needle", &row));
    assert!(!hit("content:absent", &row));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn count_functions_read_lines_and_words() {
    let d = dir("counts");
    let f = file(&d, "a.txt", b"one two\nthree\nfour five six");
    assert!(hit("line-count:3", &f));
    assert!(hit("line-count:>2", &f));
    assert!(!hit("line-count:>100", &f));
    assert!(hit("word-count:6", &f));
    assert!(hit("word-count:5..10", &f));
    assert!(!hit("word-count:10..50", &f));
    assert!(hit("line-count:", &f));
    assert!(hit("ext:txt line-count:3 word-count:<7", &f));
    let empty = file(&d, "empty.txt", b"");
    assert!(hit("line-count:0", &empty));
    assert!(!hit("line-count:", &empty));
    assert!(!hit("line-count:0", &file(&d, "bin.dat", b"a\0b")));
    assert!(!hit("line-count:<10", &Row::new(&d)));
    assert!(parse("word-count:1kb", &Options::default()).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn file_signature_and_crc32_queries_filter_rows() {
    let d = dir("signature");
    let png = file(&d, "a.png", b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR");
    let jpg = file(&d, "b.bin", b"\xFF\xD8\xFF\xE0\0\x10JFIF");
    let txt = file(&d, "c.txt", b"123456789");
    // The row shows another name: the OS path is what is read.
    let shown = Row {
        name: "shown.png".into(),
        path: d.join("shown.png").to_string_lossy().into_owned(),
        dir: false,
        os: Some(d.join("a.png")),
    };
    let rows = [&png, &jpg, &txt, &shown];
    let names = |q: &str| -> Vec<&str> {
        rows.iter()
            .filter(|r| hit(q, r))
            .map(|r| r.name.as_str())
            .collect()
    };
    assert_eq!(names("file-signature:png"), ["a.png", "shown.png"]);
    assert_eq!(
        names("file-signature:jpeg;png"),
        ["a.png", "b.bin", "shown.png"]
    );
    assert_eq!(names("file-signature:JPG"), ["b.bin"]);
    assert_eq!(names("file-signature:"), ["a.png", "b.bin", "shown.png"]);
    assert_eq!(names("!file-signature:png"), ["b.bin", "c.txt"]);
    assert_eq!(names("crc32:cbf43926"), ["c.txt"]);
    assert_eq!(names("crc32:0xCBF43926"), ["c.txt"]);
    assert_eq!(names("crc32:00000000"), Vec::<&str>::new());
    assert!(!hit("file-signature:", &Row::new(&d)));
    assert!(!hit("crc32:00000000", &Row::new(&d)));
    assert!(parse("crc32:cbf43926", &Options::default())
        .unwrap()
        .reads_files());
    assert!(parse("file-signature:png", &Options::default())
        .unwrap()
        .reads_files());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn unknown_signature_and_bad_crc_are_parse_errors() {
    let err = |q: &str| parse(q, &Options::default()).unwrap_err();
    let e = err("file-signature:docx");
    assert_eq!(e.kind, ErrorKind::Value);
    assert_eq!(e.message, "file-signature: unknown type `docx`");
    for q in [
        "crc32:cbf4392",
        "crc32:cbf439260",
        "crc32:xyz43926",
        "crc32:",
        "crc32:>cbf43926",
    ] {
        let e = err(q);
        assert_eq!(e.kind, ErrorKind::Value, "{q}");
    }
    assert_eq!(err("crc32:12").message, "crc32: needs 8 hex digits");
    assert!(err("file-signature:<png").message.contains('<'));
}

#[test]
fn width_height_dimensions_orientation_match_real_files() {
    let d = dir("image");
    let png = file(
        &d,
        "a.png",
        b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02",
    );
    let gif = file(&d, "b.gif", b"GIF89a\x02\0\x05\0");
    let txt = file(&d, "c.txt", b"3x2");
    let folder = Row::new(&d);
    let rows = [&png, &gif, &txt, &folder];
    let names = |q: &str| -> Vec<&str> {
        rows.iter()
            .filter(|r| hit(q, r))
            .map(|r| r.name.as_str())
            .collect()
    };
    assert_eq!(names("width:3"), ["a.png"]);
    assert_eq!(names("wide:<3"), ["b.gif"]);
    assert_eq!(names("height:>1"), ["a.png", "b.gif"]);
    assert_eq!(names("high:4..6"), ["b.gif"]);
    assert_eq!(names("width:"), ["a.png", "b.gif"]);
    assert_eq!(names("dimensions:3x2"), ["a.png"]);
    assert_eq!(names("dimensions:>=2x2"), ["a.png", "b.gif"]);
    assert_eq!(names("dimensions:>2x2"), Vec::<&str>::new());
    assert_eq!(names("dimensions:1x1..3x5"), ["a.png", "b.gif"]);
    assert_eq!(names("dimensions:"), ["a.png", "b.gif"]);
    assert_eq!(names("orientation:portrait"), ["b.gif"]);
    assert_eq!(names("orientation:LANDSCAPE"), ["a.png"]);
    assert_eq!(names("orientation:square"), Vec::<&str>::new());
    assert_eq!(names("ext:png;gif !dimensions:3x2"), ["b.gif"]);
    let err = |q: &str| parse(q, &Options::default()).unwrap_err();
    let e = err("orientation:tall");
    assert_eq!(e.kind, ErrorKind::Value);
    assert_eq!(
        e.message,
        "orientation: `tall` is not landscape, portrait or square"
    );
    assert_eq!(err("dimensions:1920").kind, ErrorKind::Value);
    assert_eq!(err("width:big").kind, ErrorKind::Value);
    let _ = std::fs::remove_dir_all(&d);
}

/// A PNG header: size, bit depth and color type.
fn png(w: u32, h: u32, depth: u8, color: u8) -> Vec<u8> {
    let mut b = b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR".to_vec();
    b.extend(w.to_be_bytes());
    b.extend(h.to_be_bytes());
    b.extend([depth, color]);
    b
}

#[test]
fn bit_depth_reads_the_image_header() {
    let d = dir("bit-depth");
    let rgba = file(&d, "a.png", &png(3, 2, 8, 6));
    let rgb = file(&d, "b.png", &png(3, 2, 8, 2));
    let gif = file(&d, "c.gif", b"GIF89a\x02\0\x05\0\x07");
    let bare = file(
        &d,
        "d.png",
        b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02",
    );
    let txt = file(&d, "e.txt", b"32");
    let rows = [&rgba, &rgb, &gif, &bare, &txt];
    let names = |q: &str| -> Vec<&str> {
        rows.iter()
            .filter(|r| hit(q, r))
            .map(|r| r.name.as_str())
            .collect()
    };
    assert_eq!(names("bpp:32"), ["a.png"]);
    assert_eq!(names("bit-depth:>=24"), ["a.png", "b.png"]);
    assert_eq!(names("bit-depth:<24"), ["c.gif"]);
    assert_eq!(names("bit-depth:8..24"), ["b.png", "c.gif"]);
    assert_eq!(names("bit-depth:"), ["a.png", "b.png", "c.gif"]);
    assert_eq!(
        parse("bpp:deep", &Options::default()).unwrap_err().kind,
        ErrorKind::Value
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn aspect_ratio_matches_ratios_and_numbers() {
    let d = dir("aspect-ratio");
    let wide = file(&d, "a.png", &png(1920, 1080, 8, 2));
    let four = file(&d, "b.png", &png(1024, 768, 8, 2));
    let flat = file(&d, "c.png", &png(100, 0, 8, 2));
    let txt = file(&d, "d.txt", b"16:9");
    let rows = [&wide, &four, &flat, &txt];
    let names = |q: &str| -> Vec<&str> {
        rows.iter()
            .filter(|r| hit(q, r))
            .map(|r| r.name.as_str())
            .collect()
    };
    assert_eq!(names("aspect-ratio:16:9"), ["a.png"]);
    assert_eq!(names("aspect-ratio:16/9"), ["a.png"]);
    assert_eq!(names("aspect-ratio:1.777"), ["a.png"]);
    assert_eq!(names("aspect-ratio:>1.7"), ["a.png"]);
    assert_eq!(names("aspect-ratio:<=4:3"), ["b.png"]);
    assert_eq!(names("aspect-ratio:4:3"), ["b.png"]);
    assert_eq!(names("aspect-ratio:1..1.5"), ["b.png"]);
    assert_eq!(names("aspect-ratio:!=16:9"), ["b.png"]);
    assert_eq!(names("aspect-ratio:"), ["a.png", "b.png"]);
    assert_eq!(names("aspect-ratio:>0"), ["a.png", "b.png"]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn aspect_ratio_refuses_a_bad_value() {
    for q in [
        "aspect-ratio:wide",
        "aspect-ratio:16:0",
        "aspect-ratio:0/9",
        "aspect-ratio:16:x",
        "aspect-ratio:-1.5",
    ] {
        let e = parse(q, &Options::default()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Value, "{q}");
        assert!(e.message.contains("aspect-ratio:"), "{q}: {}", e.message);
    }
}

#[test]
fn image_functions_are_refused_in_file_lists() {
    for q in [
        "width:>1",
        "height:2",
        "dimensions:3x2",
        "orientation:square",
        "wide:",
        "bpp:32",
        "aspect-ratio:16:9",
    ] {
        assert!(parse(q, &Options::default()).unwrap().reads_files(), "{q}");
    }
}
