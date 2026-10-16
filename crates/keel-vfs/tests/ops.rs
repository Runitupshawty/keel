use keel_vfs::{copy_local, move_local, plan_size, Conflict};
use std::{
    cell::RefCell,
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

#[test]
fn copies_tree_and_reports_accurate_totals() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("dest");
    fs::create_dir_all(src.join("empty")).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("a"), b"abc").unwrap();
    fs::write(src.join("b"), b"hello").unwrap();
    assert_eq!(plan_size(std::slice::from_ref(&src)).unwrap(), (8, 4));
    let updates = RefCell::new(Vec::new());
    copy_local(
        &[src],
        &dst,
        Conflict::Skip,
        &|p| updates.borrow_mut().push(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("source/a")).unwrap(), b"abc");
    assert!(dst.join("source/empty").is_dir());
    let updates = updates.borrow();
    let final_p = updates.last().unwrap();
    assert_eq!(
        (
            final_p.done_bytes,
            final_p.total_bytes,
            final_p.done_items,
            final_p.total_items
        ),
        (8, 8, 4, 4)
    );
    assert!(updates
        .windows(2)
        .all(|p| p[0].done_bytes <= p[1].done_bytes));
}

#[test]
fn refuses_folder_into_itself_or_subfolder_including_case_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("child");
    fs::create_dir(&sub).unwrap();
    for dst in [tmp.path().to_path_buf(), sub]
        .into_iter()
        .chain(cfg!(windows).then(|| tmp.path().to_string_lossy().to_uppercase().into()))
    {
        let err = copy_local(
            &[tmp.path().to_path_buf()],
            &dst,
            Conflict::Overwrite,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot copy a folder into itself"));
    }
}

#[test]
fn copy_onto_itself_is_refused_without_changing_contents() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("x.txt");
    fs::write(&src, b"keep").unwrap();
    assert!(copy_local(
        std::slice::from_ref(&src),
        tmp.path(),
        Conflict::Overwrite,
        &|_| {},
        &AtomicBool::new(false)
    )
    .is_err());
    assert_eq!(fs::read(src).unwrap(), b"keep");
}

#[test]
fn all_conflict_modes_preserve_or_replace_as_requested() {
    for conflict in [Conflict::Skip, Conflict::RenameNew, Conflict::Overwrite] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("x.txt");
        let dst = tmp.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"new").unwrap();
        fs::write(dst.join("x.txt"), b"old").unwrap();
        copy_local(&[src], &dst, conflict, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            fs::read(dst.join("x.txt")).unwrap(),
            if conflict == Conflict::Overwrite {
                b"new"
            } else {
                b"old"
            }
        );
        assert_eq!(
            dst.join("x (2).txt").exists(),
            conflict == Conflict::RenameNew
        );
        if conflict == Conflict::RenameNew {
            assert_eq!(fs::read(dst.join("x (2).txt")).unwrap(), b"new");
        }
    }
}

#[test]
fn cancellation_after_first_file_stops_with_partial_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    let sources: Vec<_> = ["a", "b", "c"]
        .map(|name| {
            let p = tmp.path().join(name);
            fs::write(&p, b"data").unwrap();
            p
        })
        .into();
    let cancel = AtomicBool::new(false);
    let last = RefCell::new(None);
    let err = copy_local(
        &sources,
        &dst,
        Conflict::Skip,
        &|p| {
            if p.done_items == 1 {
                cancel.store(true, Ordering::Relaxed);
            }
            *last.borrow_mut() = Some(p);
        },
        &cancel,
    )
    .unwrap_err();
    assert!(err.to_string().contains("cancel"));
    assert_eq!(last.borrow().as_ref().unwrap().done_items, 1);
    assert!(dst.join("a").exists());
    assert!(!dst.join("b").exists());
}

