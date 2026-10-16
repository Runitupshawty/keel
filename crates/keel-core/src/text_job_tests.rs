use super::*;
use crate::index::tests::{eventually, walk, write};
use crate::library::tests::{folder, remote};
use crate::{JobStatus, LibraryQuery};
use std::time::Duration;

/// A text reader for tests: `.txt` and `.md` are their text (cut at the caps), `.doc` is
/// damaged, `.slow` hangs until its file is deleted, `.bin` is no text.
pub(crate) fn extractor() -> TextExtractor {
    TextExtractor {
        extensions: &["txt", "md", "doc", "slow", "bin"],
        extract: Arc::new(|path, ext, caps| {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if size > caps.max_bytes {
                return TextOutcome::SkippedSize;
            }
            match ext {
                "doc" => TextOutcome::Failed("not a valid Word document".into()),
                "bin" => TextOutcome::SkippedKind,
                "slow" => {
                    // Stuck for as long as the test lets it, however slow the machine is
                    // (a fixed sleep past the abandon time can end before a starved job
                    // stops waiting). The cap only keeps a failed test from leaking it.
                    let start = Instant::now();
                    while path.exists() && start.elapsed() < Duration::from_secs(300) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    TextOutcome::Done {
                        text: "late".into(),
                        truncated: false,
                    }
                }
                _ => {
                    let text = std::fs::read_to_string(path).unwrap_or_default();
                    let truncated = text.chars().count() > caps.max_chars;
                    TextOutcome::Done {
                        text: text.chars().take(caps.max_chars).collect(),
                        truncated,
                    }
                }
            }
        }),
    }
}

fn library(data: &Path, root: &Path) -> (Library, SourceId) {
    let lib = Library::open(data, "t").unwrap();
    lib.set_pause_on_battery(false);
    lib.set_hash_after_walk(false);
    lib.set_text_extractor(extractor());
    let id = lib.add_source(folder("docs", root)).unwrap();
    walk(&lib.source(&id).unwrap(), &lib.router()).unwrap();
    (lib, id)
}

/// Runs the source's text job to its end.
fn run(lib: &Library, id: &SourceId) -> crate::JobInfo {
    let job = lib.index_text(id).unwrap().expect("documents to read");
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    info
}

fn rows(lib: &Library, id: &SourceId) -> i64 {
    lib.source(id)
        .unwrap()
        .store
        .get()
        .unwrap()
        .query_row("SELECT count(*) FROM record_text", [], |r| r.get(0))
        .unwrap()
}

pub(crate) fn names(lib: &Library, q: &str) -> Vec<String> {
    let mut v: Vec<String> = lib
        .search(&LibraryQuery::parse(q, 0).unwrap())
        .unwrap()
        .into_iter()
        .map(|h| h.name)
        .collect();
    v.sort();
    v
}

