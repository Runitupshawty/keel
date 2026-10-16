use super::*;
use crate::index::tests::{fake_source, fake_tree, id_of, library_with, walk, write, State};
use crate::library::tests::folder;
use crate::oplog::OUTSIDE;
use crate::{JobStatus, SourceKind};
use keel_vfs::Router;
use parking_lot::Mutex;
use std::{path::Path, sync::Arc};

fn v(p: &Path) -> VPath {
    VPath::local(p)
}

fn set_cas(src: &Source, rel: &str, cas: &[u8]) {
    let id = id_of(src, rel).unwrap();
    src.store
        .get()
        .unwrap()
        .execute(
            "UPDATE record SET cas_id = ?2 WHERE id = ?1",
            rusqlite::params![id, cas],
        )
        .unwrap();
}

fn run(lib: &Library, op: Op) -> crate::JobInfo {
    let plan = validate_preview_execute(lib, op).unwrap();
    let id = plan.execute(lib, true).unwrap();
    lib.jobs().wait(id).unwrap()
}

#[test]
fn preview_projects_from_the_index_with_last_copy_warnings() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("keep/a.txt"), "aaaa");
    write(&root.join("keep/b.txt"), "b");
    write(&root.join("other/c.txt"), "cc");
    write(&root.join("other/a.txt"), "x");
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    set_cas(&src, "keep/a.txt", &[1]);
    set_cas(&src, "keep/b.txt", &[2]);
    set_cas(&src, "other/c.txt", &[2]);

    let keep = v(&root.join("keep"));
    let plan = validate_preview_execute(
        &lib,
        Op::Delete {
            paths: vec![keep.clone()],
        },
    )
    .unwrap();
    assert_eq!(
        plan.changes,
        [Change {
            action: Action::Delete,
            from: keep.clone(),
            to: None,
            files: 2,
            bytes: 5,
        }]
    );
    assert_eq!(
        plan.warnings,
        [Warning::LastCopy {
            path: keep.clone(),
            files: 1,
        }]
    );

    // Deleting both copies of content 2 makes them last copies too.
    let other = v(&root.join("other"));
    let plan = validate_preview_execute(
        &lib,
        Op::Delete {
            paths: vec![keep.clone(), other.clone()],
        },
    )
    .unwrap();
    assert_eq!(
        plan.warnings,
        [
            // other/a.txt has no content id.
            Warning::ContentUnverified {
                path: other.clone(),
                files: 1,
            },
            Warning::LastCopy {
                path: keep.clone(),
                files: 2,
            },
            Warning::LastCopy {
                path: other.clone(),
                files: 1,
            },
        ]
    );

    let plan = validate_preview_execute(
        &lib,
        Op::Copy {
            src: vec![v(&root.join("keep/a.txt"))],
            dst_dir: other.clone(),
            on_conflict: OnConflict::Skip,
        },
    )
    .unwrap();
    assert_eq!(
        plan.warnings,
        [Warning::Exists {
            path: other.join("a.txt"),
            on_conflict: OnConflict::Skip,
        }]
    );
    assert_eq!((plan.changes[0].files, plan.changes[0].bytes), (1, 4));
}

#[test]
fn invalid_operations_are_refused() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("keep/a.txt"), "a");
    write(&root.join("keep/b.txt"), "b");
    write(&root.join("keep/sub/c.txt"), "c");
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    let keep = v(&root.join("keep"));
    let refused = |op: Op, why: &str| {
        let err = validate_preview_execute(&lib, op).unwrap_err();
        assert!(format!("{err:#}").contains(why), "{err:#} (wanted {why})");
    };
    refused(
        Op::Copy {
            src: vec![keep.clone()],
            dst_dir: keep.join("sub"),
            on_conflict: OnConflict::Skip,
        },
        "into itself",
    );
    refused(
        Op::Move {
            src: vec![keep.join("a.txt")],
            dst_dir: keep.clone(),
            on_conflict: OnConflict::Skip,
        },
        "already in",
    );
    refused(
        Op::Copy {
            src: vec![keep.join("a.txt")],
            dst_dir: keep.join("b.txt"),
            on_conflict: OnConflict::Skip,
        },
        "not a folder",
    );
    refused(
        Op::Rename {
            path: keep.join("a.txt"),
            new_name: "b.txt".into(),
        },
        "already exists",
    );
    refused(
        Op::Rename {
            path: keep.join("a.txt"),
            new_name: "x/y".into(),
        },
        "invalid name",
    );
    refused(
        Op::Delete {
            paths: vec![keep.join("missing.txt")],
        },
        "does not exist",
    );
    refused(Op::Delete { paths: vec![] }, "nothing to delete");
}

