use super::model::{attributes, Column, Model, NO_EXTENSION, UNREGISTERED};
use super::{export_to, DiskUsage, DuCmd, DuSettings, ExportKind, Layout};
use crate::keys::Action;
use keel_vfs::du::{self, NodeId, Root, ScanHandle, ScanOptions};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// root/
///   small.TXT (10), large.bin (200), README (5)
///   nested/ other.txt (30), deeper/ a.log (1)
fn fixture() -> (tempfile::TempDir, Model) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("nested/deeper")).unwrap();
    for (path, bytes) in [
        ("small.TXT", 10),
        ("large.bin", 200),
        ("nested/other.txt", 30),
        ("nested/deeper/a.log", 1),
        ("README", 5),
    ] {
        std::fs::write(dir.path().join(path), vec![0; bytes]).unwrap();
    }
    let roots = [Root::Path(dir.path().into())];
    let tree = du::scan(&roots, &ScanOptions::default(), &ScanHandle::new()).unwrap();
    (dir, Model::new(Arc::new(tree)))
}

fn id(model: &Model, root: &Path, rel: &str) -> NodeId {
    model.tree.find(&root.join(rel)).unwrap()
}

fn names(model: &Model) -> Vec<String> {
    (model.rows.iter())
        .map(|&(id, _)| model.tree.node(id).name.to_string())
        .collect()
}

#[test]
fn tree_expansion_and_sibling_sort_preserve_hierarchy() {
    let (dir, mut model) = fixture();
    let root = model.tree.roots()[0].node;
    let nested = id(&model, dir.path(), "nested");
    // The root is open: itself and its four children.
    assert_eq!(model.rows.len(), 5);
    assert_eq!(model.rows[0], (root, 0));
    model.toggle(nested);
    assert_eq!(model.rows.len(), 7);
    model.set_sort(Column::Name);
    assert_eq!(model.sort, (Column::Name, true), "names sort A to Z first");
    let pos = model.row_of(nested).unwrap();
    assert_eq!(&*model.tree.node(model.rows[pos + 1].0).name, "deeper");
    assert_eq!(model.rows[pos + 1].1, 2, "children are one level deeper");
    assert_eq!(&*model.tree.node(model.rows[pos + 2].0).name, "other.txt");
    // Natural, case-insensitive order among the root's children.
    let top: Vec<String> = (model.rows.iter())
        .filter(|r| r.1 == 1)
        .map(|r| model.tree.node(r.0).name.to_string())
        .collect();
    assert_eq!(top, ["large.bin", "nested", "README", "small.TXT"]);
    model.toggle(root);
    assert_eq!(model.rows, vec![(root, 0)]);
}

#[test]
fn size_sort_is_biggest_first_and_every_column_sorts_deterministically() {
    let (_, mut model) = fixture();
    assert_eq!(
        names(&model)[1..],
        ["large.bin", "nested", "small.TXT", "README"]
    );
    // Size ascending on the second click.
    model.set_sort(Column::Size);
    assert_eq!(model.sort, (Column::Size, true));
    assert_eq!(
        names(&model)[1..],
        ["README", "small.TXT", "nested", "large.bin"]
    );
    for column in Column::ALL {
        for ascending in [true, false] {
            model.sort = (column, ascending);
            model.rebuild();
            let before = model.rows.clone();
            model.rebuild();
            assert_eq!(before, model.rows, "{column:?}");
            assert_eq!(model.rows.len(), 5);
        }
    }
    // Numeric columns start biggest first, text columns A to Z.
    model.set_sort(Column::Files);
    assert_eq!(model.sort, (Column::Files, false));
    model.set_sort(Column::Attributes);
    assert_eq!(model.sort, (Column::Attributes, true));
}

#[test]
fn shares_follow_the_size_kind_and_percentage_mode() {
    let (dir, mut model) = fixture();
    let root = model.tree.roots()[0].node;
    let nested = id(&model, dir.path(), "nested");
    let other = id(&model, dir.path(), "nested/other.txt");
    assert_eq!(model.bytes(root), 246);
    assert!((model.fraction(other, true) - 30.0 / 31.0).abs() < 1e-9);
    assert!((model.fraction(other, false) - 30.0 / 246.0).abs() < 1e-9);
    assert!((model.fraction(nested, true) - model.fraction(nested, false)).abs() < 1e-9);
    model.set_physical(true);
    let n = model.tree.node(other);
    assert_eq!(model.bytes(other), n.allocated);
    model.set_relative(true);
    assert!(model.relative);
}

#[test]
fn extensions_aggregate_bytes_and_group_only_unregistered() {
    let (_, model) = fixture();
    let describe = |ext: &str| (ext == "txt").then(|| "Text document".to_owned());
    let types = model.file_types(false, &describe);
    let txt = types.iter().find(|t| t.label == ".txt").unwrap();
    assert_eq!((txt.logical, txt.files), (40, 2), "small.TXT and other.txt");
    assert_eq!(txt.description, "Text document");
    assert_eq!(types[0].label, ".bin", "biggest first");
    assert_eq!(types[0].description, "BIN file");
    assert_eq!(types.iter().map(|t| t.logical).sum::<u64>(), 246);
    assert_eq!(types.iter().map(|t| t.files).sum::<u64>(), 5);

    let grouped = model.file_types(true, &describe);
    let unknown = grouped.iter().find(|t| t.label == UNREGISTERED).unwrap();
    assert_eq!(
        (unknown.logical, unknown.files),
        (201, 2),
        "large.bin and a.log"
    );
    let exts: Vec<&str> = unknown.extensions.iter().map(String::as_str).collect();
    assert_eq!(exts, ["bin", "log"]);
    let none = grouped.iter().find(|t| t.label == NO_EXTENSION).unwrap();
    assert_eq!(
        (none.logical, none.files),
        (5, 1),
        "README is never grouped"
    );
    assert_eq!(grouped.len(), 3);
    assert_eq!(grouped.iter().map(|t| t.logical).sum::<u64>(), 246);
    let mut exts: Vec<&str> = model.extensions().collect();
    exts.sort_unstable();
    assert_eq!(exts, ["", "bin", "log", "txt"]);
}