#[test]
fn a_source_of_mixed_files_is_read_and_a_changed_file_read_again() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let f = files.path();
    for i in 0..20 {
        write(
            &f.join(format!("notes/n{i:02}.txt")),
            &format!("entry {i} zebra"),
        );
    }
    for i in 0..4 {
        write(&f.join(format!("m{i}.md")), "# Keel\nquarterly figures");
    }
    for i in 0..3 {
        write(&f.join(format!("old{i}.doc")), "damaged");
    }
    write(&f.join("blob.bin"), "\0\0");
    write(&f.join("empty.txt"), "");
    write(&f.join("photo.png"), "not read: no reader");
    let (lib, id) = library(data.path(), f);
    let info = run(&lib, &id);
    assert!(
        info.log
            .contains("29 documents read: 25 indexed (366 characters), 1 skipped, 3 failed"),
        "{}",
        info.log
    );
    assert!(info.log.contains("old0.doc: not a valid Word document"));
    assert_eq!(rows(&lib, &id), 29, "the png has no row");
    let stats = lib.stats();
    assert!(stats.index_contents);
    assert_eq!(
        stats.text,
        TextCounts {
            documents: 25,
            skipped: 1,
            failed: 3,
            chars: 366,
        }
    );
    assert!(stats.per_source[0].contents);
    assert_eq!(names(&lib, "zebra").len(), 20);
    assert_eq!(
        names(&lib, "quarterly"),
        ["m0.md", "m1.md", "m2.md", "m3.md"]
    );
    // Nothing left to read: no job.
    assert_eq!(lib.index_text(&id).unwrap(), None);

    // A changed file is read again (its size changed); the old words leave the index.
    std::thread::sleep(Duration::from_millis(20));
    write(&f.join("notes/n00.txt"), "entry 0 giraffe and more");
    let src = lib.source(&id).unwrap();
    walk(&src, &lib.router()).unwrap();
    let info = run(&lib, &id);
    assert!(
        info.log.contains("1 documents read: 1 indexed"),
        "{}",
        info.log
    );
    assert_eq!(names(&lib, "giraffe"), ["n00.txt"]);
    assert_eq!(names(&lib, "zebra").len(), 19);

    // A deleted file takes its text along (the record's delete trigger).
    std::fs::remove_file(f.join("m0.md")).unwrap();
    walk(&src, &lib.router()).unwrap();
    assert_eq!(rows(&lib, &id), 28);
    let left: i64 = src
        .store
        .get()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM record_content WHERE record_content MATCH 'quarterly'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 3);
}

#[test]
fn caps_skip_big_files_cut_long_ones_and_abandon_stuck_readers() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let f = files.path();
    write(&f.join("big.txt"), &"x".repeat(2_000));
    write(&f.join("long.md"), &"word ".repeat(100));
    write(&f.join("stuck.slow"), "zzz");
    let (lib, id) = library(data.path(), f);
    lib.set_text_caps(TextCaps {
        max_bytes: 1_000,
        max_pdf_bytes: 1_000,
        max_chars: 50,
        time: Duration::from_millis(100),
    });
    let info = run(&lib, &id);
    assert!(info.log.contains("stuck.slow: timed out"), "{}", info.log);
    let src = lib.source(&id).unwrap();
    let status = |name: &str| -> (i64, i64, bool) {
        src.store
            .get()
            .unwrap()
            .query_row(
                "SELECT t.status, t.chars, t.truncated FROM record_text t
                 JOIN record r ON r.id = t.record WHERE r.name = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(status("big.txt"), (SKIPPED_SIZE, 0, false));
    assert_eq!(status("long.md"), (DONE, 50, true));
    assert_eq!(status("stuck.slow"), (FAILED, 0, false));
    assert_eq!(lib.shared.text_abandoned.load(Ordering::SeqCst), 1);
    // The abandoned reader ends once released and is no longer counted.
    std::fs::remove_file(f.join("stuck.slow")).unwrap();
    eventually("the stuck reader ends", || {
        lib.shared.text_abandoned.load(Ordering::SeqCst) == 0
    });
}

#[test]
fn a_stopped_job_resumes_from_its_checkpoint() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let n = CHECKPOINT_EVERY * 2;
    for i in 0..n {
        write(&files.path().join(format!("{i:03}.txt")), "resume words");
    }
    let (lib, id) = library(data.path(), files.path());
    lib.shared
        .jobs
        .stop_at_checkpoint
        .store(true, Ordering::SeqCst);
    let job = lib.index_text(&id).unwrap().unwrap();
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Running);
    assert_eq!(rows(&lib, &id), CHECKPOINT_EVERY as i64);
    drop(lib);

    let lib = Library::open(data.path(), "t").unwrap();
    lib.set_pause_on_battery(false);
    lib.set_text_extractor(extractor());
    assert_eq!(lib.jobs().info(job).unwrap().status, JobStatus::Running);
    assert_eq!(lib.jobs().resume_all().unwrap(), [job]);
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(info.log.contains("resumed"));
    // Counted once each: continued after the checkpoint, not from the start.
    assert!(
        info.log.contains(&format!("{n} documents read")),
        "{}",
        info.log
    );
    assert_eq!(rows(&lib, &id), n as i64);
}

