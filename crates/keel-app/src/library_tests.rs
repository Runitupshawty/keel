use super::*;
use crate::state::AppState;
use keel_api::types::Copies;
use keel_core::{Change, OnConflict, Redundancy};
use std::path::PathBuf;

/// The in-process plan of a preview dialog.
fn local(p: &Planned) -> &Plan {
    match p {
        Planned::Local(p) => p,
        Planned::Daemon(p) => panic!("a daemon's plan: {p:?}"),
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("keel-lib-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A library under `<tmp>/data` with one indexed (and, with `hash`, hashed) source `Docs`:
/// `a.txt` and `sub/b.txt` share their content, `c.txt` is unique.
fn fixture(name: &str, hash: bool) -> (PathBuf, Arc<Library>, SourceId) {
    let tmp = temp(name);
    let src = tmp.join("docs");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), "same").unwrap();
    std::fs::write(src.join("sub").join("b.txt"), "same").unwrap();
    std::fs::write(src.join("c.txt"), "other").unwrap();
    let lib = Library::open(&tmp.join("data"), "test").unwrap();
    // Deterministic stores: no hashing writes behind a test's back unless asked for.
    lib.set_hash_after_walk(hash);
    let id = lib
        .add_source(SourceDef {
            label: "Docs".into(),
            root: VPath::local(&src),
            kind: SourceKind::Folder,
            include_hidden: false,
            ignore: Vec::new(),
            poll_secs: None,
            hash_shares: false,
        })
        .unwrap();
    let job = lib.index(&id).unwrap();
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    if hash {
        let job = lib.hash().unwrap();
        assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    }
    (tmp, Arc::new(lib), id)
}

fn state_with(lib: &Arc<Library>, tmp: &std::path::Path) -> AppState {
    let mut s = AppState::new(
        egui::Context::default(),
        Arc::new(Router::new()),
        VPath::local(tmp),
    );
    s.library.set_open(lib.clone());
    s
}

fn pump_until(s: &mut AppState, what: &str, done: impl Fn(&AppState) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(s) {
        assert!(Instant::now() < end, "timed out: {what}");
        if let Ok(m) = s.rx.recv_timeout(Duration::from_millis(30)) {
            s.apply(m);
        }
        s.drain();
    }
}

fn names(s: &AppState) -> Vec<String> {
    s.tab(0).entries().iter().map(|e| e.name.clone()).collect()
}

fn summary(label: &str, status: SourceStatus) -> SourceSummary {
    SourceSummary {
        id: SourceId(label.to_lowercase()),
        label: label.into(),
        root: VPath::local(std::env::temp_dir().join(label)),
        kind: SourceKind::Folder,
        status,
        generation: 1,
    }
}

/// A pane's folder (`Query::within`) keeps the library's hits under it.
#[test]
fn library_search_keeps_to_a_pane_folder() {
    let (tmp, lib, _) = fixture("within", false);
    let search = |within: Option<PathBuf>| {
        let hits = LibSearch(LibraryBackend::InProcess(lib.clone()))
            .query(&Query {
                text: "ext:txt".into(),
                within,
                ..Query::default()
            })
            .unwrap();
        let mut names: Vec<String> = hits.iter().map(|h| h.path.name().to_owned()).collect();
        names.sort();
        names
    };
    assert_eq!(search(None), ["a.txt", "b.txt", "c.txt"]);
    assert_eq!(search(Some(tmp.join("docs").join("sub"))), ["b.txt"]);
    assert!(
        search(Some(tmp.join("doc"))).is_empty(),
        "whole folder names"
    );
    // Windows paths ignore case.
    #[cfg(windows)]
    assert_eq!(search(Some(tmp.join("DOCS").join("Sub"))), ["b.txt"]);
}

#[test]
fn sidebar_rows_follow_source_status_and_stats() {
    let rows = source_rows(&[
        summary("A", SourceStatus::Online { indexed_at: None }),
        summary(
            "B",
            SourceStatus::Indexing {
                done: 1_200,
                total: 5_000,
            },
        ),
        summary(
            "C",
            SourceStatus::Offline {
                last_seen: None,
                reason: OfflineReason::Unreachable,
            },
        ),
        summary("D", SourceStatus::Error("denied".into())),
        summary(
            "E",
            SourceStatus::Offline {
                last_seen: None,
                reason: OfflineReason::RootMismatch,
            },
        ),
    ]);
    let adopt: Vec<bool> = rows.iter().map(|r| r.adopt).collect();
    assert_eq!(adopt, [false, false, false, false, true]);
    assert!(
        rows[4].detail.contains("different folder"),
        "{}",
        rows[4].detail
    );
    let rows = &rows[..4];
    let got: Vec<(Dot, &str)> = rows.iter().map(|r| (r.dot, r.detail.as_str())).collect();
    assert_eq!(
        got,
        [
            (Dot::Online, "not indexed yet"),
            (Dot::Indexing, "indexing 1,200 / 5,000"),
            (Dot::Offline, "offline (last seen never)"),
            (Dot::Error, "denied"),
        ]
    );
    // From a real library: stats and the source's row.
    let (tmp, lib, id) = fixture("sidebar", false);
    let stats = lib.stats();
    assert_eq!(
        (stats.sources, stats.files, stats.offline_sources),
        (1, 3, 0)
    );
    let s = state_with(&lib, &tmp);
    let rows = source_rows(&s.library.sources);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].id.clone(), rows[0].label.as_str()), (id, "Docs"));
    assert_eq!(rows[0].dot, Dot::Online);
    assert!(rows[0].detail.starts_with("indexed "), "{}", rows[0].detail);
}

#[test]
fn library_tab_lists_from_the_index_and_works_offline() {
    let (tmp, lib, id) = fixture("tab", false);
    let mut s = state_with(&lib, &tmp);
    let root = vlib::path(&id.0, "");
    s.run(0, Action::Navigate(root.clone()));
    pump_until(&mut s, "library root listed", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&root)
    });
    assert_eq!(names(&s), ["sub", "a.txt", "c.txt"], "folders first");
    assert_eq!(s.tab(0).title(), "Docs");
    assert_eq!(s.tab(0).entries()[1].ext, "txt");

    // Into `sub` and back up, inside the library tree.
    s.tab_mut(0).click("sub", false, false);
    s.run(0, Action::Enter);
    let sub = vlib::path(&id.0, "sub");
    pump_until(&mut s, "sub listed", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&sub)
    });
    assert_eq!(names(&s), ["b.txt"]);
    s.run(0, Action::Up);
    pump_until(&mut s, "back at the root", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&root)
    });

    // Offline: still listed (last generation); reading says why it cannot.
    *lib.source(&id).unwrap().status.write() = SourceStatus::Offline {
        last_seen: Some(0),
        reason: OfflineReason::Unreachable,
    };
    s.run(0, Action::Refresh);
    let before = s.tab(0).listed_req;
    pump_until(&mut s, "relisted offline", |s| s.tab(0).listed_req > before);
    assert_eq!(names(&s).len(), 3);
    assert!(s.tab(0).error.is_none());
    let a = vlib::path(&id.0, "a.txt");
    let err = s
        .router
        .provider_for(&a)
        .unwrap()
        .local_copy(&a)
        .unwrap_err();
    assert!(format!("{err:#}").contains("offline (last seen"), "{err:#}");
}

