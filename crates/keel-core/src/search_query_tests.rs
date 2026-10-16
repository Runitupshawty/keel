use super::*;
use crate::index::tests::{walk, write};
use crate::library::tests::folder;
use crate::search::LibrarySearcher;
use keel_search::Searcher;
use std::path::PathBuf;

struct Fixture {
    _files: tempfile::TempDir,
    _data: tempfile::TempDir,
    searcher: LibrarySearcher,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let files = tempfile::tempdir().unwrap();
    let root = files.path().join("lib");
    write(&root.join("a.txt"), "a");
    write(&root.join("b.pdf"), "b");
    write(&root.join("sub/c.pdf"), "c");
    let data = tempfile::tempdir().unwrap();
    let lib = Library::open(data.path(), "s").unwrap();
    let src = lib
        .source(&lib.add_source(folder("A", &root)).unwrap())
        .unwrap();
    walk(&src, &lib.router()).unwrap();
    let root = src.def.root.to_local_path().unwrap();
    Fixture {
        _files: files,
        _data: data,
        searcher: LibrarySearcher(Arc::new(lib)),
        root,
    }
}

fn query(f: &Fixture, q: keel_search::Query) -> Result<Vec<String>> {
    Ok(f.searcher
        .query(&q)?
        .into_iter()
        .map(|h| {
            let p = h.path.to_local_path().unwrap();
            let rel = p.strip_prefix(&f.root).unwrap();
            rel.to_string_lossy().replace('\\', "/")
        })
        .collect())
}

fn text(f: &Fixture, t: &str) -> Vec<String> {
    query(
        f,
        keel_search::Query {
            text: t.into(),
            ..keel_search::Query::default()
        },
    )
    .unwrap()
}

#[test]
fn library_needs_query_routes_only_everything_syntax() {
    for q in ["a|b", "!foo", "<a b>", "dupe:", "startwith:rep", "dc:today"] {
        assert!(library_needs_query(q), "{q}");
    }
    for q in [
        "report",
        "ext:pdf",
        "size:>1mb",
        "kind:photo",
        "tag:x",
        "in:Music",
        "\"a|b\"",
        "C:\\x",
    ] {
        assert!(!library_needs_query(q), "{q}");
    }
}

#[test]
fn everything_query_over_library_records() {
    let f = fixture();
    assert_eq!(text(&f, "*.pdf | *.txt"), ["a.txt", "b.pdf", "sub/c.pdf"]);
    assert_eq!(text(&f, "!*.pdf"), ["a.txt", "sub"]);
    let files = query(
        &f,
        keel_search::Query {
            text: "!*.pdf".into(),
            folders_only: true,
            ..keel_search::Query::default()
        },
    )
    .unwrap();
    assert_eq!(files, ["sub"]);
}

#[test]
fn everything_query_keeps_pane_folder_and_source_filter() {
    let f = fixture();
    let within = query(
        &f,
        keel_search::Query {
            text: "*.pdf | *.txt".into(),
            within: Some(f.root.join("sub")),
            ..keel_search::Query::default()
        },
    )
    .unwrap();
    assert_eq!(within, ["sub/c.pdf"]);
    assert_eq!(
        text(&f, "source:A *.pdf|*.txt"),
        ["a.txt", "b.pdf", "sub/c.pdf"]
    );
    assert!(text(&f, "source:Other *.pdf|*.txt").is_empty());
    assert!(text(&f, "in:Other *.pdf|*.txt").is_empty());
}

#[test]
fn everything_query_parse_error_is_an_error() {
    let f = fixture();
    let q = keel_search::Query {
        text: "<a".into(),
        ..keel_search::Query::default()
    };
    assert!(query(&f, q).is_err());
}

#[test]
fn everything_query_respects_max() {
    let f = fixture();
    let hits = query(
        &f,
        keel_search::Query {
            text: "*.pdf | *.txt".into(),
            max: 2,
            ..keel_search::Query::default()
        },
    )
    .unwrap();
    assert_eq!(hits, ["a.txt", "b.pdf"]);
}