#[test]
fn activity_pauses_the_job() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    for i in 0..5 {
        write(&files.path().join(format!("{i}.txt")), "paused");
    }
    let (lib, id) = library(data.path(), files.path());
    lib.shared.busy_until.store(u64::MAX, Ordering::SeqCst);
    let job = lib.index_text(&id).unwrap().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rows(&lib, &id), 0, "paused while the user is busy");
    // A walk meanwhile asks for another round instead of a second job.
    assert_eq!(lib.index_text(&id).unwrap(), None);
    lib.shared.busy_until.store(0, Ordering::SeqCst);
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    assert_eq!(rows(&lib, &id), 5);
    assert!(lib.shared.text_jobs.lock().is_empty());
}

#[test]
fn the_switches_turn_reading_and_searching_off_and_on() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    write(&files.path().join("a.txt"), "walrus");
    let (lib, id) = library(data.path(), files.path());
    run(&lib, &id);
    assert_eq!(names(&lib, "walrus"), ["a.txt"]);

    // Off for the source: its text is deleted and no longer searched.
    lib.set_source_contents(&id, Some(false)).unwrap();
    assert_eq!(lib.source_contents(&id).unwrap(), (Some(false), false));
    assert_eq!(rows(&lib, &id), 0);
    assert!(names(&lib, "walrus").is_empty());
    assert_eq!(lib.index_text(&id).unwrap(), None, "nothing read while off");
    // Back to its default (on for a local folder): read again.
    lib.set_source_contents(&id, None).unwrap();
    assert_eq!(lib.source_contents(&id).unwrap(), (None, true));
    eventually("read again", || rows(&lib, &id) == 1);
    eventually("job ended", || lib.shared.text_jobs.lock().is_empty());
    assert_eq!(names(&lib, "walrus"), ["a.txt"]);

    // The library's setting off: every source's text goes; it stays off after a reopen.
    lib.set_index_contents(false).unwrap();
    assert_eq!(rows(&lib, &id), 0);
    assert!(!lib.stats().index_contents);
    drop(lib);
    let lib = Library::open(data.path(), "t").unwrap();
    lib.set_text_extractor(extractor());
    assert!(!lib.index_contents());
    assert!(lib.start_text_jobs().is_empty());
    lib.set_index_contents(true).unwrap();
    eventually("read again", || rows(&lib, &id) == 1);
}