#[test]
fn mid_file_cancel_keeps_existing_destination_and_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("large");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src, vec![42; 16 * 1024 * 1024]).unwrap();
    fs::write(dst.join("large"), b"original").unwrap();
    let cancel = AtomicBool::new(false);
    let err = copy_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Overwrite,
        &|p| {
            if p.done_bytes > 0 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    )
    .unwrap_err();
    assert!(err.to_string().contains("cancel"));
    assert_eq!(fs::read(dst.join("large")).unwrap(), b"original");
    assert!(!dst.join("large.keel-partial").exists());
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    assert_eq!(fs::metadata(src).unwrap().len(), 16 * 1024 * 1024);
}

#[test]
fn move_tree_and_skip_collisions_preserves_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("nested")).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("nested/a"), b"a").unwrap();
    move_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Skip,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(!src.exists());
    assert_eq!(fs::read(dst.join("src/nested/a")).unwrap(), b"a");
    fs::create_dir_all(src.join("nested")).unwrap();
    fs::write(src.join("nested/a"), b"keep").unwrap();
    move_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Skip,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(src.join("nested/a")).unwrap(), b"keep");
    assert_eq!(fs::read(dst.join("src/nested/a")).unwrap(), b"a");
}

#[cfg(windows)]
#[test]
fn refuses_junction_sources_instead_of_copying_their_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("keep"), b"target").unwrap();
    let alias = tmp.path().join("alias");
    assert!(std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&alias)
        .arg(&src)
        .output()
        .unwrap()
        .status
        .success());
    assert!(plan_size(&[alias]).is_err());
}

#[test]
fn hard_link_alias_is_not_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("same");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src, b"preserve").unwrap();
    fs::hard_link(&src, dst.join("same")).unwrap();
    assert!(copy_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Overwrite,
        &|_| {},
        &AtomicBool::new(false)
    )
    .is_err());
    assert_eq!(fs::read(src).unwrap(), b"preserve");
}

#[test]
fn move_merges_into_existing_folder_and_keeps_skipped_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(dst.join("src/sub")).unwrap();
    fs::write(src.join("a"), b"a").unwrap();
    fs::write(src.join("clash"), b"new").unwrap();
    fs::write(src.join("sub/b"), b"b").unwrap();
    fs::write(dst.join("src/clash"), b"old").unwrap();
    fs::write(dst.join("src/sub/c"), b"c").unwrap();
    move_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Skip,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let merged = dst.join("src");
    assert_eq!(fs::read(merged.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(merged.join("sub/b")).unwrap(), b"b");
    assert_eq!(fs::read(merged.join("sub/c")).unwrap(), b"c");
    assert_eq!(fs::read(merged.join("clash")).unwrap(), b"old");
    // Moved items are gone from the source; the skipped one (and its folder) stay.
    assert!(!src.join("a").exists() && !src.join("sub").exists());
    assert_eq!(fs::read(src.join("clash")).unwrap(), b"new");
}

/// Set KEEL_TEST_OTHER_VOLUME to a writable folder on a different drive than %TEMP%.
#[test]
fn cross_volume_move_copies_then_deletes_each_source() {
    let Some(other) = std::env::var_os("KEEL_TEST_OTHER_VOLUME") else {
        eprintln!("KEEL_TEST_OTHER_VOLUME not set; skipping cross-volume move");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir_in(other).unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a"), b"a").unwrap();
    fs::write(src.join("sub/b"), vec![7; 3 << 20]).unwrap();
    fs::create_dir(dst.path().join("src")).unwrap();
    fs::write(dst.path().join("src/a"), b"old").unwrap();
    let updates = RefCell::new(Vec::new());
    move_local(
        std::slice::from_ref(&src),
        dst.path(),
        Conflict::Skip,
        &|p| updates.borrow_mut().push(p.done_bytes),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.path().join("src/a")).unwrap(), b"old");
    assert_eq!(fs::read(src.join("a")).unwrap(), b"a");
    assert_eq!(
        fs::metadata(dst.path().join("src/sub/b")).unwrap().len(),
        3 << 20
    );
    assert!(!src.join("sub").exists());
    // Copied with per-chunk progress, not renamed in one step.
    assert!(updates.borrow().iter().any(|&b| b > 0 && b < 3 << 20));
}