#[test]
fn selection_sum_does_not_double_count_selected_descendants() {
    let (dir, mut model) = fixture();
    let nested = id(&model, dir.path(), "nested");
    let child = id(&model, dir.path(), "nested/other.txt");
    model.toggle(nested);
    model.select(nested, false, false);
    model.select(child, true, false);
    assert_eq!(model.selected.len(), 2);
    assert_eq!(model.selection_bytes(), 31);
    // Ctrl+click again unselects.
    model.select(child, true, false);
    assert_eq!(model.selected.len(), 1);
    model.select(child, false, false);
    assert!(model.highlight_extensions.contains("txt"));
    assert_eq!(model.selection_bytes(), 30);
    // Shift+click: the range from the anchor.
    let large = id(&model, dir.path(), "large.bin");
    model.select(large, false, true);
    let a = model.row_of(large).unwrap();
    let b = model.row_of(child).unwrap();
    assert_eq!(model.selected.len(), b - a + 1);
    assert!(model.highlight_extensions.contains("bin"));
}

#[test]
fn an_extension_filter_lists_matches_and_their_folders_only() {
    let (dir, mut model) = fixture();
    let child = id(&model, dir.path(), "nested/other.txt");
    model.filter_extensions(Some(["txt".to_owned()].into()));
    // root, nested (opened by the filter), other.txt, small.TXT
    assert_eq!(model.rows.len(), 4);
    assert!(model.row_of(child).is_some());
    assert!(names(&model)
        .iter()
        .all(|n| n != "large.bin" && n != "deeper"));
    model.filter_extensions(None);
    assert!(names(&model).iter().any(|n| n == "large.bin"));
    assert!(model.row_of(child).is_none(), "nested is closed again");
}

#[test]
fn reveal_opens_the_folders_above_and_selects() {
    let (dir, mut model) = fixture();
    let log = id(&model, dir.path(), "nested/deeper/a.log");
    assert!(model.row_of(log).is_none());
    model.reveal(log);
    assert!(model.row_of(log).is_some());
    assert_eq!(model.cursor, Some(log));
    assert_eq!(model.selected, BTreeSet::from([log]));
    assert_eq!(
        model.highlight_extensions,
        BTreeSet::from(["log".to_owned()])
    );
    // A pick outside the filter drops the filter.
    model.filter_extensions(Some(["txt".to_owned()].into()));
    model.reveal(log);
    assert!(model.filter.is_none());
    assert!(model.row_of(log).is_some());
}

#[test]
fn keyboard_moves_the_cursor_and_opens_and_closes_folders() {
    let (dir, mut model) = fixture();
    let root = model.tree.roots()[0].node;
    let nested = id(&model, dir.path(), "nested");
    model.move_cursor(1, false);
    assert_eq!(model.cursor, Some(root), "first press: the first row");
    model.move_cursor(1, false);
    model.move_cursor(1, false);
    assert_eq!(model.cursor, Some(nested));
    model.right();
    assert!(model.expanded.contains(&nested));
    model.right();
    assert_eq!(model.tree.node(model.cursor.unwrap()).parent, nested);
    model.left();
    assert_eq!(model.cursor, Some(nested), "left goes to the parent");
    model.left();
    assert!(!model.expanded.contains(&nested), "then closes it");
    model.move_cursor(-100, false);
    assert_eq!(model.cursor, Some(root));
    model.move_cursor(100, true);
    assert_eq!(
        model.selected.len(),
        model.rows.len(),
        "Shift+End selects to the end"
    );
    model.select_all();
    assert_eq!(model.selected.len(), model.rows.len());
}

#[test]
fn attribute_letters() {
    use keel_vfs::du::attr;
    assert_eq!(attributes(0), "");
    assert_eq!(
        attributes(attr::READONLY | attr::HIDDEN | attr::ARCHIVE),
        "RHA"
    );
    assert_eq!(
        attributes(attr::COMPRESSED | attr::SPARSE | attr::OFFLINE),
        "CPO"
    );
}

#[test]
fn settings_columns_keep_name_first_and_their_order() {
    let mut s = DuSettings::default();
    assert_eq!(s.shown_columns()[0], Column::Name);
    s.toggle_column(Column::Name);
    assert_eq!(s.shown_columns()[0], Column::Name, "Name cannot be hidden");
    s.toggle_column(Column::Size);
    assert!(!s.shown_columns().contains(&Column::Size));
    s.toggle_column(Column::Owner);
    s.toggle_column(Column::Size);
    let shown = s.shown_columns();
    let at = |c| shown.iter().position(|x| *x == c).unwrap();
    assert!(at(Column::Size) < at(Column::Owner), "Column::ALL order");
    // Saved and read back as TOML.
    s.layout = Layout::TreemapLeft;
    let text = toml::to_string(&s).unwrap();
    let back: DuSettings = toml::from_str(&text).unwrap();
    assert_eq!(back, s);
    let empty: DuSettings = toml::from_str("").unwrap();
    assert_eq!(empty, DuSettings::default());
}