#[test]
fn remote_sources_are_read_only_when_their_switch_is_on() {
    let data = tempfile::tempdir().unwrap();
    let lib = Library::open(data.path(), "t").unwrap();
    lib.set_pause_on_battery(false);
    lib.set_text_extractor(extractor());
    let mem = Arc::new(keel_vfs::memory::MemoryProvider::new());
    mem.put("/srv/far.txt", "remote okapi");
    mem.put("/srv/big.txt", vec![b'x'; 2_000]);
    lib.router()
        .register_remote_provider("box".into(), mem.clone());
    let id = lib.add_source(remote("server", "sftp://box/srv")).unwrap();
    let src = lib.source(&id).unwrap();
    walk(&src, &lib.router()).unwrap();
    // Off by default: nothing is downloaded.
    assert_eq!(lib.source_contents(&id).unwrap(), (None, false));
    assert_eq!(lib.index_text(&id).unwrap(), None);
    assert!(!lib.stats().per_source[0].contents);
    // A copy a reader never deleted (the program stopped while it read) is swept when the
    // job starts.
    std::fs::write(src.store_dir().join("text-leftover.txt"), "left").unwrap();
    // On: read through the provider (a copy in the store's folder, removed after).
    lib.set_text_caps(TextCaps {
        max_bytes: 1_000,
        ..TEXT_CAPS
    });
    lib.set_source_contents(&id, Some(true)).unwrap();
    eventually("read", || rows(&lib, &id) == 2);
    eventually("job ended", || lib.shared.text_jobs.lock().is_empty());
    assert_eq!(names(&lib, "okapi"), ["far.txt"]);
    let left: Vec<_> = std::fs::read_dir(src.store_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("text-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(
        lib.stats().text.skipped,
        1,
        "over the cap: never downloaded"
    );
}

// --- the search (Task 62) ---

/// Four documents: `ferry.txt` has the word in its name, two others in their text.
fn ferries(files: &Path) -> (tempfile::TempDir, Library, SourceId) {
    write(
        &files.join("budget.txt"),
        "Keel quarterly budget for the ferry",
    );
    write(&files.join("ferry.txt"), "timetable");
    write(
        &files.join("notes.md"),
        "The ferry leaves at noon, NEAR the dock (or not).",
    );
    write(&files.join("other.txt"), "nothing here");
    let data = tempfile::tempdir().unwrap();
    let (lib, id) = library(data.path(), files);
    run(&lib, &id);
    (data, lib, id)
}

#[test]
fn words_match_names_and_contents_and_terms_restrict_them() {
    let files = tempfile::tempdir().unwrap();
    let (_data, lib, _) = ferries(files.path());
    assert_eq!(
        names(&lib, "ferry"),
        ["budget.txt", "ferry.txt", "notes.md"]
    );
    // The name hit ranks first; content hits carry a snippet.
    let hits = lib
        .search(&LibraryQuery::parse("ferry", 0).unwrap())
        .unwrap();
    assert_eq!(hits[0].name, "ferry.txt");
    assert!(hits[0].snippet.is_none());
    for h in &hits[1..] {
        let s = h.snippet.as_ref().expect("a content hit has a snippet");
        assert!(s.text.chars().count() <= crate::search::SNIPPET_CHARS);
        assert!(
            s.marks
                .iter()
                .any(|&(a, b)| s.text[a..b].eq_ignore_ascii_case("ferry")),
            "{s:?}"
        );
    }
    assert_eq!(names(&lib, "name:ferry"), ["ferry.txt"]);
    assert_eq!(names(&lib, "content:ferry"), ["budget.txt", "notes.md"]);
    assert_eq!(
        names(&lib, "ferry -content:noon"),
        ["budget.txt", "ferry.txt"]
    );
    assert_eq!(names(&lib, "-content:ferry ext:md"), Vec::<String>::new());
    assert_eq!(names(&lib, "ferry contents:off"), ["ferry.txt"]);
    assert_eq!(names(&lib, "\"ferry leaves\""), ["notes.md"]);
    assert_eq!(names(&lib, "content:\"leaves at noon\""), ["notes.md"]);
    // The last word is a prefix (3 characters or more); `content:` words are whole.
    assert_eq!(names(&lib, "quarte"), ["budget.txt"]);
    assert!(names(&lib, "content:quarte").is_empty());
    assert_eq!(names(&lib, "content:ferry name:notes"), ["notes.md"]);
    assert_eq!(names(&lib, "content:dock kind:document"), ["notes.md"]);
    // Snippets only for the first hits asked for.
    let mut q = LibraryQuery::parse("content:ferry", 0).unwrap();
    q.snippets = 1;
    let hits = lib.search(&q).unwrap();
    assert_eq!(hits.iter().filter(|h| h.snippet.is_some()).count(), 1);
}

#[test]
fn fts5_operators_typed_by_the_user_are_plain_words() {
    let files = tempfile::tempdir().unwrap();
    let (_data, lib, id) = ferries(files.path());
    let src = lib.source(&id).unwrap();
    for text in [
        "NEAR(",
        "NEAR(ferry dock)",
        "\"ferry",
        "ferry\"",
        "a\"b\"c",
        "*",
        "ferry*",
        "OR",
        "ferry OR budget",
        "AND NOT",
        "^ferry",
        "(ferry",
        "ferry:",
        "{text}: ferry",
        "content:*",
        "content:\"\"",
        "content:NEAR(",
        "-content:\"",
        "name:\"",
        "-content:OR content:AND",
        "\u{E000}ferry\u{E001}",
    ] {
        let q = LibraryQuery::parse(text, 0).unwrap();
        let hits = crate::search::search_source(&src, &q, crate::now(), true);
        assert!(hits.is_ok(), "{text}: {hits:?}");
    }
    // Operators are words: `OR` does not widen, `NEAR(ferry dock)` is the words.
    assert!(names(&lib, "ferry OR budget").is_empty());
    assert_eq!(names(&lib, "NEAR(the dock)"), ["notes.md"]);
}

#[test]
fn snippets_are_one_line_and_bounded() {
    let raw = format!(
        "  first\n\n line {}{}{} and {} \t end",
        crate::search::MARK_ON,
        "word",
        crate::search::MARK_OFF,
        "x".repeat(400)
    );
    let s = crate::search::Snippet::from_marked(&raw);
    assert!(s.text.starts_with("first line word and x"), "{s:?}");
    assert_eq!(s.marks, [(11, 15)]);
    assert_eq!(&s.text[11..15], "word");
    assert_eq!(s.text.chars().count(), crate::search::SNIPPET_CHARS);
    assert!(s.text.ends_with('\u{2026}'));
    // A long document: the snippet stays short.
    let files = tempfile::tempdir().unwrap();
    let body = format!(
        "{} narwhal {}",
        "filler ".repeat(3_000),
        "tail ".repeat(3_000)
    );
    write(&files.path().join("long.txt"), &body);
    let data = tempfile::tempdir().unwrap();
    let (lib, id) = library(data.path(), files.path());
    run(&lib, &id);
    let hits = lib
        .search(&LibraryQuery::parse("narwhal", 0).unwrap())
        .unwrap();
    let s = hits[0].snippet.as_ref().unwrap();
    assert!(
        s.text.chars().count() <= crate::search::SNIPPET_CHARS,
        "{s:?}"
    );
    assert!(s.text.contains("narwhal"));
}

/// Review of 0.22.0, B1/B2: a reader that takes the process down (an abort no panic hook
/// sees) leaves the record it was reading in the store's meta; the next run marks that
/// record failed instead of reading it again at every start, until the file changes.
#[test]
fn a_record_whose_reader_took_the_process_down_is_not_read_again() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let f = files.path();
    write(&f.join("boom.txt"), "crater");
    write(&f.join("fine.txt"), "meadow");
    let (lib, id) = library(data.path(), f);
    let src = lib.source(&id).unwrap();
    let boom: i64 = (src.store.get().unwrap())
        .query_row("SELECT id FROM record WHERE name = 'boom.txt'", [], |r| {
            r.get(0)
        })
        .unwrap();
    // As the store is left when the process dies while a reader has boom.txt open.
    src.store.set_meta(READING, &boom.to_string()).unwrap();
    let info = run(&lib, &id);
    assert!(
        info.log
            .contains("boom.txt: the program stopped while reading it"),
        "{}",
        info.log
    );
    assert!(info.log.contains("1 failed"), "{}", info.log);
    assert_eq!(names(&lib, "meadow"), ["fine.txt"]);
    assert!(names(&lib, "crater").is_empty(), "never read again");
    assert_eq!(src.store.meta(READING).unwrap(), None);
    assert_eq!(lib.index_text(&id).unwrap(), None, "nothing left to read");
    // Changed: read again, and the marker is gone after a normal read.
    std::thread::sleep(Duration::from_millis(20));
    write(&f.join("boom.txt"), "crater again");
    walk(&src, &lib.router()).unwrap();
    run(&lib, &id);
    assert_eq!(names(&lib, "crater"), ["boom.txt"]);
    assert_eq!(src.store.meta(READING).unwrap(), None);
    // A marker naming no record is dropped.
    src.store.set_meta(READING, "999999").unwrap();
    write(&f.join("new.txt"), "lagoon");
    walk(&src, &lib.router()).unwrap();
    let info = run(&lib, &id);
    assert!(info.log.contains("0 failed"), "{}", info.log);
    assert_eq!(names(&lib, "lagoon"), ["new.txt"]);
    assert_eq!(src.store.meta(READING).unwrap(), None);
}