/// Backdates `path` by two days.
fn age(path: &std::path::Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 3600);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[test]
fn copies_sweep_day_old_staging_leftovers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("a.txt");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src, b"new").unwrap();
    for name in [
        "a.txt.keel-partial",
        "b.keel-partial-12-3",
        "fresh.keel-partial-12-4",
        "notes.keel-partial-draft.txt",
    ] {
        fs::write(dst.join(name), b"left").unwrap();
        if !name.starts_with("fresh") {
            age(&dst.join(name));
        }
    }
    let cancel = AtomicBool::new(false);
    copy_local(&[src], &dst, Conflict::Skip, &|_| {}, &cancel).unwrap();
    let mut left: Vec<_> = fs::read_dir(&dst)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "a.txt",
            "fresh.keel-partial-12-4",
            "notes.keel-partial-draft.txt"
        ]
    );
}

/// Polish backlog: `.lnk` shortcuts are ordinary files (only symlinks and junctions are
/// refused), so copy and move take them like any file.
#[test]
fn lnk_shortcut_files_copy_and_move() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    // Shell link header magic (0x4C) + CLSID bytes: content does not matter to the copy.
    let body = [
        0x4C, 0, 0, 0, 1, 0x14, 2, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46,
    ];
    fs::write(src.join("App.lnk"), body).unwrap();
    fs::write(src.join("Other.lnk"), body).unwrap();
    let none = AtomicBool::new(false);
    copy_local(&[src.join("App.lnk")], &dst, Conflict::Skip, &|_| {}, &none).unwrap();
    move_local(
        &[src.join("Other.lnk")],
        &dst,
        Conflict::Skip,
        &|_| {},
        &none,
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("App.lnk")).unwrap(), body);
    assert_eq!(fs::read(dst.join("Other.lnk")).unwrap(), body);
    assert!(src.join("App.lnk").exists() && !src.join("Other.lnk").exists());
}

/// Polish backlog: on macOS/Linux a copy tries a reflink first and falls back to a
/// chunked copy; either way bytes, progress and mtime match.
#[cfg(unix)]
#[test]
fn copy_keeps_bytes_and_mtime_with_or_without_reflink() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("big.bin");
    let dst = tmp.path().join("out");
    fs::create_dir(&dst).unwrap();
    let data: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
    fs::write(&src, &data).unwrap();
    let last = RefCell::new(0);
    copy_local(
        std::slice::from_ref(&src),
        &dst,
        Conflict::Skip,
        &|p| *last.borrow_mut() = p.done_bytes,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), data);
    assert_eq!(*last.borrow(), data.len() as u64);
    let mtime = |p: &std::path::Path| fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(mtime(&src), mtime(&dst.join("big.bin")));
}

/// Polish backlog: a Skip transfer reports how many items it left alone.
#[test]
fn skip_reports_skipped_count() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(dst.join("sub")).unwrap();
    for f in ["a.txt", "b.txt", "sub/c.txt"] {
        fs::write(src.join(f), "new").unwrap();
    }
    fs::write(dst.join("sub/c.txt"), "old").unwrap();
    let last = RefCell::new(None);
    copy_local(
        &[src.join("a.txt"), src.join("b.txt"), src.join("sub")],
        &dst,
        Conflict::Skip,
        &|p| *last.borrow_mut() = Some(p),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(last.borrow().as_ref().unwrap().skipped, 1);
    assert_eq!(fs::read_to_string(dst.join("sub/c.txt")).unwrap(), "old");
}