/// Opening with nothing scanned asks for drives; a scan replaces the picker, finishes on its
/// worker and selects the root; the file types are built with ranks.
#[test]
fn a_scan_runs_on_a_worker_and_fills_the_window() {
    let (dir, _) = fixture();
    let mut du = DiskUsage::default();
    du.command(DuCmd::Open, &[]);
    assert!(du.open && du.picker.is_some());
    du.start(vec![Root::Path(dir.path().into())]);
    assert!(du.picker.is_none());
    let ctx = egui::Context::default();
    let settings = DuSettings {
        physical: true,
        ..Default::default()
    };
    for _ in 0..500 {
        du.poll(&ctx, &settings);
        if du.model.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let model = du.model.as_ref().expect("scan finished");
    assert!(model.physical, "the size kind of the settings");
    assert_eq!(model.cursor, Some(model.tree.roots()[0].node));
    assert!(du.scanning().is_none());
    let types = du.types(false).to_vec();
    assert_eq!(types.len(), 4);
    assert_eq!(du.ranks().len(), 4);
    assert_eq!(du.ranks()[types[0].extensions.iter().next().unwrap()], 0);
}

/// In Spanish the window's chrome (title, toolbar, column headers, charts, picker, steps)
/// is Spanish and none of that English is left.
#[test]
fn disk_usage_window_is_spanish() {
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    crate::i18n::set("es");
    let (dir, _) = fixture();
    let theme: crate::theme::Theme = toml::from_str(crate::theme::BUILTIN[0].1).unwrap();
    let mut du = DiskUsage::default();
    du.start(vec![Root::Path(dir.path().into())]);
    type State = (DiskUsage, DuSettings, Vec<Action>);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_state(
            move |ctx, (du, settings, out): &mut State| {
                super::ui::window(ctx, du, settings, &[], &theme, out)
            },
            (du, DuSettings::default(), Vec::new()),
        );
    for _ in 0..500 {
        h.step();
        if h.state().0.model.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
    for es in [
        "Uso del disco",
        "Volver a escanear",
        "Exportar",
        "Columnas",
        "% del subárbol",
        "Extensión",
        "Mapa de árbol",
        "Árbol",
    ] {
        h.get_by_label(es);
    }
    for en in [
        "Disk Usage",
        "Rescan",
        "Export",
        "Columns",
        "Subtree %",
        "Extension",
        "Treemap",
    ] {
        assert!(h.query_by_label(en).is_none(), "{en} is still English");
    }
    // The Select drives dialog.
    h.state_mut().0.picker = Some(super::picker::Picker::new(&[]));
    h.run_steps(2);
    h.get_by_label("Seleccionar unidades");
    h.get_by_label("Escanear");
    assert!(h.query_by_label("Scan").is_none());
    // The steps' lines and status.
    let ops = vec![delete(&[dir.path()])];
    let lines = super::steps::describe(&ops);
    assert!(lines[0].starts_with("Mover 1 elemento(s)"), "{lines:?}");
    crate::i18n::set("en");
}

/// The window draws a scan and its keys move the tree's cursor; Esc closes it.
#[test]
fn the_window_draws_the_tree_and_takes_its_keys() {
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    let (dir, _) = fixture();
    let theme: crate::theme::Theme = toml::from_str(crate::theme::BUILTIN[0].1).unwrap();
    let mut du = DiskUsage::default();
    du.start(vec![Root::Path(dir.path().into())]);
    type State = (DiskUsage, DuSettings, Vec<Action>);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_state(
            move |ctx, (du, settings, out): &mut State| {
                super::ui::window(ctx, du, settings, &[], &theme, out)
            },
            (du, DuSettings::default(), Vec::new()),
        );
    for _ in 0..500 {
        h.step();
        if h.state().0.model.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
    h.get_by_label("large.bin");
    h.get_by_label("Subtree %");
    h.get_by_label("Treemap");
    h.get_by_label(".bin");
    let root = h.state().0.model.as_ref().unwrap().tree.roots()[0].node;
    assert_eq!(h.state().0.model.as_ref().unwrap().cursor, Some(root));
    h.press_key(egui::Key::ArrowDown);
    h.run_steps(2);
    let m = h.state().0.model.as_ref().unwrap();
    assert_eq!(&*m.tree.node(m.cursor.unwrap()).name, "large.bin");
    assert_eq!(m.highlight_extensions, BTreeSet::from(["bin".to_owned()]));
    // Ctrl+C (Cmd+C) copies the cursor's path, as a key or as egui-winit's Copy event.
    let copied = |h: &Harness<State>| -> Vec<String> {
        (h.output().platform_output.commands.iter())
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    };
    let want = dir.path().join("large.bin").display().to_string();
    h.press_key_modifiers(egui::Modifiers::COMMAND, egui::Key::C); // steps once itself
    assert_eq!(copied(&h), std::slice::from_ref(&want));
    h.input_mut().events.push(egui::Event::Copy);
    h.step();
    assert_eq!(copied(&h), [want]);
    h.press_key(egui::Key::Escape);
    h.run_steps(2);
    assert!(!h.state().0.open);
}

fn fields(text: &str) -> Vec<Vec<String>> {
    (text.lines())
        .map(|l| l.split('\t').map(str::to_owned).collect())
        .collect()
}

#[test]
fn copy_as_text_lists_the_row_and_its_children() {
    let (dir, mut model) = fixture();
    let nested = id(&model, dir.path(), "nested");
    let rows = fields(&model.rows_text(nested));
    assert_eq!(rows[0], ["Name", "Size", "On disk", "Files", "Percent"]);
    let other = model.tree.node(id(&model, dir.path(), "nested/other.txt"));
    let want = format!("{:.1}", 100.0 * 31.0 / 246.0);
    assert_eq!(
        rows[1][..4],
        [
            "nested",
            "31",
            &model.tree.node(nested).allocated.to_string(),
            "2"
        ]
    );
    assert_eq!(rows[1][4], want);
    // Children biggest first, sizes in bytes, Files blank for a file.
    assert_eq!(
        rows[2],
        [
            "other.txt",
            "30",
            &other.allocated.to_string(),
            "",
            &format!("{:.1}", 3000.0 / 31.0)
        ]
    );
    assert_eq!(rows[3][0], "deeper");
    assert_eq!(rows[3][3], "1");
    assert_eq!(rows.len(), 4);
    // The tree's sort is followed.
    let root = model.tree.roots()[0].node;
    model.set_sort(Column::Name);
    let names: Vec<_> = fields(&model.rows_text(root))[2..]
        .iter()
        .map(|r| r[0].clone())
        .collect();
    assert_eq!(names, ["large.bin", "nested", "README", "small.TXT"]);
}

#[test]
fn copy_as_text_of_a_file_is_one_row() {
    let (dir, model) = fixture();
    let large = id(&model, dir.path(), "large.bin");
    let alloc = model.tree.node(large).allocated;
    assert_eq!(
        model.rows_text(large),
        format!("Name\tSize\tOn disk\tFiles\tPercent\nlarge.bin\t200\t{alloc}\t\t81.3\n")
    );
}

fn delete(paths: &[&Path]) -> keel_core::Op {
    keel_core::Op::Delete {
        paths: paths.iter().map(keel_vfs::VPath::local).collect(),
    }
}

fn link(target: &Path, at: &Path) -> keel_core::Op {
    keel_core::Op::Link {
        target: keel_vfs::VPath::local(target),
        link: keel_vfs::VPath::local(at),
        kind: keel_vfs::LinkKind::Hardlink,
    }
}

/// Through the library, a step is previewed only after the previous one's job is done;
/// a cancelled preview or a failed job drops the rest.
#[test]
fn steps_wait_for_each_job_before_the_next_preview() {
    use super::steps::{Phase, Steps};
    use keel_core::JobStatus;
    let (a, b) = (Path::new("/k/a"), Path::new("/k/b"));
    let ops = vec![delete(&[b]), link(a, b)];
    let mut s = Steps::default();
    assert_eq!(s.start(ops.clone()), Some(ops[0].clone()));
    assert_eq!(s.phase, Phase::Preview { shown: false });
    assert_eq!(s.tick(false), None, "the preview is not up yet");
    s.tick(true);
    assert_eq!(s.phase, Phase::Preview { shown: true });
    s.executing();
    assert_eq!(s.tick(false), None, "confirmed: the dialog closed");
    s.started(7);
    assert_eq!(s.phase, Phase::Running(7));
    assert_eq!(s.finished(8, JobStatus::Done), Ok(None), "another job");
    assert_eq!(s.status().as_deref(), Some("Step 1 of 2: running"));
    assert_eq!(s.finished(7, JobStatus::Done), Ok(Some(ops[1].clone())));
    assert_eq!(s.current, 2);
    s.tick(true);
    s.executing();
    s.started(9);
    assert_eq!(s.finished(9, JobStatus::Done), Ok(None));
    assert!(!s.active(), "all steps ran");

    // A cancelled preview drops the steps after it.
    s.start(ops.clone());
    s.tick(true);
    assert!(s.tick(false).is_some());
    assert!(!s.active() && s.queue.is_empty());
    // A failed job too.
    s.start(ops.clone());
    s.tick(true);
    s.executing();
    s.started(3);
    assert!(s.finished(3, JobStatus::Failed).is_err());
    assert!(!s.active());
    // A failed preview too.
    s.start(ops);
    assert!(s.failed().is_some());
    assert!(!s.active());
}

/// Without the library: the confirmation lists every path, and the runner stops at the
/// first failure, so a file that was not trashed is never replaced by a link.
#[test]
fn steps_without_the_library_stop_at_the_first_failure() {
    use super::steps::{describe, run, runs_without_library};
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join("kept.bin");
    std::fs::write(&kept, b"same").unwrap();
    let missing = dir.path().join("missing.bin");
    let ops = vec![delete(&[&missing]), link(&kept, &missing)];
    assert!(runs_without_library(&ops));
    let lines = describe(&ops);
    assert!(lines[0].starts_with("Move 1 item(s)"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("missing.bin")));
    assert!(lines.last().unwrap().starts_with("Make the hard link"));
    let err = run(&ops, &ScanHandle::new()).unwrap_err();
    assert!(format!("{err:#}").contains("0 link(s) made"), "{err:#}");
    assert!(!missing.exists(), "no link after the failed trash step");
    // A link step alone runs.
    let twin = dir.path().join("twin.bin");
    let done = run(&[link(&kept, &twin)], &ScanHandle::new()).unwrap();
    assert!(done.contains("1 link(s) made"), "{done}");
    assert_eq!(std::fs::read(&twin).unwrap(), b"same");
    // Other operations need the library.
    let other = keel_core::Op::Rename {
        path: keel_vfs::VPath::local(&kept),
        new_name: "x".into(),
    };
    assert!(!runs_without_library(&[other]));
}

fn ranks_of(model: &Model) -> std::collections::HashMap<String, usize> {
    let types = model.file_types(false, &|_: &str| None);
    (types.iter().enumerate())
        .flat_map(|(rank, t)| t.extensions.iter().map(move |e| (e.clone(), rank)))
        .collect()
}

/// The chart's tree is the scan: same total, same names, a file's extension as its color
/// key and the rank the file types list gives it, folders neutral.
#[test]
fn the_chart_tree_is_the_scan_with_the_file_types_colors() {
    let (dir, model) = fixture();
    let ranks = ranks_of(&model);
    let tree = super::chart::build(&model.tree, false, true, true, &ranks);
    let top = model.tree.node(keel_vfs::du::TOP);
    assert_eq!(tree.node(0).total, top.size);
    let large = id(&model, dir.path(), "large.bin");
    let n = tree.find(u64::from(large)).expect("large.bin is a tile");
    assert_eq!(tree.node(n).total, 200);
    assert_eq!(tree.node(n).label, "large.bin");
    assert_eq!(tree.key_of(n), "bin");
    let nested = tree
        .find(u64::from(id(&model, dir.path(), "nested")))
        .unwrap();
    assert_eq!(tree.node(nested).total, 31);
    assert!(tree.key_of(nested).starts_with('/'));
    // The biggest type is rank 0 whatever part is shown; folders have no rank.
    let colors = tree.key_ranks(nested);
    assert_eq!(colors[tree.node(n).key as usize], ranks["bin"] as u32);
    assert_eq!(ranks["bin"], 0);
    assert_eq!(colors[tree.node(nested).key as usize], u32::MAX);
    // Sizes on disk are the weights when asked.
    let physical = super::chart::build(&model.tree, true, true, true, &ranks);
    assert_eq!(physical.node(0).total, top.allocated);
}

/// A folder keeps its big children and shows the rest as one "Other" tile; the tile counts
/// toward the folder's total.
#[test]
fn the_chart_tree_keeps_a_folders_big_children_and_pools_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.bin"), vec![0; 4_000_000]).unwrap();
    for i in 0..40 {
        std::fs::write(dir.path().join(format!("tiny{i}.dat")), [0u8; 10]).unwrap();
    }
    let roots = [Root::Path(dir.path().into())];
    let scan = du::scan(&roots, &ScanOptions::default(), &ScanHandle::new()).unwrap();
    let tree = super::chart::build(&scan, false, true, true, &Default::default());
    let top = scan.node(keel_vfs::du::TOP).size;
    assert_eq!(top, 4_000_400);
    assert_eq!(tree.node(0).total, top);
    let labels: Vec<&str> = tree.nodes.iter().map(|n| n.label.as_str()).collect();
    assert!(labels.contains(&"big.bin"));
    assert!(!labels.iter().any(|l| l.starts_with("tiny")), "{labels:?}");
    let other: u64 = (tree.nodes.iter())
        .filter(|n| n.synthetic)
        .map(|n| n.total)
        .sum();
    assert_eq!(other, 400, "what was left out is one tile");
    // The pooled tile stands for its folder: picking it picks the folder.
    let at = tree.nodes.iter().position(|n| n.synthetic).unwrap();
    assert_eq!(
        tree.nodes[at].id,
        tree.nodes[tree.nodes[at].parent.unwrap() as usize].id
    );
}

/// The chart is built on a worker, follows the tree list's cursor (zooming out to show
/// it) and a pick in it is what `Model::reveal` shows in the list.
#[test]
fn the_chart_follows_the_tree_lists_selection() {
    use egui_kittest::Harness;
    let (dir, _) = fixture();
    let theme: crate::theme::Theme = toml::from_str(crate::theme::BUILTIN[0].1).unwrap();
    let mut du = DiskUsage::default();
    du.start(vec![Root::Path(dir.path().into())]);
    type State = (DiskUsage, DuSettings, Vec<Action>);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_state(
            move |ctx, (du, settings, out): &mut State| {
                super::ui::window(ctx, du, settings, &[], &theme, out)
            },
            (du, DuSettings::default(), Vec::new()),
        );
    for _ in 0..500 {
        h.step();
        if h.state().0.chart.tree().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
    let root = h.state().0.model.as_ref().unwrap().tree.roots()[0].node;
    assert_eq!(h.state().0.chart.selected_item(), Some(root));
    h.press_key(egui::Key::ArrowDown);
    h.run_steps(3);
    let large = h.state().0.model.as_ref().unwrap().cursor.unwrap();
    assert_eq!(h.state().0.chart.selected_item(), Some(large));
    // The file's type is outlined in the chart too.
    assert_eq!(
        h.state().0.chart.highlighted(),
        ["bin".to_owned()].as_slice()
    );
}

#[test]
fn export_to_writes_every_list_and_the_report() {
    let (_dir, model) = fixture();
    let out = tempfile::tempdir().unwrap();
    let tree = &model.tree;

    let items = out.path().join("items.csv");
    export_to(tree, ExportKind::Items, &items, false).unwrap();
    let text = std::fs::read_to_string(&items).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].to_ascii_lowercase().contains("path"),
        "a header: {}",
        lines[0]
    );
    // root, nested, deeper and five files at least.
    assert!(lines.len() > 8, "a row per item: {text}");
    assert!(text.contains("other.txt") && text.contains("a.log"));

    let types = out.path().join("types.json");
    export_to(tree, ExportKind::FileTypes, &types, false).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&types).unwrap()).unwrap();
    assert!(json.to_string().contains("bin"));

    let largest = out.path().join("largest.csv");
    export_to(tree, ExportKind::Largest, &largest, false).unwrap();
    let text = std::fs::read_to_string(&largest).unwrap();
    let first = text.lines().nth(1).unwrap();
    assert!(
        first.contains("large.bin"),
        "the biggest file first: {text}"
    );

    let report = out.path().join("report.html");
    export_to(tree, ExportKind::Report, &report, false).unwrap();
    let html = std::fs::read_to_string(&report).unwrap();
    assert!(html.to_ascii_lowercase().starts_with("<!doctype html>"));

    let txt = out.path().join("report.txt");
    assert!(export_to(tree, ExportKind::Report, &txt, false).is_err());
    assert!(!txt.exists());
}