/// Review of 0.22.0, M2: filters (`ext:`, `kind:`, `tag:`, `dm:`, `size:`) applied after
/// the best `max * 4` content candidates starved the documents they ask for: 1,200 .txt
/// with the word three times outranked the five .md with it once, and `invoice ext:md`
/// found nothing.
#[test]
fn filters_do_not_starve_content_hits() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let f = files.path();
    for i in 0..1_200 {
        write(&f.join(format!("t/{i:04}.txt")), "invoice invoice invoice");
    }
    for i in 0..300 {
        write(&f.join(format!("u/{i:03}.txt")), "unrelated words");
    }
    for i in 0..5 {
        write(&f.join(format!("m{i}.md")), "one invoice here");
    }
    let (lib, id) = library(data.path(), f);
    run(&lib, &id);
    let hits = |s: &str| {
        let mut q = LibraryQuery::parse(s, 0).unwrap();
        q.max = 100;
        lib.search(&q).unwrap().len()
    };
    assert_eq!(hits("invoice"), 100);
    assert_eq!(hits("invoice ext:md"), 5);
    assert_eq!(hits("content:invoice ext:md"), 5);
    assert_eq!(hits("content:invoice size:<20"), 5);
}

/// Review of 0.22.0, M3: a drive letter mapped to a share is a local path, so only its
/// volume's type tells it apart: such a root is not read by default (the volume faked as a
/// network one here), until its switch is turned on. A local folder's volume is not one.
#[test]
fn a_root_on_a_network_volume_is_not_read_by_default() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    write(&files.path().join("a.txt"), "walrus");
    let lib = Library::open(data.path(), "t").unwrap();
    lib.set_pause_on_battery(false);
    lib.set_hash_after_walk(false);
    lib.set_text_extractor(extractor());
    let id = lib.add_source(folder("mapped", files.path())).unwrap();
    let src = lib.source(&id).unwrap();
    src.network.set(true).unwrap();
    walk(&src, &lib.router()).unwrap();
    assert_eq!(lib.source_contents(&id).unwrap(), (None, false));
    assert_eq!(lib.index_text(&id).unwrap(), None);
    lib.set_source_contents(&id, Some(true)).unwrap();
    eventually("read", || rows(&lib, &id) == 1);
    eventually("job ended", || lib.shared.text_jobs.lock().is_empty());

    let local = tempfile::tempdir().unwrap();
    let id = lib.add_source(folder("local", local.path())).unwrap();
    assert_eq!(lib.source_contents(&id).unwrap(), (None, true));
    assert_eq!(lib.source(&id).unwrap().network.get(), Some(&false));
}