/// `transfer_landed` says where each top-level source went, whether the transfer made the
/// target, and whether everything under it arrived; skipped sources are not listed.
#[test]
fn transfer_landed_reports_each_top_level_source() {
    use keel_vfs::ops::{transfer_landed, Landed};
    use keel_vfs::{Router, VPath};
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
    fs::create_dir_all(src.join("dir")).unwrap();
    fs::create_dir_all(dst.join("dir")).unwrap();
    fs::write(src.join("new.txt"), b"n").unwrap();
    fs::write(src.join("same.txt"), b"s").unwrap();
    fs::write(dst.join("same.txt"), b"old").unwrap();
    fs::write(src.join("dir/inner.txt"), b"i").unwrap();
    fs::write(dst.join("dir/inner.txt"), b"keep").unwrap();
    let router = Router::new();
    fn v(p: impl AsRef<std::path::Path>) -> VPath {
        VPath::local(p)
    }
    let run = |names: &[&str], mv: bool, conflict: Conflict| {
        let paths: Vec<VPath> = names.iter().map(|n| v(src.join(n))).collect();
        let mut landed = Vec::new();
        let cancel = AtomicBool::new(false);
        transfer_landed(
            &paths,
            &v(&dst),
            mv,
            conflict,
            &|_| {},
            &cancel,
            &router,
            &mut landed,
        )
        .unwrap();
        landed
    };
    let landed = run(&["new.txt", "same.txt", "dir"], false, Conflict::Skip);
    let at = |n: &str, to: &str, new, complete| Landed {
        source: v(src.join(n)),
        target: v(dst.join(to)),
        new,
        complete,
    };
    // same.txt was skipped; dir merged into the folder there, its file skipped.
    assert_eq!(
        landed,
        [
            at("new.txt", "new.txt", true, true),
            at("dir", "dir", false, false)
        ]
    );
    let landed = run(&["same.txt"], false, Conflict::RenameNew);
    assert_eq!(landed, [at("same.txt", "same (2).txt", true, true)]);
    fs::remove_file(dst.join("new.txt")).unwrap();
    let landed = run(&["new.txt"], true, Conflict::Skip);
    assert_eq!(landed, [at("new.txt", "new.txt", true, true)]);
    assert!(!src.join("new.txt").exists() && dst.join("new.txt").exists());
}

/// Two sources of one name (picked from search results in two folders) moved together
/// with Overwrite: the second never replaces the first, which is already gone from its
/// folder. It is skipped and stays where it was.
#[test]
fn overwrite_never_replaces_a_file_the_same_move_placed() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, dst) = (
        tmp.path().join("a"),
        tmp.path().join("b"),
        tmp.path().join("dst"),
    );
    for d in [&a, &b, &dst] {
        fs::create_dir(d).unwrap();
    }
    fs::write(a.join("notes.txt"), b"from a").unwrap();
    fs::write(b.join("notes.txt"), b"from b").unwrap();
    move_local(
        &[a.join("notes.txt"), b.join("notes.txt")],
        &dst,
        Conflict::Overwrite,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("notes.txt")).unwrap(), b"from a");
    assert_eq!(fs::read(b.join("notes.txt")).unwrap(), b"from b");
}

/// A folder moved whole by one rename, then a second folder of its name merged into it:
/// the files the first one brought are the move's own and are never written over.
#[test]
fn overwrite_never_replaces_a_file_inside_a_folder_the_same_move_placed() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, dst) = (
        tmp.path().join("a"),
        tmp.path().join("b"),
        tmp.path().join("dst"),
    );
    for d in [a.join("docs"), b.join("docs"), dst.clone()] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(a.join("docs/notes.txt"), b"from a").unwrap();
    fs::write(b.join("docs/notes.txt"), b"from b").unwrap();
    move_local(
        &[a.join("docs"), b.join("docs")],
        &dst,
        Conflict::Overwrite,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("docs/notes.txt")).unwrap(), b"from a");
    assert_eq!(fs::read(b.join("docs/notes.txt")).unwrap(), b"from b");
}