#[test]
fn a_case_only_rename_previews_on_a_case_blind_disk() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("dir/report.txt"), "r");
    if !root.join("dir/REPORT.TXT").exists() {
        return; // case-sensitive volume: nothing to show
    }
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    let op = Op::Rename {
        path: v(&root.join("dir/report.txt")),
        new_name: "Report.txt".into(),
    };
    let plan = validate_preview_execute(&lib, op.clone()).unwrap();
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.changes[0].action, Action::Rename);
    assert_eq!(plan.changes[0].to, Some(v(&root.join("dir/Report.txt"))));
    let info = run(&lib, op);
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    let names: Vec<_> = std::fs::read_dir(root.join("dir"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["Report.txt"]);
}

#[test]
fn a_plan_that_no_longer_matches_is_not_executed() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("keep/a.txt"), "a");
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    let keep = v(&root.join("keep"));
    let delete = Op::Delete {
        paths: vec![keep.clone()],
    };
    let plan = validate_preview_execute(&lib, delete.clone()).unwrap();
    // More files now (a log file grows): counts drift, the confirmed shape still holds.
    write(&root.join("keep/b.txt"), "b");
    walk(&src, &lib.router()).unwrap();
    let grown = validate_preview_execute(&lib, delete.clone()).unwrap();
    assert_eq!(grown.changes[0].files, 2);
    assert!(same_shape(&grown, &plan));
    // A new kind of warning does not: a content id appears, making a.txt a last copy.
    set_cas(&src, "keep/a.txt", &[9]);
    let err = plan.clone().execute(&lib, true).unwrap_err();
    let fresh = err.downcast::<PlanChanged>().unwrap().0;
    assert_eq!(*fresh, validate_preview_execute(&lib, delete).unwrap());
    assert!(fresh
        .warnings
        .iter()
        .any(|w| matches!(w, Warning::LastCopy { .. })));
    // Without the recheck here, the job checks before its first step and fails.
    let job = plan.clone().execute(&lib, false).unwrap();
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Failed);
    assert!(
        info.log.contains("changed since the preview"),
        "{}",
        info.log
    );
    assert!(root.join("keep").exists(), "nothing ran");
    assert!(lib.op_log(1).unwrap().is_empty(), "nothing logged as run");
    let job = fresh.execute(&lib, false).unwrap();
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    assert!(!root.join("keep").exists());
}

/// Runs an op job as if resumed after a crash right after item 0's side effects.
fn resume_after_crash(lib: &Library, op: Op, target_existed: bool) -> crate::JobInfo {
    let job = lib
        .jobs()
        .spawn(Box::new(ExecJob {
            marks: vec![Started {
                item: 0,
                target_existed,
            }],
            ..ExecJob::new(op, None, None)
        }))
        .unwrap();
    lib.jobs().wait(job).unwrap()
}