/// Review of 0.22.0, minor 5: a document's own U+E000 and U+E001 (the snippets' emphasis
/// marks) are taken out of its text, so they never show as matched words.
#[test]
fn a_documents_own_emphasis_marks_are_not_marks() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    write(
        &files.path().join("odd.txt"),
        "\u{E000}alpha\u{E001} beta \u{E001}walrus",
    );
    let (lib, id) = library(data.path(), files.path());
    run(&lib, &id);
    let hits = lib
        .search(&LibraryQuery::parse("content:walrus", 0).unwrap())
        .unwrap();
    let s = hits[0].snippet.as_ref().expect("a snippet");
    assert_eq!(s.text, "alpha beta walrus");
    assert_eq!(s.marks, [(11, 17)]);
}

/// Review of 0.22.0, minor 1: a read that ends after contents were turned off for its
/// source writes nothing (checked inside the save's transaction, not before it).
#[test]
fn a_read_that_ends_after_the_switch_went_off_writes_nothing() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    write(&files.path().join("a.txt"), "walrus");
    let (lib, id) = library(data.path(), files.path());
    let src = lib.source(&id).unwrap();
    let rec = pending(&src, "a.txt");
    lib.set_source_contents(&id, Some(false)).unwrap();
    let done = TextOutcome::Done {
        text: "walrus".into(),
        truncated: false,
    };
    save(&lib.shared, &src, &rec, done.clone()).unwrap();
    assert_eq!(rows(&lib, &id), 0);
    lib.set_source_contents(&id, Some(true)).unwrap();
    eventually("job ended", || lib.shared.text_jobs.lock().is_empty());
    save(&lib.shared, &src, &rec, done).unwrap();
    assert_eq!(rows(&lib, &id), 1);
}