/// Resumed after a stop, a move remembers what its earlier run recorded it moved:
/// a later source of the same name does not write over it.
#[test]
fn a_resumed_move_never_replaces_a_file_its_earlier_run_moved() {
    use keel_vfs::{
        ops::{transfer_resumable, Journal},
        Router, VPath,
    };
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, dst) = (
        tmp.path().join("a"),
        tmp.path().join("b"),
        tmp.path().join("dst"),
    );
    for d in [&a, &b, &dst] {
        fs::create_dir(d).unwrap();
    }
    fs::write(a.join("notes.txt"), b"from a").unwrap();
    fs::write(b.join("notes.txt"), b"from b").unwrap();
    let (router, cancel) = (Router::new(), AtomicBool::new(false));
    let recorded = RefCell::new(std::collections::HashMap::new());
    let run = |src: &std::path::Path, placed| {
        let mut journal = Journal::new(placed, None, |fresh, _| {
            recorded.borrow_mut().extend(fresh);
            Ok(())
        });
        transfer_resumable(
            &[VPath::local(src)],
            &VPath::local(&dst),
            true,
            Conflict::Overwrite,
            &|_| {},
            &cancel,
            &router,
            &mut journal,
        )
        .unwrap();
        // As recorded every few files, and when a run stops.
        journal.flush().unwrap();
    };
    run(&a.join("notes.txt"), Default::default());
    let earlier = recorded.borrow().clone();
    run(&b.join("notes.txt"), earlier);
    assert_eq!(fs::read(dst.join("notes.txt")).unwrap(), b"from a");
    assert_eq!(fs::read(b.join("notes.txt")).unwrap(), b"from b");
}

/// Runs a journaled transfer of `src` into `dst`, starting from what an earlier run
/// recorded (`placed`), and returns what this run recorded with its result.
fn resume(
    src: &std::path::Path,
    dst: &std::path::Path,
    moving: bool,
    placed: std::collections::HashMap<keel_vfs::VPath, keel_vfs::ops::Placed>,
) -> (
    std::collections::HashMap<keel_vfs::VPath, keel_vfs::ops::Placed>,
    anyhow::Result<()>,
) {
    use keel_vfs::{
        ops::{transfer_resumable, Journal},
        Router, VPath,
    };
    let (router, cancel) = (Router::new(), AtomicBool::new(false));
    let recorded = RefCell::new(placed.clone());
    let mut journal = Journal::new(placed, None, |fresh, _| {
        recorded.borrow_mut().extend(fresh);
        Ok(())
    });
    let result = transfer_resumable(
        &[VPath::local(src)],
        &VPath::local(dst),
        moving,
        Conflict::Overwrite,
        &|_| {},
        &cancel,
        &router,
        &mut journal,
    )
    .map(drop);
    // As recorded every few files, and when a run stops.
    journal.flush().unwrap();
    drop(journal);
    (recorded.into_inner(), result)
}

/// A resumed move found a file at a source its earlier run moved: a new file put there
/// while the move was stopped. It is neither removed nor copied over the moved one.
#[test]
fn a_resumed_move_keeps_a_new_file_at_a_moved_source() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, dst) = (tmp.path().join("a"), tmp.path().join("dst"));
    for d in [&a, &dst] {
        fs::create_dir(d).unwrap();
    }
    fs::write(a.join("a.txt"), b"moved").unwrap();
    let (earlier, first) = resume(&a.join("a.txt"), &dst, true, Default::default());
    first.unwrap();
    assert!(!a.join("a.txt").exists());
    fs::write(a.join("a.txt"), b"a new file, written while stopped").unwrap();
    let (_, second) = resume(&a.join("a.txt"), &dst, true, earlier);
    let err = second.unwrap_err();
    assert!(
        err.downcast_ref::<keel_vfs::ops::SourceChanged>().is_some(),
        "{err:#}"
    );
    assert_eq!(
        fs::read(a.join("a.txt")).unwrap(),
        b"a new file, written while stopped"
    );
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"moved");
}