#[test]
fn a_freeze_is_made_browsed_read_only_and_deleted() {
    let (tmp, lib, id) = fixture("freeze", false);
    let mut s = state_with(&lib, &tmp);
    s.library_cmd(0, LibCmd::LoadFreezes(id.clone()));
    assert_eq!(s.library.freezes.get(&id).map(Vec::len), Some(0));
    s.library_cmd(0, LibCmd::Freeze(id.clone()));
    pump_until(&mut s, "frozen", |s| {
        s.library.freezes.get(&id).is_some_and(|l| l.len() == 1)
    });
    let freeze = s.library.freezes[&id][0].clone();
    assert_eq!(freeze.files, 3);

    // The source changes; the freeze still lists the old state.
    std::fs::remove_file(tmp.join("docs").join("c.txt")).unwrap();
    let job = lib.index(&id).unwrap();
    assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    let root = vlib::path(&vlib::frozen(&id.0, freeze.id), "");
    s.run(0, Action::Navigate(root.clone()));
    pump_until(&mut s, "freeze listed", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&root)
    });
    assert_eq!(names(&s), ["sub", "a.txt", "c.txt"]);
    assert_eq!(s.tab(0).title(), format!("Docs (freeze {})", freeze.id));
    let c = vlib::path(&vlib::frozen(&id.0, freeze.id), "c.txt");
    let err = (s.router.provider_for(&c).unwrap())
        .local_copy(&c)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("a freeze keeps the index"),
        "{err:#}"
    );

    s.library_cmd(0, LibCmd::DeleteFreeze(id.clone(), freeze.id));
    assert!(s.dialog.is_some(), "asks first");
    s.dialog = None;
    s.library_cmd(0, LibCmd::DeleteFreezeConfirmed(id.clone(), freeze.id));
    pump_until(&mut s, "deleted", |s| s.library.freezes[&id].is_empty());
    assert!(lib.freezes(&id).unwrap().is_empty());
}

#[test]
fn tags_and_favorites_round_trip_through_the_ui_model() {
    let (tmp, lib, id) = fixture("tags", false);
    let tag = lib.create_tag("work", Some("#e5484d"), None).unwrap();
    let mut s = state_with(&lib, &tmp);
    let root = vlib::path(&id.0, "");
    s.run(0, Action::Navigate(root.clone()));
    pump_until(&mut s, "listed", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&root)
    });
    s.tab_mut(0).click("a.txt", false, false);
    let real = VPath::local(tmp.join("docs").join("a.txt"));
    let has = |s: &AppState, t: TagId| s.library.tagged.get(&real).is_some_and(|v| v.contains(&t));
    let settle = |s: &mut AppState, what: &str, want: bool, t: TagId| {
        let end = Instant::now() + Duration::from_secs(20);
        while has(s, t) != want {
            assert!(Instant::now() < end, "timed out: {what}");
            s.library.refresh_meta();
            pump_until(s, "meta", |_| true);
            std::thread::sleep(Duration::from_millis(50));
            s.drain();
        }
    };

    s.run(0, Action::Library(LibCmd::SetTag { tag, on: true }));
    settle(&mut s, "tagged", true, tag);
    assert_eq!(
        s.library
            .tags
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["work"]
    );
    s.run(0, Action::Library(LibCmd::SetTag { tag, on: false }));
    settle(&mut s, "untagged", false, tag);

    // Ctrl+D toggles the favorite star; Favorites lists it.
    s.run(0, Action::Library(LibCmd::ToggleFavorite));
    settle(&mut s, "favorite", true, FAVORITES);
    let favs = LibSearch(LibraryBackend::InProcess(lib.clone()))
        .query(&Query {
            text: FAVORITES_QUERY.into(),
            max: 10,
            ..Query::default()
        })
        .unwrap();
    assert_eq!(
        favs.iter().map(|h| h.path.clone()).collect::<Vec<_>>(),
        std::slice::from_ref(&real)
    );
    s.run(0, Action::Library(LibCmd::ToggleFavorite));
    settle(&mut s, "not favorite", false, FAVORITES);
}

#[test]
fn preview_dialog_lists_changes_and_warnings() {
    let srcs = [summary("NAS", SourceStatus::Online { indexed_at: None })];
    let in_nas = srcs[0].root.join("x.bin");
    let texts: Vec<String> = [
        Warning::LastCopy {
            path: in_nas.clone(),
            files: 1,
        },
        Warning::LastCopy {
            path: in_nas.clone(),
            files: 3,
        },
        Warning::OfflineSource {
            source: SourceId("nas".into()),
            label: "NAS".into(),
        },
        Warning::Permanent {
            path: in_nas.clone(),
        },
        Warning::Exists {
            path: in_nas.clone(),
            on_conflict: OnConflict::Skip,
        },
        Warning::ContentUnverified {
            path: in_nas.clone(),
            files: 2,
        },
    ]
    .iter()
    .map(|w| warning_text(w, &srcs))
    .collect();
    assert_eq!(texts[0], "1 file is the last copy of its content (x.bin)");
    assert_eq!(
        texts[1],
        "3 files are the last copies of their content (x.bin)"
    );
    assert!(texts[2].starts_with("Source offline: NAS"));
    assert_eq!(texts[3], "Permanent delete on NAS: there is no trash there");
    assert_eq!(texts[4], "x.bin already exists there: skipped");
    assert!(texts[5].starts_with("2 files are not hashed yet"));

    // Del in a library tab plans through validate/preview (a worker) and shows it.
    let (tmp, lib, id) = fixture("plan", true);
    let mut s = state_with(&lib, &tmp);
    let root = vlib::path(&id.0, "");
    s.run(0, Action::Navigate(root.clone()));
    pump_until(&mut s, "listed", |s| {
        s.tab(0).listed_dir.as_ref() == Some(&root)
    });
    s.tab_mut(0).click("c.txt", false, false);
    s.run(0, Action::Delete);
    assert!(s.dialog.is_none(), "no trash confirm: the plan dialog asks");
    pump_until(&mut s, "planned", |s| s.library.plan.is_some());
    let plan = local(&s.library.plan.as_ref().unwrap().plan);
    let c = VPath::local(tmp.join("docs").join("c.txt"));
    assert_eq!(
        plan.op,
        Op::Delete {
            paths: vec![c.clone()]
        }
    );
    assert!(matches!(
        plan.changes[..],
        [Change {
            files: 1,
            bytes: 5,
            ..
        }]
    ));
    assert_eq!(plan_summary(plan), "Delete 1 file (5 B)");
    let lines: Vec<String> = plan
        .warnings
        .iter()
        .map(|w| warning_text(w, &s.library.sources))
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l == "1 file is the last copy of its content (c.txt)"),
        "{lines:?}"
    );
    // The dialog draws; Cancel (Esc) closes it without touching the file.
    let ctx = s.ctx.clone();
    let _ = ctx.run(Default::default(), |ctx| {
        crate::library_ui::windows(ctx, &mut s, &mut Vec::new());
    });
    assert!(s.library.plan.is_some());
    let esc = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc, |ctx| {
        crate::library_ui::windows(ctx, &mut s, &mut Vec::new());
    });
    assert!(s.library.plan.is_none());
    assert!(tmp.join("docs").join("c.txt").exists());
}

/// A held Enter never confirms a library preview: not the press on the frame it opens,
/// not key repeats; a fresh press after that does.
#[test]
fn a_held_enter_does_not_confirm_a_preview() {
    use egui_kittest::Harness;
    let (tmp, lib, _id) = fixture("held-enter", false);
    let c = VPath::local(tmp.join("docs").join("c.txt"));
    let plan = keel_core::validate_preview_execute(&lib, Op::Delete { paths: vec![c] }).unwrap();
    let s = state_with(&lib, &tmp);
    let mut h = Harness::new_state(
        |ctx, (s, out): &mut (AppState, Vec<Action>)| crate::library_ui::windows(ctx, s, out),
        (s, Vec::new()),
    );
    h.state_mut().0.library.plan = Some(PlanDialog {
        plan: Planned::Local(plan),
        changed: false,
        running: false,
        armed: false,
    });
    let key = |pressed, repeat| egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed,
        repeat,
        modifiers: Default::default(),
    };
    let enter = |repeat| key(true, repeat);
    let confirmed = |h: &Harness<(AppState, Vec<Action>)>| {
        h.state().1.contains(&Action::Library(LibCmd::Execute))
    };
    // The press that opened it (still down), then its repeats.
    h.input_mut().events.push(enter(false));
    h.step();
    assert!(!confirmed(&h), "Enter on the frame the preview opened");
    for _ in 0..3 {
        h.input_mut().events.push(enter(true));
        h.step();
    }
    assert!(!confirmed(&h), "a key repeat confirmed the preview");
    assert!(h.state().0.library.plan.is_some());
    // Let go, then a fresh press.
    h.input_mut().events.push(key(false, false));
    h.step();
    h.input_mut().events.push(enter(false));
    h.step();
    assert!(confirmed(&h), "a fresh Enter confirms");
    assert!(tmp.join("docs").join("c.txt").exists(), "nothing ran here");
}