#[test]
fn a_step_that_ran_before_a_crash_is_not_run_again() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("a.txt"), "a");
    write(&root.join("b.txt"), "b");
    std::fs::create_dir_all(root.join("dst")).unwrap();
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();

    // The move happened, the checkpoint after it did not.
    std::fs::rename(root.join("a.txt"), root.join("dst/a.txt")).unwrap();
    let mv = Op::Move {
        src: vec![v(&root.join("a.txt"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Skip,
    };
    let info = resume_after_crash(&lib, mv, false);
    assert_eq!(info.status, JobStatus::Done);
    assert!(
        info.log.contains("resumed after the step had run"),
        "{}",
        info.log
    );
    assert_eq!(lib.op_log(1).unwrap()[0].result, "ok", "done, not skipped");
    assert!(id_of(&src, "dst/a.txt").is_some(), "index caught up");
    assert!(id_of(&src, "a.txt").is_none());

    // A copy that renames on conflict: its target appeared, so no second copy.
    std::fs::copy(root.join("b.txt"), root.join("dst/b.txt")).unwrap();
    let copy = Op::Copy {
        src: vec![v(&root.join("b.txt"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::RenameNew,
    };
    assert_eq!(
        resume_after_crash(&lib, copy.clone(), false).status,
        JobStatus::Done
    );
    let mut names: Vec<_> = std::fs::read_dir(root.join("dst"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["a.txt", "b.txt"]);
    // The crash came before the copy (its target name was already taken): it runs.
    assert_eq!(resume_after_crash(&lib, copy, true).status, JobStatus::Done);
    assert_eq!(std::fs::read_dir(root.join("dst")).unwrap().count(), 3);
}

#[test]
fn an_operation_on_an_unreachable_source_fails_instead_of_skipping() {
    let state = Arc::new(Mutex::new(State {
        fail: None,
        lists_left: None,
    }));
    let router = Arc::new(Router::new());
    let fake = Arc::new(fake_tree(state.clone()));
    let (_data, lib, src) = library_with(fake_source(&router, &state, SourceKind::Share));
    router.register(fake.clone());
    lib.set_router(router.clone());
    walk(&src, &router).unwrap();
    let f = VPath::parse("fake://box/f.txt").unwrap();
    let plan = validate_preview_execute(&lib, Op::Delete { paths: vec![f] }).unwrap();
    state.lock().lists_left = Some(0); // the host went away
    let job = plan.execute(&lib, true).unwrap();
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Failed);
    assert!(info.log.contains("source box is offline"), "{}", info.log);
    let entry = &lib.op_log(1).unwrap()[0];
    assert_eq!(entry.ok, Some(false));
    assert!(fake.1.lock().is_empty(), "nothing removed");
    assert!(matches!(*src.status.read(), SourceStatus::Offline { .. }));
}

#[test]
fn offline_sources_preview_from_their_last_generation() {
    let state = Arc::new(Mutex::new(State {
        fail: None,
        lists_left: None,
    }));
    let router = Arc::new(Router::new());
    let (_data, lib, src) = library_with(fake_source(&router, &state, SourceKind::Share));
    lib.set_router(router.clone());
    walk(&src, &router).unwrap();
    state.lock().lists_left = Some(0);
    assert!(walk(&src, &router).is_err());
    let a = VPath::parse("fake://box/a").unwrap();
    let plan = validate_preview_execute(
        &lib,
        Op::Delete {
            paths: vec![a.clone()],
        },
    )
    .unwrap();
    assert_eq!((plan.changes[0].files, plan.changes[0].bytes), (1, 7));
    assert_eq!(
        plan.warnings,
        [
            Warning::OfflineSource {
                source: src.id.clone(),
                label: "box".into(),
            },
            Warning::Permanent { path: a.clone() },
            Warning::ContentUnverified { path: a, files: 1 },
        ]
    );
}

#[test]
fn executed_operations_update_the_index_and_the_op_log() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("src/a.txt"), "a");
    std::fs::create_dir_all(root.join("dst")).unwrap();
    std::fs::create_dir_all(root.join("moved")).unwrap();
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();

    let info = run(
        &lib,
        Op::Copy {
            src: vec![v(&root.join("src/a.txt"))],
            dst_dir: v(&root.join("dst")),
            on_conflict: OnConflict::Skip,
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(root.join("dst/a.txt").is_file());
    let copied = id_of(&src, "dst/a.txt").expect("copy indexed");

    let info = run(
        &lib,
        Op::Rename {
            path: v(&root.join("dst/a.txt")),
            new_name: "b.txt".into(),
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert_eq!(
        id_of(&src, "dst/b.txt"),
        Some(copied),
        "rename keeps identity"
    );
    assert_eq!(id_of(&src, "dst/a.txt"), None);

    let info = run(
        &lib,
        Op::Move {
            src: vec![v(&root.join("dst/b.txt"))],
            dst_dir: v(&root.join("moved")),
            on_conflict: OnConflict::Skip,
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(root.join("moved/b.txt").is_file());
    assert_eq!(
        id_of(&src, "moved/b.txt"),
        Some(copied),
        "move keeps identity"
    );

    let log = lib.op_log(10).unwrap();
    let kinds: Vec<_> = log.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["move", "rename", "copy"]);
    assert!(
        log.iter().all(|e| e.result == "ok" && e.ok == Some(true)),
        "{log:?}"
    );
    assert_eq!(
        log[2].payload["src"][0],
        serde_json::json!(v(&root.join("src/a.txt")).display())
    );
}

#[test]
fn op_log_never_records_outside_paths_or_secrets() {
    let files = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = files.path().join("lib");
    write(&root.join("a.txt"), "a");
    let (_data, lib, src) = library_with(folder("f", &root));
    walk(&src, &lib.router()).unwrap();
    let info = run(
        &lib,
        Op::Copy {
            src: vec![v(&root.join("a.txt"))],
            dst_dir: v(outside.path()),
            on_conflict: OnConflict::Skip,
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(outside.path().join("a.txt").is_file());
    let info = run(
        &lib,
        Op::Rename {
            path: v(&root.join("a.txt")),
            new_name: "token=abc123.txt".into(),
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);

    let log = lib.op_log(10).unwrap();
    assert_eq!(log[1].payload["dst"], serde_json::json!(OUTSIDE));
    assert_eq!(
        log[1].payload["src"][0],
        serde_json::json!(v(&root.join("a.txt")).display())
    );
    let raw: String = lib
        .shared
        .db
        .get()
        .unwrap()
        .query_row(
            "SELECT group_concat(payload || result, '|') FROM op_log",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let outside_text = outside.path().display().to_string();
    let outside_name = outside.path().file_name().unwrap().to_string_lossy();
    assert!(!raw.contains(&outside_text), "{raw}");
    assert!(!raw.contains(&*outside_name), "{raw}");
    assert!(!raw.contains("abc123"), "{raw}");
}

#[test]
fn remote_deletes_run_through_the_provider_and_skip_vanished_paths() {
    let state = Arc::new(Mutex::new(State {
        fail: None,
        lists_left: None,
    }));
    let router = Arc::new(Router::new());
    let fake = Arc::new(fake_tree(state.clone()));
    let (_data, lib, src) = library_with(fake_source(&router, &state, SourceKind::Share));
    router.register(fake.clone());
    lib.set_router(router.clone());
    walk(&src, &router).unwrap();
    let f = VPath::parse("fake://box/f.txt").unwrap();
    let plan = validate_preview_execute(
        &lib,
        Op::Delete {
            paths: vec![f.clone()],
        },
    )
    .unwrap();
    // No trash on this provider, and nothing is known about other copies.
    assert_eq!(
        plan.warnings,
        [
            Warning::Permanent { path: f.clone() },
            Warning::ContentUnverified {
                path: f.clone(),
                files: 1
            },
        ]
    );
    // Executed after the path vanished from the plan's second item: skipped, not failed.
    let job = lib
        .jobs()
        .spawn(Box::new(ExecJob::new(
            Op::Delete {
                paths: vec![f, VPath::parse("fake://box/gone.txt").unwrap()],
            },
            None,
            None,
        )))
        .unwrap();
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(info.log.contains("skipped"), "{}", info.log);
    assert_eq!(*fake.1.lock(), ["/f.txt"]);
    let entry = &lib.op_log(1).unwrap()[0];
    assert_eq!((entry.result.as_str(), entry.ok), ("1 skipped", Some(true)));
}

#[test]
fn a_resumed_operation_continues_at_its_checkpoint() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("a.txt"), "a");
    write(&root.join("b.txt"), "b");
    std::fs::create_dir_all(root.join("dst")).unwrap();
    let (_data, lib, _src) = library_with(folder("f", root));
    let job = lib
        .jobs()
        .spawn(Box::new(ExecJob {
            next: 1,
            ..ExecJob::new(
                Op::Copy {
                    src: vec![v(&root.join("a.txt")), v(&root.join("b.txt"))],
                    dst_dir: v(&root.join("dst")),
                    on_conflict: OnConflict::Skip,
                },
                None,
                None,
            )
        }))
        .unwrap();
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    assert!(!root.join("dst/a.txt").exists());
    assert!(root.join("dst/b.txt").is_file());
}

/// Review item 4: an operation over 3,000 one-byte files (top-level items) runs in < 3 s
/// where a plain copy of them takes 0.34 s: its overhead over the plain copy (measured
/// here too, as file system speed varies widely) stays under 2.66 s. The plain copy (small
/// files on the copy worker pool) stays under 2.5 s, 1,200 files a second (outside CI).
/// `cargo test -p keel-core --release -- --ignored three_thousand --nocapture`
#[test]
#[ignore]
fn three_thousand_items_copy_fast() {
    const N: usize = 3_000;
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("dst")).unwrap();
    for i in 0..N {
        std::fs::write(root.join(format!("src/{i}.txt")), "x").unwrap();
    }
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    let paths: Vec<_> = (0..N).map(|i| root.join(format!("src/{i}.txt"))).collect();
    let plain = || {
        let out = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let never = std::sync::atomic::AtomicBool::new(false);
        let skip = keel_vfs::ops::Conflict::Skip;
        keel_vfs::ops::copy_local(&paths, out.path(), skip, &|_| {}, &never).unwrap();
        start.elapsed()
    };
    plain(); // warm (a scanner reads each new file once)
    let plain = plain();
    let start = std::time::Instant::now();
    let op = Op::Copy {
        src: paths.iter().map(|p| v(p)).collect(),
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Skip,
    };
    let plan = validate_preview_execute(&lib, op).unwrap();
    let id = plan.execute(&lib, false).unwrap();
    let info = lib.jobs().wait(id).unwrap();
    let took = start.elapsed();
    eprintln!("copied {N} items in {took:?} (a plain copy: {plain:?})");
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert_eq!(std::fs::read_dir(root.join("dst")).unwrap().count(), N);
    assert!(id_of(&src, &format!("dst/{}.txt", N - 1)).is_some());
    let overhead = took.saturating_sub(plain);
    assert!(
        overhead < std::time::Duration::from_millis(2_660),
        "took {took:?}, a plain copy {plain:?}"
    );
    assert!(
        std::env::var_os("CI").is_some() || plain < std::time::Duration::from_millis(2_500),
        "a plain copy took {plain:?}"
    );
}

/// Review item 1: a folder copy killed after 10 of its 150 files resumes with the rest, not
/// as done and not into a second folder (whatever the conflict policy).
#[test]
fn a_folder_copy_killed_halfway_resumes_with_every_file() {
    for on_conflict in [
        OnConflict::Skip,
        OnConflict::RenameNew,
        OnConflict::Overwrite,
    ] {
        let files = tempfile::tempdir().unwrap();
        let root = files.path();
        for i in 0..150 {
            write(&root.join(format!("album/{i:03}.jpg")), "photo");
        }
        std::fs::create_dir_all(root.join("dst")).unwrap();
        let (_data, lib, src) = library_with(folder("f", root));
        walk(&src, &lib.router()).unwrap();
        // The kill: 10 files were copied (as the copy does: same modified time), the
        // folder exists, nothing was recorded.
        std::fs::create_dir_all(root.join("dst/album")).unwrap();
        let copied: Vec<_> = (0..10)
            .map(|i| root.join(format!("album/{i:03}.jpg")))
            .collect();
        let (never, skip) = (Default::default(), keel_vfs::ops::Conflict::Skip);
        keel_vfs::ops::copy_local(&copied, &root.join("dst/album"), skip, &|_| {}, &never).unwrap();
        let copy = Op::Copy {
            src: vec![v(&root.join("album"))],
            dst_dir: v(&root.join("dst")),
            on_conflict,
        };
        let info = resume_after_crash(&lib, copy, false);
        assert_eq!(
            info.status,
            JobStatus::Done,
            "{on_conflict:?}: {}",
            info.log
        );
        assert!(info.log.contains("resumed at file 1"), "{}", info.log);
        let copied = std::fs::read_dir(root.join("dst/album")).unwrap().count();
        assert_eq!(copied, 150, "{on_conflict:?}");
        assert_eq!(
            std::fs::read_dir(root.join("dst")).unwrap().count(),
            1,
            "{on_conflict:?}: no second folder"
        );
        assert!(id_of(&src, "dst/album/149.jpg").is_some(), "merge indexed");
    }
}

/// Batches: the marks of a batch are written before it runs, so a resumed batch settles
/// each of its items.
#[test]
fn a_resumed_batch_settles_each_item() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    for name in ["a.txt", "b.txt", "c.txt"] {
        write(&root.join(name), name);
    }
    std::fs::create_dir_all(root.join("dst")).unwrap();
    let (_data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    // Killed after moving a.txt of a three-item batch.
    std::fs::rename(root.join("a.txt"), root.join("dst/a.txt")).unwrap();
    let mv = Op::Move {
        src: ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(|n| v(&root.join(n)))
            .collect(),
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Skip,
    };
    let job = lib
        .jobs()
        .spawn(Box::new(ExecJob {
            marks: (0..3)
                .map(|item| Started {
                    item,
                    target_existed: false,
                })
                .collect(),
            ..ExecJob::new(mv, None, None)
        }))
        .unwrap();
    let info = lib.jobs().wait(job).unwrap();
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert_eq!(lib.op_log(1).unwrap()[0].result, "ok");
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert!(root.join("dst").join(name).is_file(), "{name}");
        assert!(id_of(&src, &format!("dst/{name}")).is_some(), "{name}");
        assert!(id_of(&src, name).is_none(), "{name}");
    }
}

/// Every file under `dir`: (path relative to it, content).
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy();
                out.push((rel.replace('\\', "/"), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

const MIB: usize = 1 << 20;
/// 20 small files, one of 12 MiB, 10 more after it (in copy order).
const SMALL: usize = 20;

/// `root/album` as above, and a library over `root` with `root/dst`, walked.
fn album(root: &Path) -> (tempfile::TempDir, Library) {
    std::fs::create_dir_all(root.join("album")).unwrap();
    for i in 0..SMALL {
        let name = root.join(format!("album/{i:03}.txt"));
        std::fs::write(name, vec![i as u8; 1024]).unwrap();
    }
    let big: Vec<u8> = (0..12 * MIB).map(|i| (i % 251) as u8).collect();
    std::fs::write(root.join("album/big.bin"), big).unwrap();
    for i in 0..10 {
        std::fs::write(root.join(format!("album/z{i}.txt")), format!("z{i}")).unwrap();
    }
    std::fs::create_dir_all(root.join("dst")).unwrap();
    let (data, lib, src) = library_with(folder("f", root));
    walk(&src, &lib.router()).unwrap();
    (data, lib)
}

/// Runs `op` (previewed, as confirmed) until 6 MiB of `big.bin` are written, then stops it
/// as a crash would: the library goes, the job stays pending. Returns its id.
fn stop_halfway(lib: &Library, op: Op) -> crate::JobId {
    let plan = validate_preview_execute(lib, op.clone()).unwrap();
    let files = plan.changes.iter().map(|c| c.files).sum();
    let job = ExecJob {
        crash_at: Some((SMALL * 1024 + 6 * MIB) as u64),
        ..ExecJob::new(op, Some(plan), Some(files))
    };
    let id = lib.jobs().spawn(Box::new(job)).unwrap();
    let info = lib.jobs().wait(id).unwrap();
    assert_eq!(info.status, JobStatus::Running, "{}", info.log);
    id
}

/// The staging file (`.keel-partial-…`) in `dir`.
fn staging(dir: &Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains(".keel-partial"))
}

/// Reopens the library at `data` and runs the pending job `id` to its end.
fn resume_job(data: &Path, id: crate::JobId, router: Option<Arc<Router>>) -> crate::JobInfo {
    let lib = Library::open(data, "t").unwrap();
    if let Some(router) = router {
        lib.set_router(router);
    }
    assert_eq!(lib.jobs().resume_all().unwrap(), [id]);
    lib.jobs().wait(id).unwrap()
}

/// A folder copy stopped halfway through a big file continues there after a restart:
/// the files it placed are not written again, the big one is finished from its partial
/// copy, and the result is what an uninterrupted copy makes.
#[test]
fn a_copy_stopped_mid_file_resumes_where_it_stopped() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    let (data, lib) = album(root);
    let copy = Op::Copy {
        src: vec![v(&root.join("album"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Skip,
    };
    let id = stop_halfway(&lib, copy);
    drop(lib);
    let dst = root.join("dst/album");
    let partial = staging(&dst).expect("the partial copy is kept");
    assert_eq!(std::fs::metadata(&partial).unwrap().len(), 6 * MIB as u64);
    assert!(!dst.join("big.bin").exists() && !dst.join("z0.txt").exists());
    // What the stopped run placed: identity and modified time, to check they stay.
    let placed: Vec<_> = (0..SMALL)
        .map(|i| {
            let item = crate::fsid::stat(&dst.join(format!("{i:03}.txt"))).unwrap();
            (item.fs_id, item.mtime)
        })
        .collect();
    let info = resume_job(data.path(), id, None);
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(
        info.log.contains("resumed at file 21 of 31"),
        "{}",
        info.log
    );
    assert!(info.log.contains("continued"), "{}", info.log);
    for (i, before) in placed.iter().enumerate() {
        let item = crate::fsid::stat(&dst.join(format!("{i:03}.txt"))).unwrap();
        assert_eq!(
            &(item.fs_id, item.mtime),
            before,
            "{i:03}.txt was written again"
        );
    }
    assert!(staging(&dst).is_none(), "no partial copy left");
    assert_eq!(tree(&dst), tree(&root.join("album")));
    // As an uninterrupted copy.
    std::fs::create_dir_all(root.join("dst2")).unwrap();
    let lib = Library::open(data.path(), "t").unwrap();
    let whole = Op::Copy {
        src: vec![v(&root.join("album"))],
        dst_dir: v(&root.join("dst2")),
        on_conflict: OnConflict::Skip,
    };
    assert_eq!(run(&lib, whole).status, JobStatus::Done);
    assert_eq!(tree(&root.join("dst2/album")), tree(&dst));
    let entry = &lib.op_log(2).unwrap()[1];
    assert_eq!((entry.kind.as_str(), entry.result.as_str()), ("copy", "ok"));
}

/// A partial copy that no longer matches its record (here cut short) is not continued:
/// that file starts over.
#[test]
fn a_partial_copy_that_changed_starts_over() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    let (data, lib) = album(root);
    let copy = Op::Copy {
        src: vec![v(&root.join("album"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Overwrite,
    };
    let id = stop_halfway(&lib, copy);
    drop(lib);
    let dst = root.join("dst/album");
    let partial = staging(&dst).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&partial)
        .unwrap()
        .set_len(MIB as u64)
        .unwrap();
    let info = resume_job(data.path(), id, None);
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(info.log.contains("restarted"), "{}", info.log);
    assert!(!partial.exists() && staging(&dst).is_none());
    assert_eq!(tree(&dst), tree(&root.join("album")));
}

/// A file the stopped run had placed and someone changed since is never overwritten: the
/// resumed job fails as a plan whose sources changed does.
#[test]
fn a_changed_target_refuses_the_resumed_copy() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    let (data, lib) = album(root);
    let copy = Op::Copy {
        src: vec![v(&root.join("album"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::Overwrite,
    };
    let id = stop_halfway(&lib, copy);
    drop(lib);
    let dst = root.join("dst/album");
    std::fs::write(dst.join("005.txt"), "edited meanwhile").unwrap();
    let info = resume_job(data.path(), id, None);
    assert_eq!(info.status, JobStatus::Failed, "{}", info.log);
    assert!(
        info.log.contains("changed since the preview"),
        "{}",
        info.log
    );
    assert_eq!(
        std::fs::read(dst.join("005.txt")).unwrap(),
        b"edited meanwhile"
    );
    assert!(!dst.join("big.bin").exists());
    assert!(
        staging(&dst).is_none(),
        "the ended job dropped its partial copy"
    );
}

/// A move into another location (copy, verify, delete) stopped mid-file keeps the sources
/// of every file not copied whole; resumed, it continues and removes them.
#[test]
fn a_resumed_move_deletes_only_sources_copied_whole() {
    use keel_vfs::Provider;
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    let (data, lib) = album(root);
    let mem = Arc::new(keel_vfs::memory::MemoryProvider::new());
    mem.mkdir(&VPath::parse("sftp://box/dst").unwrap()).unwrap();
    let router = lib.router();
    router.register_remote_provider("box".into(), mem.clone());
    let mv = Op::Move {
        src: vec![v(&root.join("album"))],
        dst_dir: VPath::parse("sftp://box/dst").unwrap(),
        on_conflict: OnConflict::Skip,
    };
    let source = tree(&root.join("album"));
    let id = stop_halfway(&lib, mv);
    drop(lib);
    let album = root.join("album");
    for i in 0..SMALL {
        assert!(!album.join(format!("{i:03}.txt")).exists(), "{i:03}: moved");
        assert!(mem.get(&format!("/dst/album/{i:03}.txt")).is_some());
    }
    assert!(album.join("big.bin").exists(), "its copy is incomplete");
    assert!(album.join("z0.txt").exists());
    let partial = mem
        .paths()
        .into_iter()
        .find(|p| p.contains(".keel-partial"))
        .expect("the partial copy is kept");
    assert_eq!(mem.get(&partial).unwrap().len(), 6 * MIB);
    let info = resume_job(data.path(), id, Some(router));
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(info.log.contains("continued"), "{}", info.log);
    assert!(!album.exists(), "every source moved");
    assert!(mem.paths().iter().all(|p| !p.contains(".keel-partial")));
    for (rel, data) in source {
        assert_eq!(mem.get(&format!("/dst/album/{rel}")), Some(data), "{rel}");
    }
}

/// Rename on conflict: the folder name a stopped copy picked is recorded before the folder
/// is made, so the resumed copy fills that folder instead of picking a third name.
#[test]
fn a_resumed_copy_keeps_the_name_it_picked() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    let (data, lib) = album(root);
    std::fs::create_dir_all(root.join("dst/album")).unwrap();
    std::fs::write(root.join("dst/album/old.txt"), "old").unwrap();
    let copy = Op::Copy {
        src: vec![v(&root.join("album"))],
        dst_dir: v(&root.join("dst")),
        on_conflict: OnConflict::RenameNew,
    };
    let id = stop_halfway(&lib, copy);
    drop(lib);
    assert!(staging(&root.join("dst/album (2)")).is_some());
    let info = resume_job(data.path(), id, None);
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    let mut names: Vec<_> = std::fs::read_dir(root.join("dst"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["album", "album (2)"]);
    assert_eq!(tree(&root.join("dst/album (2)")), tree(&root.join("album")));
    assert_eq!(tree(&root.join("dst/album")).len(), 1);
}

#[test]
fn zip_entries_are_changed_through_plans_with_one_rewrite_each() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path();
    write(&root.join("src/a.txt"), "alpha");
    write(&root.join("src/dir/b.txt"), "beta");
    write(&root.join("new.txt"), "new");
    let zip = root.join("x.zip");
    keel_vfs::add_to_zip(
        &zip,
        &[root.join("src")],
        "",
        &|_| {},
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    let (_data, lib, _src) = library_with(folder("f", root));
    let inside = |n: &str| VPath::join_archive(&v(&zip), n);
    let names = |dir: &str| -> Vec<String> {
        let p = inside(dir);
        let router = lib.router();
        let provider = router.provider_for(&p).unwrap();
        provider
            .list(&p)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect()
    };
    let size = std::fs::metadata(&zip).unwrap().len();
    let paths = vec![inside("src/dir"), inside("src/a.txt")];
    let plan = validate_preview_execute(
        &lib,
        Op::Delete {
            paths: paths.clone(),
        },
    )
    .unwrap();
    assert_eq!(
        plan.warnings[0],
        Warning::RewritesArchive {
            path: v(&zip),
            bytes: size,
        }
    );
    assert_eq!(
        plan.warnings
            .iter()
            .filter(|w| matches!(w, Warning::RewritesArchive { .. }))
            .count(),
        1,
        "once per archive"
    );
    assert_eq!(
        plan.changes
            .iter()
            .map(|c| (c.files, c.bytes))
            .collect::<Vec<_>>(),
        [(1, 4), (1, 5)]
    );
    let info = run(&lib, Op::Delete { paths });
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert!(names("src").is_empty(), "the folder stays, empty");
    // Pasted in, then renamed inside the archive.
    let info = run(
        &lib,
        Op::Copy {
            src: vec![v(&root.join("new.txt"))],
            dst_dir: inside("src"),
            on_conflict: OnConflict::Skip,
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    let info = run(
        &lib,
        Op::Rename {
            path: inside("src/new.txt"),
            new_name: "renamed.txt".into(),
        },
    );
    assert_eq!(info.status, JobStatus::Done, "{}", info.log);
    assert_eq!(names("src"), ["renamed.txt"]);
    // Moves out of an archive, and writes into other formats, are refused up front.
    let out = validate_preview_execute(
        &lib,
        Op::Move {
            src: vec![inside("src/renamed.txt")],
            dst_dir: v(root),
            on_conflict: OnConflict::Skip,
        },
    )
    .unwrap_err();
    assert!(format!("{out:#}").contains("cannot move out of an archive"));
    let seven = VPath::join_archive(&v(&root.join("x.7z")), "a.txt");
    let refused = validate_preview_execute(&lib, Op::Delete { paths: vec![seven] }).unwrap_err();
    assert!(
        format!("{refused:#}").contains("7z archives are read-only"),
        "{refused:#}"
    );
}