#[test]
fn window_export_runs_off_the_ui_thread() {
    let (_dir, model) = fixture();
    let out = tempfile::tempdir().unwrap();
    let path = out.path().join("disk-usage.csv");
    let mut du = DiskUsage {
        model: Some(model),
        ..Default::default()
    };
    du.export(ExportKind::Items, path.clone(), false);
    assert!(du.is_exporting());
    let ctx = egui::Context::default();
    let settings = DuSettings::default();
    for _ in 0..500 {
        du.poll(&ctx, &settings);
        if du.message.is_some() || du.error.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(du.error, None);
    assert_eq!(du.message.as_deref(), Some("Saved disk-usage.csv"));
    assert!(!du.is_exporting());
    assert!(path.exists());
}

/// Settings → Disk usage edits the same struct: the open window's scan follows it.
#[test]
fn the_window_follows_size_options_set_elsewhere() {
    let (_dir, model) = fixture();
    let theme: crate::theme::Theme = toml::from_str(crate::theme::BUILTIN[0].1).unwrap();
    let mut du = DiskUsage {
        model: Some(model),
        open: true,
        ..Default::default()
    };
    let mut settings = DuSettings {
        physical: true,
        relative: true,
        ..DuSettings::default()
    };
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| {
        super::ui::window(ctx, &mut du, &mut settings, &[], &theme, &mut Vec::new())
    });
    let m = du.model.as_ref().unwrap();
    assert!(m.physical && m.relative);
}