#[test]
fn search_tab_switches_between_platform_and_library_backends() {
    struct Fixed;
    impl Searcher for Fixed {
        fn query(&self, _: &Query) -> anyhow::Result<Vec<Hit>> {
            Ok(vec![Hit {
                path: VPath::local(std::env::temp_dir().join("platform.txt")),
                is_dir: false,
                size: 1,
                modified: None,
                snippet: None,
            }])
        }
        fn available(&self) -> bool {
            true
        }
    }
    let (tmp, lib, _) = fixture("search", false);
    let mut s = state_with(&lib, &tmp);
    s.searcher = Some(Arc::new(Fixed));
    s.run(0, Action::Search);
    let run = |s: &mut AppState, library: bool| {
        let tab = s.tab_mut(0);
        tab.library_search = library;
        if let TabKind::Search { query, due, .. } = &mut tab.kind {
            *query = "c".into();
            *due = Some(Instant::now());
        }
        s.tick();
        pump_until(s, "searched", |s| !s.tab(0).loading);
        s.tab(0)
            .entries()
            .iter()
            .map(|e| e.path.name().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(run(&mut s, false), ["platform.txt"]);
    assert_eq!(run(&mut s, true), ["c.txt"], "library index");
    assert_eq!(s.tab(0).title(), "Library: c");
    // Ctrl+Enter on a library hit opens its library folder with it selected.
    let hit = s.tab(0).entries()[0].name.clone();
    s.tab_mut(0).click(&hit, false, false);
    s.run(0, Action::OpenLocation);
    let q = s.active;
    assert_eq!(s.tab(q).dir.scheme, vlib::SCHEME);
    assert_eq!(s.tab(q).cursor.as_deref(), Some("c.txt"));
}

#[test]
fn duplicate_finder_groups_copies_and_keeps_one() {
    let (tmp, lib, _) = fixture("dups", true);
    let groups = load_dups(&lib, 1).unwrap();
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!((g.size, g.records.len()), (4, 2));
    assert_eq!(reclaimable(&groups), 4);
    let mut paths: Vec<String> = g.records.iter().map(|r| r.path.name().to_owned()).collect();
    paths.sort();
    assert_eq!(paths, ["a.txt", "b.txt"]);
    assert!(g.records.iter().all(|r| r.source == "Docs" && !r.offline));
    assert_eq!(
        keep_one(g, 0),
        Op::Delete {
            paths: vec![g.records[1].path.clone()]
        }
    );

    // Through the UI model: the finder loads, Keep this one previews the delete.
    let mut s = state_with(&lib, &tmp);
    s.run(0, Action::Library(LibCmd::Duplicates));
    pump_until(&mut s, "groups", |s| {
        s.library.dups.as_ref().is_some_and(|d| d.groups.is_some())
    });
    assert_eq!(s.library.dup_summary, Some((1, 4)));
    s.run(0, Action::Library(LibCmd::KeepOne { group: 0, keep: 1 }));
    pump_until(&mut s, "keep-one plan", |s| s.library.plan.is_some());
    let plan = local(&s.library.plan.as_ref().unwrap().plan);
    assert_eq!(
        plan.op,
        Op::Delete {
            paths: vec![g.records[0].path.clone()]
        }
    );
    // The other copy remains: no last-copy warning.
    assert!(!plan
        .warnings
        .iter()
        .any(|w| matches!(w, Warning::LastCopy { .. })));
}

#[test]
fn paths_map_between_library_and_real() {
    let srcs = [summary("Pics", SourceStatus::Online { indexed_at: None })];
    let root = srcs[0].root.clone();
    let deep = root.join("2026").join("x.jpg");
    assert_eq!(
        locate(&srcs, &deep),
        Some((SourceId("pics".into()), "2026/x.jpg".into()))
    );
    assert_eq!(
        real_of(&srcs, &vlib::path("pics", "2026/x.jpg")),
        Some(deep)
    );
    assert_eq!(real_of(&srcs, &vlib::path("pics", "")), Some(root.clone()));
    let sibling = VPath::local(format!("{}2", root.display()));
    assert_eq!(locate(&srcs, &sibling), None, "whole components only");
    assert_eq!(count(1_234_567), "1,234,567");
    // QA walkthrough 2026-10-10: the Overview said "1 sources" and "1 groups".
    let (source, sources) = ("library_text.source_one", "library_text.sources");
    let (group, groups) = ("library_text.group_one", "library_text.groups");
    assert_eq!(counted(1, source, sources), "1 source");
    assert_eq!(counted(0, group, groups), "0 groups");
    assert_eq!(counted(1_234, group, groups), "1,234 groups");
    assert_eq!(label_for(r"D:\Photos\"), "Photos");
}

#[test]
fn first_run_offers_documents_as_a_source() {
    let (tmp, lib, _) = fixture("firstrun", false);
    let mut s = AppState::new(
        egui::Context::default(),
        Arc::new(Router::new()),
        VPath::local(&tmp),
    );
    s.library.opening = true;
    s.library_msg(LibMsg::Opened {
        result: Ok(Opened {
            events: Some(lib.jobs().subscribe()),
            backend: LibraryBackend::InProcess(lib),
            jobs: Vec::new(),
            spawned: false,
            note: None,
        }),
        first_run: true,
    });
    assert!(s.library.is_open());
    let offer = s
        .toasts
        .list
        .iter()
        .find(|t| t.action.is_some())
        .expect("offer toast");
    assert_eq!(
        offer.action.as_ref().unwrap().1,
        Action::Library(LibCmd::AddDocuments)
    );
}

/// Manual end-to-end check (GPU): `KEEL_LIVE_ROOT=C:\KeelDemo KEEL_LIVE_DATA=<data dir>
/// KEEL_SHOT_DIR=<dir> cargo test -p keel-app -- --ignored library_live --nocapture`. Adds the
/// folder as a source through the UI model, waits for indexing and hashing, tags a file and
/// renders the Overview, the library tab, the tag picker and the duplicate finder to
/// `library-*.png`. Prints the source id (for a session that reopens these tabs).
#[test]
#[ignore]
fn library_live() {
    use crate::app::{App, Boot};
    use egui_kittest::Harness;
    let (Some(root), Some(data), Some(shots)) = (
        std::env::var_os("KEEL_LIVE_ROOT").map(PathBuf::from),
        std::env::var_os("KEEL_LIVE_DATA").map(PathBuf::from),
        std::env::var_os("KEEL_SHOT_DIR").map(PathBuf::from),
    ) else {
        return;
    };
    let lib = Arc::new(Library::open(&data, "main").unwrap());
    let mut h = Harness::builder()
        .with_size(egui::vec2(1400.0, 860.0))
        .wgpu()
        .build_eframe(|cc| App::new(cc, Boot::at(VPath::local(&root))));
    lib.set_router(h.state().state.router.clone());
    h.state_mut().state.library.set_open(lib.clone());
    let wait = |h: &mut Harness<App>, what: &str, done: &dyn Fn(&AppState) -> bool| {
        let end = Instant::now() + Duration::from_secs(60);
        while !done(&h.state().state) {
            assert!(Instant::now() < end, "timed out: {what}");
            h.step();
            std::thread::sleep(Duration::from_millis(30));
        }
        h.run_steps(3);
    };
    let shot = |h: &mut Harness<App>, name: &str| {
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(shots.join(format!("library-{name}.png")))
            .unwrap();
    };
    let run = |h: &mut Harness<App>, a: Action| h.state_mut().state.run(0, a);
    run(
        &mut h,
        Action::Library(LibCmd::Register(SourceDef {
            label: "KeelDemo".into(),
            root: VPath::local(&root),
            kind: SourceKind::Folder,
            include_hidden: false,
            ignore: Vec::new(),
            poll_secs: None,
            hash_shares: false,
        })),
    );
    wait(&mut h, "source added", &|s| !s.library.sources.is_empty());
    let id = h.state().state.library.sources[0].id.clone();
    println!("source id: {}", id.0);
    // Indexing, then hashing (started when the index job ends).
    wait(&mut h, "indexed and hashed", &|s| {
        s.library.jobs.values().any(|j| j.kind == "hash")
            && !s.library.jobs.values().any(|j| j.active())
            && s.library.stats.files > 0
    });
    run(&mut h, Action::Library(LibCmd::Overview));
    wait(&mut h, "overview numbers", &|s| {
        s.library.dup_summary.is_some_and(|(n, _)| n > 0) && s.library.stats.unique_content > 0
    });
    shot(&mut h, "overview");

    // The library tab, with a tagged file.
    run(&mut h, Action::Library(LibCmd::OpenSource(id.clone())));
    let dir = vlib::path(&id.0, "");
    wait(&mut h, "library tab", &|s| {
        s.tab(0).listed_dir.as_ref() == Some(&dir)
    });
    h.state_mut()
        .state
        .tab_mut(0)
        .click("todo.txt", false, false);
    run(&mut h, Action::Library(LibCmd::TagPicker));
    run(
        &mut h,
        Action::Library(LibCmd::CreateTag {
            name: "work".into(),
            color: "#e5484d".into(),
        }),
    );
    run(&mut h, Action::Library(LibCmd::ToggleFavorite));
    let todo = VPath::local(root.join("todo.txt"));
    wait(&mut h, "tagged", &|s| {
        s.library.tagged.get(&todo).is_some_and(|t| t.len() == 2)
    });
    shot(&mut h, "tag-picker");
    h.state_mut().state.library.picker = None;
    shot(&mut h, "tab");

    run(&mut h, Action::Library(LibCmd::Duplicates));
    wait(&mut h, "duplicate groups", &|s| {
        s.library.dups.as_ref().is_some_and(|d| d.groups.is_some())
    });
    shot(&mut h, "duplicates");
    h.state_mut().state.library.close_now();
}

// --- Task 33 ---

fn volume(id: &str, state: VolumeState, backup: bool, capacity: Option<(u64, u64)>) -> Volume {
    Volume {
        id: id.into(),
        label: id.to_uppercase(),
        kind: VolumeKind::Removable,
        failure_domain: format!("disk:{id}"),
        domain_set: id == "b",
        state,
        last_seen: if capacity.is_some() { 1_700_000_000 } else { 0 },
        backup,
        capacity,
    }
}

#[test]
fn per_source_table_model() {
    let stats = |label: &str, files, hashed, last_walk, offline| keel_core::SourceStats {
        id: SourceId(label.to_lowercase()),
        label: label.into(),
        files,
        folders: 1_200,
        bytes: 3_000_000,
        hashed_files: hashed,
        last_walk,
        offline,
        contents: true,
        text: Default::default(),
    };
    let rows = source_count_rows(&[
        stats("Photos", 12_345, 9_876, Some(1_700_000_000), false),
        stats("Empty", 0, 0, None, true),
    ]);
    let r = &rows[0];
    assert_eq!(
        (
            r.label.as_str(),
            r.files.as_str(),
            r.folders.as_str(),
            r.size.as_str(),
            r.hashed.as_str(),
            r.offline
        ),
        ("Photos", "12,345", "1,200", "3 MB", "80 %", false)
    );
    assert_eq!(r.last_walk, when(Some(1_700_000_000)));
    assert_eq!(
        (
            rows[1].hashed.as_str(),
            rows[1].last_walk.as_str(),
            rows[1].offline
        ),
        ("—", "never", true)
    );
}

#[test]
fn volume_table_and_protection_card_models() {
    let rows = volume_rows(&[
        volume("a", VolumeState::Online, true, Some((1_000_000, 4_000_000))),
        volume("b", VolumeState::Lost, false, None),
    ]);
    assert_eq!(
        (rows[0].label.as_str(), rows[0].kind, rows[0].backup),
        ("A", "Removable", true)
    );
    assert_eq!(rows[0].usage, "1 MB / 4 MB");
    assert_eq!(
        (rows[0].domain.as_str(), rows[0].domain_set),
        ("disk:a", false)
    );
    assert!(rows[1].domain_set);
    assert_ne!(rows[0].last_seen, "never");
    assert_eq!(
        (rows[1].usage.as_str(), rows[1].last_seen.as_str()),
        ("", "never")
    );
    assert_eq!(state_text(rows[1].state), "lost");

    let mut p = ProtectionSummary {
        single_copy: 1,
        single_domain: 1_200,
        unbacked: 3,
        drifted: 0,
        unchecked: 0,
        offline_volumes: 2,
        capacity: Vec::new(),
    };
    let lines = protection_lines(&p);
    let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "1 file with one copy only",
            "1,200 files with every copy on one disk",
            "3 files not backed up",
            "0 files changed since last check",
            "2 volumes offline",
        ]
    );
    let warns: Vec<bool> = lines.iter().map(|l| l.warn).collect();
    assert_eq!(warns, [true, true, false, false, true]);
    // Every number says how it was computed.
    assert!(lines.iter().all(|l| l.how.len() > 40));
    // Nothing hashed yet: the unknown is said first, and the counts say they are partial.
    p.single_copy = 0;
    p.unchecked = 5;
    let lines = protection_lines(&p);
    assert_eq!(
        (lines[0].text.as_str(), lines[0].warn),
        ("5 files not checked yet", true)
    );
    assert_eq!(
        lines[1].text,
        "0 files with one copy only (of those checked)"
    );
}

#[test]
fn copies_badge_model() {
    let copy = |label: &str, state: VolumeState, backup: bool| keel_core::CopyAt {
        record: RecordRef {
            source: SourceId("s".into()),
            id: 1,
        },
        path: VPath::local(std::env::temp_dir().join(label).join("x.jpg")),
        source_label: label.into(),
        volume: volume(label, state, backup, None),
        claimed: label == "f",
    };
    let b = badge_of(&Copies::from(Redundancy {
        copies: 2,
        failure_domains: 1,
        backed_up: false,
        offline_copies: 0,
        locations: vec![
            copy("c", VolumeState::Online, false),
            copy("d", VolumeState::Online, false),
        ],
    }));
    assert_eq!(b.text, "2× · 1");
    assert!(b.risk, "one domain");
    assert!(
        b.hover
            .starts_with("2 copies in 1 failure domain; not backed up"),
        "{}",
        b.hover
    );
    assert!(b.hover.contains("x.jpg on C (disk:c)"), "{}", b.hover);
    let three = || {
        badge_of(&Copies::from(Redundancy {
            copies: 3,
            failure_domains: 2,
            backed_up: true,
            offline_copies: 1,
            locations: vec![
                copy("e", VolumeState::Archived, true),
                copy("f", VolumeState::Online, false),
            ],
        }))
    };
    crate::i18n::set("es");
    let es = three().hover;
    crate::i18n::set("en");
    assert!(
        es.starts_with("3 copias en 2 dominios de fallo (1 sin conexión); con copia de seguridad"),
        "{es}"
    );
    assert!(
        es.contains("x.jpg en E (disk:e) [archivado] [copia de seguridad]"),
        "{es}"
    );
    assert!(
        es.contains("[reclamado por el dispositivo, no cuenta]"),
        "{es}"
    );
    assert!(
        es.ends_with("Los archivos aún sin hash muestran 1."),
        "{es}"
    );
    let b = three();
    assert_eq!(b.text, "3× · 2");
    assert!(!b.risk);
    assert!(b
        .hover
        .starts_with("3 copies in 2 failure domains (1 offline); backed up"));
    assert!(b.hover.contains("[archived] [backup]"), "{}", b.hover);
    assert!(
        b.hover.contains("[claimed by the device, not counted]"),
        "{}",
        b.hover
    );
    // The preview dialog's failure-domain warning.
    let text = warning_text(
        &Warning::SingleDomain {
            path: VPath::local(std::env::temp_dir().join("x.jpg")),
            files: 2,
        },
        &[],
    );
    assert!(
        text.starts_with("2 files are the only copy outside one failure domain"),
        "{text}"
    );
}

#[test]
fn overview_reads_protection_and_volumes_and_badges_load_off_the_ui_thread() {
    let (tmp, lib, _) = fixture("protection", true);
    let mut s = state_with(&lib, &tmp);
    s.library.refresh_stats();
    pump_until(&mut s, "protection", |s| s.library.protection.is_some());
    let p = s.library.protection.clone().unwrap();
    // a.txt and sub/b.txt share content on one disk; c.txt is alone.
    assert_eq!((p.single_copy, p.single_domain, p.unbacked), (1, 1, 2));
    assert_eq!(s.library.volumes.len(), 1);
    let vol = s.library.volumes[0].id.clone();

    // Badges: none at first (the folder is asked for), then from a worker.
    let a = VPath::local(tmp.join("docs").join("a.txt"));
    assert!(s.library.badge(&a).is_none());
    s.library.ask_badges();
    pump_until(&mut s, "badges", |s| s.library.badges.contains_key(&a));
    let b = s.library.badges[&a].clone();
    assert_eq!((b.text.as_str(), b.risk), ("2× · 1", true));
    assert_eq!(
        s.library.badges[&VPath::local(tmp.join("docs").join("c.txt"))].text,
        "1× · 1"
    );

    // State and backup edits go through workers and come back on the next read.
    s.library_cmd(
        0,
        LibCmd::SetVolumeState {
            volume: vol.clone(),
            state: VolumeState::Archived,
        },
    );
    s.library_cmd(
        0,
        LibCmd::SetBackup {
            volume: vol.clone(),
            on: true,
        },
    );
    s.library_cmd(
        0,
        LibCmd::SetDomain {
            volume: vol,
            domain: "disk:shelf".into(),
        },
    );
    assert!(s.library.badges.is_empty(), "badges are read again");
    let end = Instant::now() + Duration::from_secs(20);
    while !s.library.volumes.first().is_some_and(|v| {
        v.state == VolumeState::Archived && v.backup && v.failure_domain == "disk:shelf"
    }) {
        assert!(Instant::now() < end, "timed out: volume edits");
        s.library.refresh_stats();
        std::thread::sleep(Duration::from_millis(50));
        while let Ok(m) = s.rx.try_recv() {
            s.apply(m);
        }
        s.drain();
    }
}

#[test]
fn a_recount_after_watcher_changes_reads_protection_and_badges_again() {
    let (tmp, lib, id) = fixture("recount", true);
    let mut s = state_with(&lib, &tmp);
    s.library.follow_recounts();
    s.library.refresh_stats();
    pump_until(&mut s, "protection", |s| s.library.protection.is_some());
    let a = VPath::local(tmp.join("docs").join("a.txt"));
    assert!(s.library.badge(&a).is_none(), "its folder is asked for");
    s.library.ask_badges();
    pump_until(&mut s, "badges", |s| s.library.badges.contains_key(&a));
    assert_eq!(s.library.protection.as_ref().unwrap().single_copy, 1);
    // What a watcher does when sub/b.txt is deleted outside Keel.
    let b = tmp.join("docs").join("sub").join("b.txt");
    std::fs::remove_file(&b).unwrap();
    let revision = lib.protection_revision();
    let src = lib.source(&id).unwrap();
    Indexer::apply_change(&src, keel_core::ChangeEvent::Removed(VPath::local(&b))).unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    while lib.protection_revision() == revision {
        assert!(Instant::now() < end, "timed out: recount");
        std::thread::sleep(Duration::from_millis(50));
    }
    s.library.follow_recounts();
    assert!(s.library.badges.is_empty(), "badges are read again");
    s.library.refresh_stats();
    pump_until(&mut s, "recounted card", |s| {
        s.library
            .protection
            .as_ref()
            .is_some_and(|p| p.single_copy == 2)
    });
}

/// Manual end-to-end check (GPU), like `library_live`: `KEEL_LIVE_ROOT=C:\KeelDemo
/// KEEL_LIVE_DATA=<data dir> KEEL_SHOT_DIR=<dir> KEEL_CONFIG_DIR=<config dir> cargo test -p
/// keel-app -- --ignored protection_live --nocapture`. Adds the folder as a source, waits for
/// indexing and hashing, renders the Overview (protection card, volume table) to
/// `protection-harness.png`, and leaves a session that opens the Overview for a release run.
#[test]
#[ignore]
fn protection_live() {
    use crate::app::{App, Boot};
    use egui_kittest::Harness;
    let (Some(root), Some(data), Some(shots)) = (
        std::env::var_os("KEEL_LIVE_ROOT").map(PathBuf::from),
        std::env::var_os("KEEL_LIVE_DATA").map(PathBuf::from),
        std::env::var_os("KEEL_SHOT_DIR").map(PathBuf::from),
    ) else {
        return;
    };
    let lib = Arc::new(Library::open(&data, "main").unwrap());
    let mut h = Harness::builder()
        .with_size(egui::vec2(1400.0, 900.0))
        .wgpu()
        .build_eframe(|cc| App::new(cc, Boot::at(VPath::local(&root))));
    lib.set_router(h.state().state.router.clone());
    h.state_mut().state.library.set_open(lib.clone());
    let wait = |h: &mut Harness<App>, what: &str, done: &dyn Fn(&AppState) -> bool| {
        let end = Instant::now() + Duration::from_secs(60);
        while !done(&h.state().state) {
            assert!(Instant::now() < end, "timed out: {what}");
            h.step();
            std::thread::sleep(Duration::from_millis(30));
        }
        h.run_steps(3);
    };
    let run = |h: &mut Harness<App>, a: Action| h.state_mut().state.run(0, a);
    run(
        &mut h,
        Action::Library(LibCmd::Register(SourceDef {
            label: "KeelDemo".into(),
            root: VPath::local(&root),
            kind: SourceKind::Folder,
            include_hidden: false,
            ignore: Vec::new(),
            poll_secs: None,
            hash_shares: false,
        })),
    );
    wait(&mut h, "indexed and hashed", &|s| {
        s.library.jobs.values().any(|j| j.kind == "hash")
            && !s.library.jobs.values().any(|j| j.active())
            && s.library.stats.files > 0
    });
    run(&mut h, Action::Library(LibCmd::Overview));
    wait(&mut h, "protection", &|s| {
        s.library
            .protection
            .as_ref()
            .is_some_and(|p| p.single_copy + p.single_domain > 0)
            && !s.library.volumes.is_empty()
    });
    let p = h.state().state.library.protection.clone().unwrap();
    println!("protection: {p:?}");
    println!("volumes: {:?}", h.state().state.library.volumes);
    h.run_steps(3);
    h.render()
        .unwrap()
        .save(shots.join("protection-harness.png"))
        .unwrap();
    h.state_mut().state.library.close_now();
    // A release run opens on the Overview (pane 1) beside the folder.
    if let Some(path) = crate::session::Session::path() {
        let session = crate::session::Session {
            panes: vec![vec![overview_path()], vec![VPath::local(&root)]],
            ..crate::session::Session::single(VPath::local(&root))
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&session).unwrap()).unwrap();
        println!("session: {}", path.display());
    }
}

/// Review M7: input pauses the library's background jobs whatever the hashing policy
/// (hashing itself only pauses when idle-only).
#[test]
fn input_notes_activity_whatever_the_hashing_policy() {
    let (tmp, lib, _) = fixture("activity", false);
    let mut s = state_with(&lib, &tmp);
    s.library.policy = Hashing::PauseOnBattery;
    s.library.sync_hashing(None);
    s.library_tick();
    assert!(!lib.user_active(), "no input yet");
    let mut input = egui::RawInput::default();
    input
        .events
        .push(egui::Event::PointerMoved(egui::pos2(10.0, 10.0)));
    let _ = s.ctx.run(input, |_| {});
    s.library_tick();
    assert!(
        lib.user_active(),
        "input pauses the media and integrity jobs"
    );
    s.library.close_now();
}

/// Review 45 minor 8: the library's remote hashing policy wins over settings.toml (a
/// client's `hashing.set` is adopted, not reverted); a change made in Settings is sent.
#[test]
fn the_library_remote_hashing_policy_wins_over_settings_toml() {
    let (tmp, lib, _) = fixture("hashpolicy", false);
    let mut s = state_with(&lib, &tmp);
    let client = keel_core::RemoteHashSettings {
        hash_cloud: true,
        ..Default::default()
    };
    lib.set_remote_hash_settings(client).unwrap();
    // Opening pushes no remote policy.
    s.library.sync_hashing(None);
    assert_eq!(lib.remote_hash_settings(), client);
    let read = LibraryBackend::InProcess(lib.clone())
        .remote_hashing()
        .unwrap()
        .unwrap();
    s.apply(Msg::Library(LibMsg::RemoteHashing(read)));
    assert!(s.settings.library.hash_cloud, "written to settings.toml");
    let settings = s.settings.library.clone();
    s.library.apply_hashing(&settings);
    assert_eq!(lib.remote_hash_settings(), client, "not reverted");
    s.settings.library.hash_cloud = false;
    let settings = s.settings.library.clone();
    s.library.apply_hashing(&settings);
    assert!(
        !lib.remote_hash_settings().hash_cloud,
        "a change in Settings is sent"
    );
    s.library.close_now();
}

/// Task 53: Restore library… offers what the backup holds and a free name, and restores a
/// new library beside the open one (never over it); a file that is not a backup is a toast.
#[test]
fn restore_offers_a_free_name_and_restores_beside_the_open_library() {
    let (tmp, lib, _) = fixture("restore", false);
    let file = tmp.join("test.keelbackup");
    lib.backup(&file).unwrap();
    let mut s = state_with(&lib, &tmp);
    let (about, name) = restore_offer(&file).unwrap();
    assert!(
        about.contains("1 source, 1 found on this machine"),
        "{about}"
    );
    assert!(!name.is_empty());
    s.library_msg(LibMsg::RestorePicked {
        file: file.clone(),
        about,
        name,
    });
    assert!(matches!(
        s.dialog,
        Some(crate::dialogs::Dialog::RestoreLibrary { .. })
    ));
    s.dialog = None;
    let name = format!("restored-{}", std::process::id());
    s.library_cmd(
        0,
        LibCmd::RestoreAs {
            file: file.clone(),
            name: name.clone(),
        },
    );
    pump_until(&mut s, "restored", |s| {
        s.toasts
            .list
            .iter()
            .any(|t| t.text.starts_with("Restored library"))
    });
    let data = crate::settings::data_dir().unwrap();
    let dir = data.join("library").join(&name);
    assert!(dir.join("library.db").is_file());
    assert!(
        s.library.libraries.iter().any(|l| l.name == name) || {
            pump_until(&mut s, "listed", |s| {
                s.library.libraries.iter().any(|l| l.name == name)
            });
            true
        }
    );
    // Once more under that name: refused, nothing replaced.
    s.toasts.list.clear();
    crate::i18n::set("es");
    let (about, _) = restore_offer(&file).unwrap();
    s.library_cmd(
        0,
        LibCmd::RestoreAs {
            file: file.clone(),
            name,
        },
    );
    crate::i18n::set("en");
    assert!(
        about.contains("1 fuente, 1 encontrados en este equipo"),
        "{about}"
    );
    // The worker's toast in the language of the window that started it.
    pump_until(&mut s, "refused", |s| {
        (s.toasts.list.iter())
            .any(|t| t.text.starts_with("Restaurar la biblioteca: ") && t.text.contains("exists"))
    });
    let _ = std::fs::remove_dir_all(&dir);
    let junk = tmp.join("junk.keelbackup");
    std::fs::write(&junk, b"junk").unwrap();
    let e = restore_offer(&junk).unwrap_err();
    assert!(format!("{e:#}").starts_with("not a Keel backup"), "{e:#}");
}

/// Task 58: the assign bar's labels with 0, 3, 9 and 12 tags.
#[test]
fn assign_bar_labels() {
    let tags =
        |n: usize| -> Vec<(String, usize)> { (1..=n).map(|i| (format!("t{i}"), i % 3)).collect() };
    let labels = |n: usize, shift: bool| {
        let owned = tags(n);
        let named: Vec<(&str, usize)> = owned.iter().map(|(t, c)| (t.as_str(), *c)).collect();
        assign_labels(&named, shift)
    };
    let (none, hint) = labels(0, false);
    assert!(none.is_empty());
    assert!(
        hint.starts_with("No tags yet: create one with Tag…"),
        "{hint}"
    );
    assert_eq!(
        labels(3, false),
        (
            vec!["1 t1 (1)".to_owned(), "2 t2 (2)".into(), "3 t3 (0)".into()],
            "0 or Esc leaves".to_owned()
        )
    );
    // Shift changes nothing while every tag fits on the first page.
    assert_eq!(labels(3, true), labels(3, false));
    let (nine, hint) = labels(9, false);
    assert_eq!(nine.len(), 9);
    assert_eq!(nine[8], "9 t9 (0)");
    assert_eq!(hint, "0 or Esc leaves");
    let (twelve, hint) = labels(12, false);
    assert_eq!(twelve.len(), 9, "the first nine by name");
    assert_eq!(twelve[0], "1 t1 (1)");
    assert_eq!(hint, "Shift+number for 10–18 · 0 or Esc leaves");
    let (shifted, hint) = labels(12, true);
    assert_eq!(
        shifted,
        ["Shift+1 t10 (1)", "Shift+2 t11 (2)", "Shift+3 t12 (0)"]
    );
    assert_eq!(hint, "Release Shift for 1–9 · 0 or Esc leaves");
}

/// A collection's tab: its query names the collection (a name with a colon included), the
/// tab knows it, and only a drag out of that same tab reorders it.
#[test]
fn collection_tabs_and_their_drops() {
    let c = Collection {
        id: 7,
        name: "Rome: day 2".into(),
        items: 0,
    };
    let q = collection_query(&c);
    assert_eq!(collection_parts(&q), Some((7, "Rome: day 2")));
    assert_eq!(collection_of("collection:x"), None);
    assert_eq!(collection_of(FAVORITES_QUERY), None);

    let dir = VPath::local(temp("collection-tab"));
    let mut tab = crate::tab::Tab::search(dir.clone());
    tab.library_search = true;
    if let TabKind::Search { query, .. } = &mut tab.kind {
        *query = q;
    }
    assert_eq!(tab.collection(), Some(7));
    assert_eq!(tab.title(), "Rome: day 2");
    let a = dir.join("a.txt");
    let drag = crate::pane::DragPayload {
        pane: 0,
        dir: dir.clone(),
        paths: vec![a.clone()],
    };
    let moved = Action::Library(LibCmd::MoveInCollection {
        id: 7,
        paths: vec![a],
        before: None,
    });
    assert_eq!(
        crate::pane::collection_drop(&drag, 0, &tab, None),
        Some(moved)
    );
    assert_eq!(
        crate::pane::collection_drop(&drag, 1, &tab, None),
        None,
        "other pane"
    );
    tab.library_search = false;
    assert_eq!(crate::pane::collection_drop(&drag, 0, &tab, None), None);
}

/// A freeze's index under `<tmp>/data`: source `Docs` held `docs/a-report.txt`,
/// `b-report.txt`, `a-song.mp3`, `docs/song.mp3` and `docs/song.txt` when frozen;
/// `docs/a-report.txt` has gone from disk (and the live index) since.
fn frozen_fixture(name: &str) -> (PathBuf, Arc<Library>, SourceId, i64) {
    let tmp = temp(name);
    let src = tmp.join("src");
    std::fs::create_dir_all(src.join("docs")).unwrap();
    for f in [
        "docs/a-report.txt",
        "b-report.txt",
        "a-song.mp3",
        "docs/song.mp3",
        "docs/song.txt",
    ] {
        std::fs::write(src.join(f), "a").unwrap();
    }
    let lib = Library::open(&tmp.join("data"), "test").unwrap();
    lib.set_hash_after_walk(false);
    let id = lib
        .add_source(SourceDef {
            label: "Docs".into(),
            root: VPath::local(&src),
            kind: SourceKind::Folder,
            include_hidden: false,
            ignore: Vec::new(),
            poll_secs: None,
            hash_shares: false,
        })
        .unwrap();
    let index = |lib: &Library| {
        let job = lib.index(&id).unwrap();
        assert_eq!(lib.jobs().wait(job).unwrap().status, JobStatus::Done);
    };
    index(&lib);
    let freeze = lib.freeze(&id).unwrap().id;
    std::fs::remove_file(src.join("docs").join("a-report.txt")).unwrap();
    index(&lib);
    (tmp, Arc::new(lib), id, freeze)
}

#[test]
fn frozen_search_keeps_to_the_freeze_and_the_folder() {
    let (_tmp, lib, id, freeze) = frozen_fixture("frozen-search");
    let search = |rel: &str| {
        let s = FrozenSearch {
            backend: LibraryBackend::InProcess(lib.clone()),
            source: id.clone(),
            freeze,
            rel: rel.into(),
        };
        let q = Query {
            text: " report ".into(),
            max: 100,
            ..Query::default()
        };
        let mut paths: Vec<String> = (s.query(&q).unwrap().iter())
            .map(|h| h.path.display())
            .collect();
        paths.sort();
        paths
    };
    let at = |rel: &str| vlib::path(&vlib::frozen(&id.0, freeze), rel).display();
    assert_eq!(
        search(""),
        [at("b-report.txt"), at("docs/a-report.txt")],
        "the freeze still holds the deleted file"
    );
    assert_eq!(search("docs"), [at("docs/a-report.txt")]);
    assert!(search("doc").is_empty(), "whole folder names");
}

/// The tab's folder goes into the freeze's query, so hits outside it never use up `max`.
#[test]
fn frozen_search_finds_hits_under_the_tab_folder() {
    let (_tmp, lib, id, freeze) = frozen_fixture("frozen-search-folder");
    let s = FrozenSearch {
        backend: LibraryBackend::InProcess(lib.clone()),
        source: id.clone(),
        freeze,
        rel: "docs".into(),
    };
    let q = Query {
        text: "song".into(),
        max: 1,
        ..Query::default()
    };
    let paths: Vec<String> = (s.query(&q).unwrap().iter())
        .map(|h| h.path.display())
        .collect();
    let at = |rel: &str| vlib::path(&vlib::frozen(&id.0, freeze), rel).display();
    assert_eq!(
        paths,
        [at("docs/song.mp3")],
        "a-song.mp3 sorts first but is outside"
    );
}

/// A built-in filter in a frozen tab keeps hits by extension; a filter alone asks for a name.
#[test]
fn a_filter_in_a_frozen_tab_keeps_matching_hits() {
    let (tmp, lib, id, freeze) = frozen_fixture("frozen-tab-filter");
    let mut s = state_with(&lib, &tmp);
    s.tab_mut(0).dir = vlib::path(&vlib::frozen(&id.0, freeze), "docs");
    let run = |s: &mut AppState, text: &str| {
        s.run(0, Action::SearchIn(text.into()));
        s.tab_mut(0).search_filter = "Audio".into();
        if let TabKind::Search { query, due, .. } = &mut s.tab_mut(0).kind {
            *query = text.into();
            *due = Some(Instant::now());
        }
        s.tick();
    };
    run(&mut s, "song");
    pump_until(&mut s, "searched", |s| !s.tab(0).loading);
    let tab = s.tab(0);
    assert!(tab.error.is_none(), "{:?}", tab.error);
    let paths: Vec<String> = tab.entries().iter().map(|e| e.path.display()).collect();
    assert_eq!(
        paths,
        [vlib::path(&vlib::frozen(&id.0, freeze), "docs/song.mp3").display()]
    );

    run(&mut s, "");
    let tab = s.tab(0);
    assert!(tab.entries().is_empty());
    assert_eq!(
        tab.error.as_deref(),
        Some("Type part of a name to search this freeze")
    );
}

/// A pane's search in a frozen library tab runs on the freeze, not the platform's searcher.
#[test]
fn search_in_a_frozen_tab_uses_the_freeze() {
    struct Platform;
    impl Searcher for Platform {
        fn query(&self, _: &Query) -> anyhow::Result<Vec<Hit>> {
            Ok(vec![Hit {
                path: VPath::local(std::env::temp_dir().join("platform-report.txt")),
                is_dir: false,
                size: 1,
                modified: None,
                snippet: None,
            }])
        }
        fn available(&self) -> bool {
            true
        }
    }
    let (tmp, lib, id, freeze) = frozen_fixture("frozen-tab");
    let mut s = state_with(&lib, &tmp);
    s.searcher = Some(Arc::new(Platform));
    s.tab_mut(0).dir = vlib::path(&vlib::frozen(&id.0, freeze), "docs");
    s.run(0, Action::SearchIn("report".into()));
    if let TabKind::Search { due, .. } = &mut s.tab_mut(0).kind {
        *due = Some(Instant::now());
    }
    s.tick();
    pump_until(&mut s, "searched", |s| !s.tab(0).loading);
    let tab = s.tab(0);
    assert!(tab.error.is_none(), "{:?}", tab.error);
    let paths: Vec<String> = tab.entries().iter().map(|e| e.path.display()).collect();
    assert_eq!(
        paths,
        [vlib::path(&vlib::frozen(&id.0, freeze), "docs/a-report.txt").display()]
    );

    // No library open: the tab says so rather than searching the machine.
    s.library.backend = None;
    s.run(0, Action::SearchIn("report".into()));
    if let TabKind::Search { due, .. } = &mut s.tab_mut(0).kind {
        *due = Some(Instant::now());
    }
    s.tick();
    assert_eq!(s.tab(0).error.as_deref(), Some("The library is not open"));
}

#[test]
fn frozen_scope_names_a_frozen_folder_only() {
    let at = |s: &str| VPath::parse(s).unwrap();
    assert_eq!(
        frozen_scope(&at("library://src@3/docs")),
        Some((SourceId("src".into()), 3, "docs".into()))
    );
    assert_eq!(
        frozen_scope(&at("library://src@3/")),
        Some((SourceId("src".into()), 3, String::new()))
    );
    assert_eq!(frozen_scope(&at("library://src/docs")), None);
    assert_eq!(frozen_scope(&VPath::local(std::env::temp_dir())), None);
}

/// A drop on a file list tab only adds rows, with the library open: a `library://` path
/// as its real path, never a copy into the list's folder, and never refused while the
/// daemon is lost.
#[test]
fn library_drop_on_a_list_tab_is_not_a_copy() {
    let (tmp, lib, id) = fixture("filelist-drop", false);
    let mut s = state_with(&lib, &tmp);
    let docs = tmp.join("docs");
    s.library.sources = vec![SourceSummary {
        id: id.clone(),
        label: "Docs".into(),
        root: VPath::local(&docs),
        kind: SourceKind::Folder,
        status: SourceStatus::Online { indexed_at: None },
        generation: 1,
    }];
    let list = tmp.join("files.txt");
    std::fs::write(&list, "/nowhere/old.bin\n").unwrap();
    s.run(
        0,
        Action::FileList(crate::filelist_ui::FileListCmd::Open(Some(list))),
    );
    pump_until(&mut s, "list opened", |s| s.tab(0).filelist.is_some());
    let rows = |s: &AppState| s.tab(0).filelist.as_ref().unwrap().list().entries.len();
    let dst = s.tab(0).dir.clone();
    s.run(
        0,
        Action::Drop {
            paths: vec![vlib::path(&id.0, "a.txt")],
            from: None,
            dst: dst.clone(),
        },
    );
    pump_until(&mut s, "library row added", |s| rows(s) == 2);
    let list = s.tab(0).filelist.as_ref().unwrap().list();
    assert!(list.entries.iter().any(|e| e.name() == "a.txt"));
    // The daemon is gone: still only a row, not LOST.
    s.library.lost = true;
    s.run(
        0,
        Action::Drop {
            paths: vec![VPath::local(docs.join("c.txt"))],
            from: None,
            dst,
        },
    );
    pump_until(&mut s, "source row added", |s| rows(s) == 3);
    assert!(s.toasts.list.iter().all(|t| t.text != LOST));
    assert!(s.library.plan.is_none());
    assert!(!tmp.join("a.txt").exists() && !tmp.join("c.txt").exists());
}

/// Backlog 4: the source status lines, counts, warnings, plan summary, volume and
/// protection texts follow the interface language.
#[test]
fn library_texts_in_spanish() {
    use keel_core::{Action, Change};
    let plan = Plan {
        op: Op::Copy {
            src: vec![VPath::local("/a/x.txt")],
            dst_dir: VPath::local("/b"),
            on_conflict: OnConflict::Skip,
        },
        changes: vec![Change {
            action: Action::Copy,
            from: VPath::local("/a/x.txt"),
            to: Some(VPath::local("/b/x.txt")),
            files: 3,
            bytes: 20,
        }],
        warnings: vec![],
    };
    let protection = ProtectionSummary {
        single_copy: 0,
        single_domain: 0,
        unbacked: 0,
        drifted: 0,
        unchecked: 5,
        offline_volumes: 0,
        capacity: Vec::new(),
    };
    let warning = Warning::SingleDomain {
        path: VPath::local(std::env::temp_dir().join("x.jpg")),
        files: 2,
    };
    let texts = || {
        [
            offline_text(None, OfflineReason::Unreachable),
            when(None),
            counted(1, "library_text.source_one", "library_text.sources"),
            counted(3, "library_text.source_one", "library_text.sources"),
            state_text(VolumeState::Archived).to_owned(),
            kind_text(VolumeKind::Cloud).to_owned(),
            protection_lines(&protection)[0].text.clone(),
            plan_summary(&plan),
            warning_text(&warning, &[]),
        ]
    };
    let en = texts();
    crate::i18n::set("es");
    let es = texts();
    crate::i18n::set("en");
    assert_eq!(
        en[..8],
        [
            "offline (last seen never)",
            "never",
            "1 source",
            "3 sources",
            "archived",
            "Cloud",
            "5 files not checked yet",
            "Copy 3 files (20 B)",
        ]
    );
    assert!(
        en[8].starts_with("2 files are the only copy outside"),
        "{}",
        en[8]
    );
    assert_eq!(
        es[..8],
        [
            "sin conexión (visto por última vez nunca)",
            "nunca",
            "1 fuente",
            "3 fuentes",
            "archivado",
            "Nube",
            "5 archivos aún sin comprobar",
            "Copiar 3 archivos (20 B)",
        ]
    );
    assert!(
        es[8].starts_with("2 archivos son la única copia"),
        "{}",
        es[8]
    );
    assert!(es[8].ends_with("(x.jpg)"), "{}", es[8]);
}

/// Backlog 4: a library job's error toast names the job in the interface language, looked
/// up on the UI thread before the worker runs.
#[test]
fn library_job_errors_name_the_job_in_spanish() {
    let (tmp, lib, id) = fixture("job-es", false);
    let mut s = state_with(&lib, &tmp);
    crate::i18n::set("es");
    s.library_cmd(0, LibCmd::DeleteFreezeConfirmed(id, 999));
    crate::i18n::set("en");
    let end = Instant::now() + Duration::from_secs(20);
    let toast = loop {
        assert!(Instant::now() < end, "timed out: the toast");
        if let Ok(Msg::Toast(t)) = s.rx.recv_timeout(Duration::from_millis(30)) {
            break t;
        }
    };
    assert!(toast.starts_with("Eliminar congelación: "), "{toast}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn under_node_matches_only_the_tab_folder() {
    let at = |s: &str| VPath::parse(s).unwrap();
    let dir = at("node://dev/src/a/b");
    assert!(under_node(&at("node://dev/src/a/b"), &dir));
    assert!(under_node(&at("node://dev/src/a/b/c.txt"), &dir));
    assert!(!under_node(&at("node://dev/src/a/bc"), &dir));
    assert!(!under_node(&at("node://dev/src/a"), &dir));
    assert!(!under_node(&at("node://other/src/a/b/c.txt"), &dir));
    assert!(!under_node(&at("sftp://dev/src/a/b/c.txt"), &dir));
    assert!(under_node(&at("node://dev/src/x"), &at("node://dev/")));
}

#[test]
fn device_search_maps_hits_to_node_paths() {
    let hit = |url: &str| keel_api::types::DeviceSearchHit {
        source: "src".into(),
        path: "a/b.txt".into(),
        name: "b.txt".into(),
        is_dir: false,
        size: 7,
        modified: Some(60),
        url: url.into(),
    };
    let hits = crate::backend::device_hits(vec![
        hit("node://dev/src/a/b.txt"),
        hit("not a url"),
        hit("sftp://dev/src/a/b.txt"),
    ]);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path.display(), "node://dev/src/a/b.txt");
    assert_eq!(hits[0].size, 7);
    assert_eq!(
        hits[0].modified,
        Some(std::time::UNIX_EPOCH + Duration::from_secs(60))
    );
}

#[test]
fn device_search_in_process_says_it_needs_the_daemon() {
    let (_tmp, lib, _) = fixture("device-search-in-process", false);
    let search = DeviceSearch {
        backend: LibraryBackend::InProcess(lib),
        device: "dev".into(),
        within: VPath::parse("node://dev/src").unwrap(),
    };
    let q = |text: &str| Query {
        text: text.into(),
        max: 10,
        ..Default::default()
    };
    // An empty text asks nothing.
    assert!(search.query(&q(" ")).unwrap().is_empty());
    let err = search.query(&q("report")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Searching another device needs keel-daemon"
    );
}

/// A pane's search in a paired device's folder asks the device, not the platform's searcher.
#[test]
fn a_node_tab_searches_the_device() {
    struct Platform;
    impl Searcher for Platform {
        fn query(&self, _: &Query) -> anyhow::Result<Vec<Hit>> {
            Ok(vec![Hit {
                path: VPath::local(std::env::temp_dir().join("platform-report.txt")),
                is_dir: false,
                size: 1,
                modified: None,
                snippet: None,
            }])
        }
        fn available(&self) -> bool {
            true
        }
    }
    let (tmp, lib, _) = fixture("node-tab-search", false);
    let mut s = state_with(&lib, &tmp);
    s.searcher = Some(Arc::new(Platform));
    s.tab_mut(0).dir = VPath::parse("node://dev/src/docs").unwrap();
    let run = |s: &mut AppState| {
        s.run(0, Action::SearchIn("report".into()));
        if let TabKind::Search { due, .. } = &mut s.tab_mut(0).kind {
            *due = Some(Instant::now());
        }
        s.tick();
    };
    run(&mut s);
    pump_until(&mut s, "searched", |s| !s.tab(0).loading);
    assert!(s.tab(0).entries().is_empty());
    assert_eq!(
        s.tab(0).error.as_deref(),
        Some("Searching another device needs keel-daemon")
    );

    // No library open: the tab says so rather than searching the machine.
    s.library.backend = None;
    run(&mut s);
    assert_eq!(s.tab(0).error.as_deref(), Some("The library is not open"));
}

#[test]
fn library_job_titles_follow_the_language() {
    let row = |kind: &str| JobRow {
        kind: kind.into(),
        status: JobStatus::Failed,
        progress: 0.0,
        ended: None,
    };
    crate::i18n::set("es");
    assert_eq!(row("index").title(), "Biblioteca: indexando");
    assert_eq!(row("other").title(), "Tarea de la biblioteca");
    assert_eq!(
        row("hash").failed_text(),
        "Biblioteca: calculando el hash del contenido: falló"
    );
    crate::i18n::set("en");
    assert_eq!(
        row("hash").failed_text(),
        "Library: hashing contents failed"
    );
}
