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
    src: Arc<Source>,
    root: PathBuf,
}

fn fixture() -> Fixture {
    fixture_of(&["a.txt", "b.pdf", "sub/c.pdf"])
}

fn fixture_of(names: &[&str]) -> Fixture {
    let files = tempfile::tempdir().unwrap();
    let root = files.path().join("lib");
    for n in names {
        write(&root.join(n), n);
    }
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
        src,
        root,
    }
}

/// Tags the records at `paths` with a new tag `name`.
fn tag(f: &Fixture, name: &str, paths: &[&str]) {
    let c = f.src.store.get().unwrap();
    c.execute("INSERT INTO tag(name) VALUES (?1)", [name])
        .unwrap();
    for p in paths {
        c.execute(
            "INSERT INTO record_tag(record, tag) SELECT r.id, t.id FROM record r, tag t \
             WHERE r.path = ?1 AND t.name = ?2",
            [p, name],
        )
        .unwrap();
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
        "Re: x",
        "http://a",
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

#[test]
fn library_needs_query_leaves_unknown_colon_words_alone() {
    for q in ["Re: invoice", "notes: q3", "http://a", "node://x"] {
        assert!(!library_needs_query(q), "{q}");
    }
    for q in ["dupe:", "startwith:a", "a|b", "!x"] {
        assert!(library_needs_query(q), "{q}");
    }
}

#[test]
fn everything_query_keeps_library_filters() {
    let f = fixture_of(&["draft.txt", "final.txt", "final2.txt"]);
    tag(&f, "work", &["draft.txt", "final.txt"]);
    assert_eq!(text(&f, "tag:work !draft"), ["final.txt"]);
    assert_eq!(
        text(&f, "contents:off final|draft"),
        ["draft.txt", "final.txt", "final2.txt"]
    );
}

#[test]
fn everything_query_rejects_library_filters_inside_operators() {
    let f = fixture();
    for t in ["!tag:x foo|bar", "<tag:a|tag:b>", "tag: a|b"] {
        let q = keel_search::Query {
            text: t.into(),
            ..keel_search::Query::default()
        };
        let e = query(&f, q).unwrap_err().to_string();
        assert!(
            e.contains("tag:") && !e.contains("not yet supported"),
            "{t}: {e}"
        );
    }
}

#[test]
fn everything_query_evaluates_rows_without_collecting() {
    let names: Vec<String> = (0..20)
        .map(|i| format!("f{:02}.{}", 19 - i, if i % 2 == 0 { "a" } else { "b" }))
        .collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let f = fixture_of(&refs);
    let hits = query(
        &f,
        keel_search::Query {
            text: "*.a|*.b".into(),
            max: 3,
            ..keel_search::Query::default()
        },
    )
    .unwrap();
    assert_eq!(hits, ["f00.b", "f01.a", "f02.b"]);
}

#[test]
fn everything_query_with_a_set_function_stops_at_the_cap() {
    let f = fixture();
    let q = keel_search::Query {
        text: "dupe:".into(),
        ..keel_search::Query::default()
    };
    let e = f
        .searcher
        .0
        .search_everything_hits_capped(&q, 2)
        .unwrap_err();
    assert!(e.to_string().contains("more than 2 library records"), "{e}");
    assert!(f.searcher.0.search_everything_hits_capped(&q, 10).is_ok());
}

#[test]
fn typed_in_folder_scopes_everything_syntax() {
    let f = fixture_of(&["a/x.txt", "a/y.pdf", "b/z.txt"]);
    let text = format!("in:{} *.txt|*.pdf", f.root.join("a").display());
    let mut got = query(
        &f,
        keel_search::Query {
            text,
            // The typed folder replaces the pane's.
            within: Some(f.root.join("b")),
            ..keel_search::Query::default()
        },
    )
    .unwrap();
    got.sort();
    assert_eq!(got, ["a/x.txt", "a/y.pdf"]);
}

#[test]
fn search_everything_hits_carry_record_ids_and_sources() {
    let f = fixture();
    let lib = &f.searcher.0;
    let q = keel_search::Query {
        text: "!a.txt".into(),
        ..keel_search::Query::default()
    };
    let hits = lib.search_everything_hits(&q).unwrap();
    assert!(!hits.is_empty());
    for h in &hits {
        assert_eq!(lib.record_at(&h.path).unwrap(), Some(h.record.clone()));
        assert_eq!(h.record.source, f.src.id);
        assert_eq!(h.source_label, "A");
        assert_eq!(h.name, h.path.name());
        assert_ne!(h.name, "a.txt");
    }
    let plain: Vec<_> = lib.search_everything(&q).unwrap();
    assert_eq!(
        plain.iter().map(|h| &h.path).collect::<Vec<_>>(),
        hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
}