#[test]
fn scan_options_follow_the_settings() {
    // The window scans at low priority by default; `keel du` only with --low-priority.
    let d = DuSettings::default().scan_options();
    assert_eq!(
        d,
        ScanOptions {
            low_priority: true,
            ..ScanOptions::default()
        }
    );
    let s = DuSettings {
        count_hard_links_once: false,
        follow_symlinks: true,
        follow_junctions: true,
        follow_mount_points: true,
        exclude_links: true,
        ..DuSettings::default()
    };
    let o = s.scan_options();
    assert!(!o.count_hard_links_once);
    assert!(o.follow_symlinks && o.follow_junctions && o.follow_mount_points);
    assert!(o.exclude_reparse_points);
    assert_eq!(o.filters, d.filters);
    assert_eq!(
        (o.threads, o.free_and_unknown),
        (d.threads, d.free_and_unknown)
    );
}

#[test]
fn older_settings_without_scan_options_keep_the_defaults() {
    let s: DuSettings = toml::from_str("layout = \"lists_only\"\ngrid = true\n").unwrap();
    assert!(s.grid);
    assert!(s.count_hard_links_once);
    assert!(!(s.follow_symlinks || s.follow_junctions || s.follow_mount_points));
    assert!(!s.exclude_links);
    assert!(s.low_priority);
}