/// A resumed copy whose source changed since its earlier run placed it: the change is
/// reported, never skipped as done, and neither file is touched.
#[test]
fn a_resumed_copy_does_not_skip_a_changed_source() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, dst) = (tmp.path().join("a"), tmp.path().join("dst"));
    for d in [&a, &dst] {
        fs::create_dir(d).unwrap();
    }
    fs::write(a.join("a.txt"), b"first").unwrap();
    let (earlier, first) = resume(&a.join("a.txt"), &dst, false, Default::default());
    first.unwrap();
    // Unchanged, the earlier run's file counts as done.
    let (_, again) = resume(&a.join("a.txt"), &dst, false, earlier.clone());
    again.unwrap();
    fs::write(a.join("a.txt"), b"changed while stopped").unwrap();
    let (_, second) = resume(&a.join("a.txt"), &dst, false, earlier);
    let err = second.unwrap_err();
    assert!(
        err.downcast_ref::<keel_vfs::ops::SourceChanged>().is_some(),
        "{err:#}"
    );
    assert_eq!(fs::read(a.join("a.txt")).unwrap(), b"changed while stopped");
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"first");
}

/// The volume at `dir` takes NFC and NFD spellings of a name as one file (APFS).
#[cfg(target_os = "macos")]
fn normalization_blind(dir: &std::path::Path) -> bool {
    let probe = dir.join("probe-caf\u{e9}");
    fs::write(&probe, b"").unwrap();
    let blind = dir.join("probe-cafe\u{301}").exists();
    fs::remove_file(probe).unwrap();
    blind
}

/// Two picked files named café.txt, one NFC and one NFD, moved together with Overwrite
/// (to another volume when KEEL_TEST_OTHER_VOLUME is set, where small files go through
/// the copy pool): the second never lands on the first, whose source is gone.
#[cfg(target_os = "macos")]
#[test]
fn a_move_of_nfc_and_nfd_twins_never_loses_one() {
    let tmp = tempfile::tempdir().unwrap();
    let other =
        std::env::var_os("KEEL_TEST_OTHER_VOLUME").map(|o| tempfile::tempdir_in(o).unwrap());
    let dst = other.as_ref().map_or(tmp.path(), |o| o.path()).join("dst");
    let (x, y) = (tmp.path().join("x"), tmp.path().join("y"));
    for d in [&x, &y, &dst] {
        fs::create_dir(d).unwrap();
    }
    if !normalization_blind(&dst) {
        eprintln!("the destination volume tells NFC from NFD; skipping");
        return;
    }
    let (nfc, nfd) = (x.join("caf\u{e9}.txt"), y.join("cafe\u{301}.txt"));
    fs::write(&nfc, b"nfc").unwrap();
    fs::write(&nfd, b"nfd").unwrap();
    move_local(
        &[nfc, nfd.clone()],
        &dst,
        Conflict::Overwrite,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("caf\u{e9}.txt")).unwrap(), b"nfc");
    assert_eq!(fs::read(&nfd).unwrap(), b"nfd");
}

/// The same twins copied with KeepBoth on one volume (both go through the copy pool):
/// the second waits for the first, then takes a free name.
#[cfg(target_os = "macos")]
#[test]
fn a_copy_of_nfc_and_nfd_twins_keeps_both() {
    let tmp = tempfile::tempdir().unwrap();
    let (x, y, dst) = (
        tmp.path().join("x"),
        tmp.path().join("y"),
        tmp.path().join("dst"),
    );
    for d in [&x, &y, &dst] {
        fs::create_dir(d).unwrap();
    }
    if !normalization_blind(&dst) {
        eprintln!("the temp volume tells NFC from NFD; skipping");
        return;
    }
    fs::write(x.join("caf\u{e9}.txt"), b"nfc").unwrap();
    fs::write(y.join("cafe\u{301}.txt"), b"nfd").unwrap();
    copy_local(
        &[x.join("caf\u{e9}.txt"), y.join("cafe\u{301}.txt")],
        &dst,
        Conflict::RenameNew,
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fs::read(dst.join("caf\u{e9}.txt")).unwrap(), b"nfc");
    assert_eq!(fs::read(dst.join("caf\u{e9} (2).txt")).unwrap(), b"nfd");
}