fn pending(src: &Source, name: &str) -> Pending {
    (src.store.get().unwrap())
        .query_row(
            "SELECT id, path, name, size, mtime FROM record WHERE name = ?1",
            [name],
            |r| {
                Ok(Pending {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    name: r.get(2)?,
                    size: r.get::<_, i64>(3)? as u64,
                    mtime: r.get(4)?,
                })
            },
        )
        .unwrap()
}

fn failed_rows(lib: &Library, id: &SourceId) -> i64 {
    (lib.source(id).unwrap().store.get().unwrap())
        .query_row(
            "SELECT count(*) FROM record_text WHERE status = ?1",
            [FAILED],
            |r| r.get(0),
        )
        .unwrap()
}

/// Audit text_job.rs:472: a drive unplugged mid-round fails every read; none of those
/// failures is saved, and the round after it comes back reads them all.
#[test]
fn a_source_that_goes_offline_mid_round_saves_no_failures() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().join("drive");
    let gone = files.path().join("unplugged");
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&root.join(name), "puffin");
    }
    let (lib, id) = library(data.path(), &root);
    let (from, to) = (root.clone(), gone.clone());
    let first = Arc::new(AtomicBool::new(true));
    let normal = extractor();
    lib.set_text_extractor(TextExtractor {
        extensions: normal.extensions,
        extract: Arc::new(move |path, ext, caps| {
            if first.swap(false, Ordering::SeqCst) {
                std::fs::rename(&from, &to).unwrap();
                return TextOutcome::Failed("no such file".into());
            }
            (normal.extract)(path, ext, caps)
        }),
    });
    let info = run(&lib, &id);
    assert!(
        info.log.contains("docs: went offline, stopped"),
        "{}",
        info.log
    );
    assert_eq!(rows(&lib, &id), 0, "{}", info.log);

    std::fs::rename(&gone, &root).unwrap();
    run(&lib, &id);
    assert_eq!(rows(&lib, &id), 3);
    assert_eq!(failed_rows(&lib, &id), 0);
    assert_eq!(names(&lib, "puffin"), ["a.txt", "b.txt", "c.txt"]);
}

#[test]
fn a_failed_document_on_a_reachable_source_is_still_saved_as_failed() {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    write(&files.path().join("a.txt"), "puffin");
    write(&files.path().join("broken.doc"), "garbage");
    write(&files.path().join("c.txt"), "puffin");
    let (lib, id) = library(data.path(), files.path());
    run(&lib, &id);
    assert_eq!(rows(&lib, &id), 3);
    assert_eq!(failed_rows(&lib, &id), 1);
    assert_eq!(names(&lib, "puffin"), ["a.txt", "c.txt"]);
}

/// Audit extract.rs:116: a download cut short by a stop is the stop, not the document's
/// failure; nothing is saved and nothing is left in the store's folder.
#[test]
fn a_cancelled_download_saves_nothing() {
    let data = tempfile::tempdir().unwrap();
    let lib = Library::open(data.path(), "t").unwrap();
    let mem = Arc::new(keel_vfs::memory::MemoryProvider::new());
    mem.put("/srv/far.txt", "remote okapi");
    lib.router().register_remote_provider("box".into(), mem);
    let id = lib.add_source(remote("server", "sftp://box/srv")).unwrap();
    let src = lib.source(&id).unwrap();
    walk(&src, &lib.router()).unwrap();
    let ctx = JobCtx::stopped(lib.shared.clone());
    let err = read(&ctx, &src, None, &pending(&src, "far.txt"), &extractor()).unwrap_err();
    assert!(err.is::<crate::Cancelled>(), "{err:#}");
    assert_eq!(rows(&lib, &id), 0);
    let left = std::fs::read_dir(src.store_dir()).unwrap().flatten();
    assert!(!left
        .into_iter()
        .any(|e| e.file_name().to_string_lossy().starts_with("text-")));
}