/// The window scans with Settings → Disk usage's options, taken in by `poll`.
#[cfg(unix)]
#[test]
fn window_scan_follows_links_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(dir.path().join("elsewhere")).unwrap();
    std::fs::write(dir.path().join("elsewhere/big.bin"), vec![0; 5000]).unwrap();
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), root.join("link")).unwrap();
    let size = |follow: bool| {
        let settings = DuSettings {
            follow_symlinks: follow,
            ..DuSettings::default()
        };
        let ctx = egui::Context::default();
        let mut du = DiskUsage::default();
        du.poll(&ctx, &settings);
        du.start(vec![Root::Path(root.clone())]);
        for _ in 0..500 {
            du.poll(&ctx, &settings);
            if du.model.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let model = du.model.as_ref().expect("scan finished");
        model.tree.node(model.tree.roots()[0].node).size
    };
    assert!(size(true) >= 5000);
    assert!(size(false) < 5000);
}

/// A name pattern is matched against a bare entry name, so one naming a path is refused.
#[test]
fn a_name_pattern_with_a_path_separator_is_refused() {
    crate::i18n::set("en");
    let filters = |names: &str| {
        DuSettings {
            exclude_names: names.into(),
            ..DuSettings::default()
        }
        .scan_filters()
    };
    for bad in ["node_modules/", "a/b"] {
        let e = filters(&format!("*.tmp; {bad}")).unwrap_err();
        assert!(e.contains(&format!("\"{bad}\"")), "{e}");
    }
    let f = filters("node_modules, *.tmp").unwrap();
    assert_eq!(f.exclude_names, ["node_modules", "*.tmp"]);
}

/// A start refused for a bad filter shows the error, keeps the drive choice and scans
/// nothing.
#[test]
fn a_refused_start_keeps_the_drive_picker() {
    crate::i18n::set("en");
    let (dir, _) = fixture();
    let ctx = egui::Context::default();
    let settings = DuSettings {
        min_size: "lots".into(),
        ..DuSettings::default()
    };
    let mut du = DiskUsage::default();
    du.command(DuCmd::Open, &[]);
    du.poll(&ctx, &settings);
    du.start(vec![Root::Path(dir.path().into())]);
    assert!(du.picker.is_some());
    assert!(du.error.as_deref().is_some_and(|e| e.contains("lots")));
    assert!(du.scanning().is_none() && du.model.is_none());
}

/// Fixing a filter clears the error it raised, but not an error from elsewhere.
#[test]
fn fixing_a_filter_clears_its_error() {
    crate::i18n::set("en");
    let ctx = egui::Context::default();
    let mut settings = DuSettings {
        min_size: "lots".into(),
        ..DuSettings::default()
    };
    let mut du = DiskUsage::default();
    du.poll(&ctx, &settings);
    du.start(vec![Root::Path("/nowhere".into())]);
    assert!(du.error.is_some());
    settings.min_size = "1MB".into();
    du.poll(&ctx, &settings);
    assert!(du.error.is_none());

    settings.min_size = "lots".into();
    du.poll(&ctx, &settings);
    du.error = Some("The scan stopped".into());
    settings.min_size.clear();
    du.poll(&ctx, &settings);
    assert_eq!(du.error.as_deref(), Some("The scan stopped"));
}

/// Polls until the window's scan or refresh is done.
fn wait(du: &mut DiskUsage) {
    let (ctx, settings) = (egui::Context::default(), DuSettings::default());
    for _ in 0..500 {
        du.poll(&ctx, &settings);
        if du.scanning().is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the scan did not finish");
}

/// The window with the fixture scanned and the cursor on `rel`.
fn scanned_at(dir: &Path, rel: &str) -> DiskUsage {
    let mut du = DiskUsage::default();
    du.start(vec![Root::Path(dir.into())]);
    wait(&mut du);
    let m = du.model.as_mut().expect("scan finished");
    let at = id(m, dir, rel);
    m.reveal(at);
    du
}

#[test]
fn refresh_selected_updates_a_folder_and_its_parents() {
    let (dir, _) = fixture();
    let mut du = scanned_at(dir.path(), "nested");
    let size = |du: &DiskUsage, rel: Option<&str>| {
        let m = du.model.as_ref().unwrap();
        let at = rel.map_or(m.tree.roots()[0].node, |r| id(m, dir.path(), r));
        m.tree.node(at).size
    };
    let (sub, top) = (size(&du, Some("nested")), size(&du, None));
    let old_generation = du.generation;
    let m = du.model.as_mut().unwrap();
    m.toggle(id(m, dir.path(), "nested"));
    std::fs::write(dir.path().join("nested/big.bin"), vec![0; 1 << 20]).unwrap();
    du.refresh_selected();
    assert!(du.scanning().is_some(), "runs as a scan does (Stop, Pause)");
    assert!(du.model.is_some(), "the old tree stays shown");
    wait(&mut du);
    assert_eq!(du.error, None);
    assert_eq!(size(&du, Some("nested")), sub + (1 << 20));
    assert_eq!(size(&du, None), top + (1 << 20));
    let m = du.model.as_ref().unwrap();
    assert_eq!(m.cursor, Some(id(m, dir.path(), "nested")));
    assert!(m
        .rows
        .iter()
        .any(|r| r.0 == id(m, dir.path(), "nested/big.bin")));
    assert!(du.generation > old_generation, "old metadata is dropped");
    assert_eq!(du.roots, vec![Root::Path(dir.path().into())]);
}

#[test]
fn refresh_of_a_removed_folder_moves_the_cursor_to_its_parent() {
    let (dir, _) = fixture();
    let mut du = scanned_at(dir.path(), "nested/deeper");
    std::fs::remove_dir_all(dir.path().join("nested/deeper")).unwrap();
    du.refresh_selected();
    wait(&mut du);
    assert_eq!(du.error, None);
    let m = du.model.as_ref().unwrap();
    assert!(m.tree.find(&dir.path().join("nested/deeper")).is_none());
    assert_eq!(m.cursor, Some(id(m, dir.path(), "nested")));
    assert_eq!(m.tree.node(id(m, dir.path(), "nested")).size, 30);
}

#[test]
fn refresh_compaction_keeps_open_folders() {
    let (dir, _) = fixture();
    std::fs::create_dir_all(dir.path().join("side/inner")).unwrap();
    std::fs::write(dir.path().join("side/inner/s.txt"), b"x").unwrap();
    let mut du = scanned_at(dir.path(), "side");
    // side's items get new ids at the end of the arena.
    du.refresh_selected();
    wait(&mut du);
    let m = du.model.as_mut().unwrap();
    let inner = id(m, dir.path(), "side/inner");
    m.toggle(id(m, dir.path(), "side"));
    m.toggle(inner);
    let nested = id(m, dir.path(), "nested");
    m.reveal(nested);
    let mut compacted = false;
    for _ in 0..20 {
        du.refresh_selected();
        wait(&mut du);
        assert_eq!(du.error, None);
        let t = &du.model.as_ref().unwrap().tree;
        if t.dead_count() == 0 {
            compacted = true;
            break;
        }
    }
    assert!(compacted, "refreshes compact a sparse tree");
    let m = du.model.as_ref().unwrap();
    let now = id(m, dir.path(), "side/inner");
    assert_ne!(now, inner, "the compaction moved it");
    assert!(m.expanded.contains(&now));
    assert!(m.expanded.iter().all(|&e| m.tree.node(e).is_container()));
    assert!(m
        .rows
        .iter()
        .any(|r| r.0 == id(m, dir.path(), "side/inner/s.txt")));
    assert_eq!(m.cursor, Some(id(m, dir.path(), "nested")));
}

#[test]
fn refresh_is_ignored_while_a_scan_runs() {
    let (dir, _) = fixture();
    let mut du = scanned_at(dir.path(), "nested");
    du.rescan();
    assert_eq!(du.refresh_target(), None);
    du.refresh_selected();
    assert!(du.scan.as_ref().is_some_and(|s| s.refresh.is_none()));
    wait(&mut du);
    assert!(du.refresh_target().is_some());
}

#[test]
fn a_stopped_refresh_keeps_the_shown_scan() {
    crate::i18n::set("en");
    let (dir, _) = fixture();
    let mut du = scanned_at(dir.path(), "nested");
    let before = du.model.as_ref().map(|m| Arc::clone(&m.tree));
    du.refresh_selected();
    du.cancel();
    wait(&mut du);
    let m = du.model.as_ref().unwrap();
    assert!(Arc::ptr_eq(&m.tree, before.as_ref().unwrap()));
    assert_eq!(
        du.error.as_deref(),
        Some("The refresh was stopped; the scan shown is unchanged")
    );
}

#[test]
fn refresh_selected_has_a_spanish_label() {
    crate::i18n::set("es");
    assert_eq!(
        crate::i18n::tr("disk_usage.refresh_selected"),
        "Actualizar la selección"
    );
    assert_ne!(
        crate::i18n::tr("disk_usage.refresh_selected_tip"),
        "Scan only the selected folder or file again (F5)"
    );
    crate::i18n::set("en");
}

#[test]
fn leave_out_appends_a_folder_once() {
    use super::with_left_out;
    assert_eq!(with_left_out("", Path::new("/a")), Ok(Some("/a".into())));
    assert_eq!(
        with_left_out("/a", Path::new("/b")),
        Ok(Some("/a\n/b".into()))
    );
    assert_eq!(
        with_left_out("/a\n", Path::new("/b")),
        Ok(Some("/a\n/b".into()))
    );
    assert_eq!(with_left_out("/a\n/b", Path::new("/a")), Ok(None));
    assert_eq!(with_left_out(" /b ; /a/ ", Path::new("/a")), Ok(None));
    if cfg!(any(windows, target_os = "macos")) {
        assert_eq!(with_left_out("/A", Path::new("/a")), Ok(None));
    } else {
        assert_eq!(
            with_left_out("/A", Path::new("/a")),
            Ok(Some("/A\n/a".into()))
        );
    }
    let home = directories::BaseDirs::new().unwrap().home_dir().to_owned();
    assert_eq!(with_left_out("~/x", &home.join("x")), Ok(None));
}

#[test]
fn leave_out_refuses_a_path_with_a_separator_character() {
    use super::with_left_out;
    assert_eq!(with_left_out("/a", Path::new("/b;c")), Err(()));
    assert_eq!(with_left_out("", Path::new("/b\nc")), Err(()));
}

/// Right-clicking a folder row leaves it out of the next scans; the scan root has no such
/// item.
#[test]
fn the_row_menu_leaves_a_folder_out() {
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    let (dir, _) = fixture();
    let theme: crate::theme::Theme = toml::from_str(crate::theme::BUILTIN[0].1).unwrap();
    let mut du = DiskUsage::default();
    du.start(vec![Root::Path(dir.path().into())]);
    type State = (DiskUsage, DuSettings, Vec<Action>);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_state(
            move |ctx, (du, settings, out): &mut State| {
                super::ui::window(ctx, du, settings, &[], &theme, out)
            },
            (du, DuSettings::default(), Vec::new()),
        );
    for _ in 0..500 {
        h.step();
        if h.state().0.model.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
    let right_click = |h: &mut Harness<State>, label: &str| {
        let b = h.get_by_label(label).raw_bounds().expect("bounds");
        let at = egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
        h.input_mut().events.push(egui::Event::PointerMoved(at));
        h.step();
        for pressed in [true, false] {
            h.input_mut().events.push(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            h.step();
        }
        h.run_steps(2);
    };
    let item = "Leave this folder out of scans";
    let m = h.state().0.model.as_ref().unwrap();
    let root = m.tree.node(m.tree.roots()[0].node).name.to_string();
    right_click(&mut h, &root);
    h.get_by_label("Show in Keel");
    assert!(
        h.query_by_label(item).is_none(),
        "the scan root has no leave-out item"
    );
    // Esc would close the window; the next right-click replaces the menu.
    right_click(&mut h, "nested");
    h.get_by_label(item).click();
    h.run_steps(2);
    let nested = dir.path().join("nested");
    let leave_out = Action::DiskUsage(DuCmd::LeaveOut(nested.clone()));
    let actions = std::mem::take(&mut h.state_mut().2);
    assert!(actions.contains(&leave_out), "{actions:?}");
    // The app's handler adds it to Settings → Disk usage.
    let mut st = crate::state::AppState::new(
        egui::Context::default(),
        Arc::new(keel_vfs::Router::new()),
        keel_vfs::VPath::local(dir.path()),
    );
    st.settings.disk_usage.exclude_paths.clear();
    st.run(0, leave_out);
    let s = &st.settings.disk_usage;
    assert_eq!(s.exclude_paths, nested.display().to_string());
    assert_eq!(s.scan_filters().unwrap().exclude_paths, [nested]);
}
