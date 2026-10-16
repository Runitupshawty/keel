//! Sync folders… (Backlog 8, first slice in the window): previews the active pane's folder
//! (SRC) against the other pane's (DST) on a worker thread, then runs the plan the user saw
//! as a cancellable job, through `keel_vfs::folder_sync` as `keel folder-sync` does.

use crate::i18n::tr;
use crate::keys::Action;
use crate::state::Msg;
use crossbeam_channel::Sender;
use humansize::{format_size, DECIMAL};
use keel_vfs::folder_sync::{self, Applied, Mode, Preview, Step};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Rows the step list shows; the rest are counted on one line.
pub const MAX_ROWS: usize = 1000;

/// Preview request ids, unique for the whole app: a closed dialog's late answer never
/// matches a newer dialog's request.
static NEXT_REQ: AtomicU64 = AtomicU64::new(1);

/// A finished preview with its totals, counted once when it arrives (not every frame).
pub struct Ready {
    pub plan: Arc<Preview>,
    pub totals: Totals,
    pub work: bool,
}

impl Ready {
    pub fn new(plan: Preview) -> Self {
        Self {
            totals: totals(&plan),
            work: has_work(&plan),
            plan: Arc::new(plan),
        }
    }
}

pub struct SyncDialog {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub mode: Mode,
    pub exclude: String,
    /// Compare contents: also read files whose size and time match (the CLI's `--checksum`).
    pub checksum: bool,
    /// The newest preview asked for: older answers are dropped.
    req: u64,
    /// The running preview's cancel flag.
    running: Option<Arc<AtomicBool>>,
    pub preview: Option<Result<Ready, String>>,
    /// Mirror or archive: Sync was pressed once and asks about the Trash.
    pub confirm: bool,
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Drop for SyncDialog {
    fn drop(&mut self) {
        self.clear();
    }
}

impl SyncDialog {
    pub fn new(src: PathBuf, dst: PathBuf, tx: Sender<Msg>, ctx: egui::Context) -> Self {
        Self {
            src,
            dst,
            mode: Mode::Copy,
            exclude: String::new(),
            checksum: false,
            req: NEXT_REQ.fetch_add(1, Ordering::Relaxed),
            running: None,
            preview: None,
            confirm: false,
            tx,
            ctx,
        }
    }

    /// Forgets the preview (and stops one running), so Sync never runs a stale plan.
    pub fn clear(&mut self) {
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.preview = None;
        self.confirm = false;
        self.req = NEXT_REQ.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            self.clear();
        }
    }

    pub fn set_checksum(&mut self, checksum: bool) {
        if self.checksum != checksum {
            self.checksum = checksum;
            self.clear();
        }
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.src, &mut self.dst);
        self.clear();
    }

    /// Starts a preview on a worker thread; its answer comes back as `Msg::FolderSync`.
    pub fn start_preview(&mut self) {
        self.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some(cancel.clone());
        let (req, mode, tx, ctx) = (self.req, self.mode, self.tx.clone(), self.ctx.clone());
        let (src, dst, exclude) = (self.src.clone(), self.dst.clone(), self.exclude.clone());
        let checksum = self.checksum;
        let started = crate::worker::spawn("keel-sync-preview", move || {
            let result = preview(&src, &dst, mode, &exclude, checksum, &cancel);
            crate::worker::send(&tx, &ctx, Msg::FolderSync { req, result });
        });
        if !started {
            self.running = None;
            self.preview = Some(Err(tr("folder_sync.no_thread").to_owned()));
        }
    }

    /// A preview's answer; one for an older request is dropped.
    pub fn answered(&mut self, req: u64, result: Result<Preview, String>) {
        if req == self.req && self.running.is_some() {
            self.running = None;
            self.preview = Some(result.map(Ready::new));
        }
    }

    fn ready(&self) -> Option<&Ready> {
        self.preview.as_ref()?.as_ref().ok()
    }

    /// The Sync button: the job's action, or (mirror with deletes or archive with source
    /// files to move, first press) the Trash question.
    pub fn sync(&mut self) -> Option<Action> {
        let r = self.ready().filter(|r| r.work)?;
        let p = r.plan.clone();
        let trashes = match self.mode {
            Mode::Mirror => r.totals.delete,
            Mode::Archive => r.totals.archive,
            _ => 0,
        };
        if trashes > 0 && !self.confirm {
            self.confirm = true;
            return None;
        }
        Some(Action::SyncFoldersRun {
            src: self.src.clone(),
            dst: self.dst.clone(),
            mode: self.mode,
            preview: p,
        })
    }
}

/// What the preview worker runs: `exclude` holds name patterns split on spaces or commas;
/// `checksum` also compares the contents of files whose size and time match.
pub fn preview(
    src: &Path,
    dst: &Path,
    mode: Mode,
    exclude: &str,
    checksum: bool,
    cancel: &AtomicBool,
) -> Result<Preview, String> {
    let exclude: Vec<String> = (exclude.split([' ', ',']))
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect();
    folder_sync::preview_checked(src, dst, mode, &exclude, checksum, cancel)
        .map_err(|e| format!("{e:#}"))
}

/// What the job runs: the preview the user saw; mirror deletes and archived source files
/// go to the Trash.
pub fn run(
    src: &Path,
    dst: &Path,
    mode: Mode,
    preview: &Preview,
    cancel: &AtomicBool,
) -> anyhow::Result<Applied> {
    match mode {
        Mode::Copy => folder_sync::apply(src, dst, preview, cancel),
        Mode::Mirror => folder_sync::apply_with(src, dst, preview, cancel, &|p| {
            keel_vfs::local::trash_local(p).map(|_| ())
        }),
        Mode::TwoWay => folder_sync::apply_two_way(src, dst, preview, cancel),
        Mode::Archive => folder_sync::apply_archive(src, dst, preview, cancel, &|p| {
            keel_vfs::local::trash_local(p).map(|_| ())
        }),
    }
}

/// The job's toast (English: made on the job's thread, like the other job messages).
pub fn summary(a: &Applied) -> String {
    let mut text = format!(
        "Synced: {} copied, {} updated, {} folders made, {} moved to the Trash ({} written)",
        a.copied,
        a.updated,
        a.folders,
        a.deleted,
        format_size(a.bytes, DECIMAL)
    );
    if a.archived > 0 {
        text.push_str(&format!(", {} source files moved to the Trash", a.archived));
    }
    if let Some(first) = a.failed.first() {
        text.push_str(&format!(
            "; {} failed, first: {}: {}",
            a.failed.len(),
            first.rel.display(),
            first.error
        ));
    }
    text
}

#[derive(Debug, Default, PartialEq)]
pub struct Totals {
    pub copy: usize,
    pub update: usize,
    pub delete: usize,
    pub archive: usize,
    pub back: usize,
    pub skip: usize,
}

pub fn totals(p: &Preview) -> Totals {
    let mut t = Totals::default();
    for s in &p.steps {
        match s {
            Step::Copy { .. } => t.copy += 1,
            Step::Update { .. } => t.update += 1,
            Step::Delete { .. } => t.delete += 1,
            Step::Archive { .. } => t.archive += 1,
            Step::CopyBack { .. } | Step::UpdateBack { .. } => t.back += 1,
            Step::KeepNewer { .. } | Step::Skip { .. } => t.skip += 1,
            Step::MakeFolder { .. } | Step::MakeFolderBack { .. } => {}
        }
    }
    t
}

fn has_work(p: &Preview) -> bool {
    (p.steps.iter()).any(|s| !matches!(s, Step::KeepNewer { .. } | Step::Skip { .. }))
}

/// The rows the list shows and how many more there are.
pub fn rows(p: &Preview) -> (&[Step], usize) {
    let n = p.steps.len().min(MAX_ROWS);
    (&p.steps[..n], p.steps.len() - n)
}

fn kind(s: &Step) -> &'static str {
    tr(match s {
        Step::Copy { .. } => "folder_sync.step_copy",
        Step::Update { .. } => "folder_sync.step_update",
        Step::MakeFolder { .. } => "folder_sync.step_mkdir",
        Step::Delete { .. } => "folder_sync.step_trash",
        Step::Archive { .. } => "folder_sync.step_archive",
        Step::KeepNewer { .. } => "folder_sync.step_keep_newer",
        Step::Skip { .. } => "folder_sync.step_skip",
        Step::CopyBack { .. } => "folder_sync.step_copy_back",
        Step::UpdateBack { .. } => "folder_sync.step_update_back",
        Step::MakeFolderBack { .. } => "folder_sync.step_mkdir_back",
    })
}

pub fn ui(ui: &mut egui::Ui, d: &mut SyncDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("folder_sync.title"));
    egui::Grid::new("keel-sync-paths")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label(tr("folder_sync.from"));
            ui.label(d.src.display().to_string());
            ui.end_row();
            ui.label(tr("folder_sync.to"));
            ui.label(d.dst.display().to_string());
            ui.end_row();
        });
    if ui.button(tr("folder_sync.swap")).clicked() {
        d.swap();
    }
    ui.add_space(4.0);
    for (mode, key) in [
        (Mode::Copy, "folder_sync.mode_copy"),
        (Mode::Mirror, "folder_sync.mode_mirror"),
        (Mode::TwoWay, "folder_sync.mode_two_way"),
        (Mode::Archive, "folder_sync.mode_archive"),
    ] {
        if ui.radio(d.mode == mode, tr(key)).clicked() {
            d.set_mode(mode);
        }
    }
    ui.horizontal(|ui| {
        ui.label(tr("folder_sync.exclude"));
        let r = ui.add(
            egui::TextEdit::singleline(&mut d.exclude).hint_text(tr("folder_sync.exclude_hint")),
        );
        if r.changed() {
            d.clear();
        }
    });
    let mut checksum = d.checksum;
    if ui
        .checkbox(&mut checksum, tr("folder_sync.checksum"))
        .on_hover_text(tr("folder_sync.checksum_hover"))
        .changed()
    {
        d.set_checksum(checksum);
    }
    ui.add_space(6.0);
    if d.running.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(tr("folder_sync.previewing"));
            if ui.button(tr("folder_sync.cancel")).clicked() {
                d.clear();
            }
        });
    } else if let Some(Err(e)) = &d.preview {
        ui.colored_label(ui.visuals().error_fg_color, e.as_str());
    } else if let Some(Ready {
        plan: p, totals: t, ..
    }) = d.ready()
    {
        let text = tr("folder_sync.totals")
            .replace("{copy}", &t.copy.to_string())
            .replace("{bytes}", &format_size(p.copy_bytes, DECIMAL))
            .replace("{update}", &t.update.to_string())
            .replace("{delete}", &t.delete.to_string())
            .replace("{archive}", &t.archive.to_string())
            .replace("{back}", &t.back.to_string())
            .replace("{skip}", &t.skip.to_string());
        ui.label(text);
        let (shown, more) = rows(p);
        let height = ui.text_style_height(&egui::TextStyle::Body);
        egui::ScrollArea::vertical()
            .max_height(240.0)
            .auto_shrink([false, true])
            .show_rows(ui, height, shown.len(), |ui, range| {
                for s in &shown[range] {
                    ui.label(format!("{}  {}", kind(s), s.rel().display()));
                }
            });
        if more > 0 {
            ui.weak(tr("folder_sync.more").replace("{n}", &more.to_string()));
        }
        if d.confirm {
            let (key, n) = if d.mode == Mode::Archive {
                ("folder_sync.confirm_archive", t.archive)
            } else {
                ("folder_sync.confirm_trash", t.delete)
            };
            ui.strong(tr(key).replace("{n}", &n.to_string()));
        }
    }
    ui.add_space(8.0);
    let mut out = None;
    ui.horizontal(|ui| {
        let idle = d.running.is_none();
        let go = ui.add_enabled(idle, egui::Button::new(tr("folder_sync.preview")));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            d.start_preview();
        }
        let ready = idle && d.ready().is_some_and(|r| r.work);
        let label = tr(if d.confirm {
            "folder_sync.move_to_trash"
        } else {
            "folder_sync.sync"
        });
        if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
            out = d.sync();
        }
        *cancel |= ui.button(tr("folder_sync.close")).clicked();
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::Jobs;
    use std::time::Duration;

    fn dialog(src: &Path, dst: &Path) -> SyncDialog {
        let (tx, _rx) = crossbeam_channel::unbounded();
        SyncDialog::new(src.into(), dst.into(), tx, egui::Context::default())
    }

    fn copy_step(rel: &str) -> Step {
        Step::Copy {
            rel: rel.into(),
            bytes: 1,
        }
    }

    #[test]
    fn sync_folders_needs_two_local_panes() {
        use crate::state::AppState;
        let dir = tempfile::tempdir().unwrap();
        let router = Arc::new(keel_vfs::Router::new());
        let here = keel_vfs::VPath::local(dir.path());
        let mut state = AppState::new(egui::Context::default(), router, here);
        state.dual = false;
        state.run(0, Action::SyncFolders);
        assert!(state.dialog.is_none());
        assert_eq!(state.toasts.list.len(), 1);
        assert_eq!(state.toasts.list[0].text, tr("folder_sync.two_local_panes"));
    }

    #[test]
    fn compare_contents_finds_a_same_size_same_time_file_that_differs() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let when = std::time::SystemTime::now() - Duration::from_secs(100);
        for (dir, body) in [(&src, "aaaa"), (&dst, "bbbb")] {
            std::fs::write(dir.path().join("a.txt"), body).unwrap();
            let f = std::fs::File::options()
                .write(true)
                .open(dir.path().join("a.txt"));
            f.unwrap().set_modified(when).unwrap();
        }
        let no = AtomicBool::new(false);
        let plain = preview(src.path(), dst.path(), Mode::Copy, "", false, &no).unwrap();
        assert!(plain.steps.is_empty(), "{:?}", plain.steps);
        let p = preview(src.path(), dst.path(), Mode::Copy, "", true, &no).unwrap();
        assert!(
            matches!(&p.steps[..], [Step::Update { rel, .. }] if rel == Path::new("a.txt")),
            "{:?}",
            p.steps
        );
    }

    #[test]
    fn toggling_compare_contents_drops_the_preview() {
        let mut d = dialog(Path::new("/a"), Path::new("/b"));
        d.preview = Some(Ok(Ready::new(Preview {
            steps: vec![copy_step("x")],
            ..Preview::default()
        })));
        d.set_checksum(true);
        assert!(d.checksum);
        assert!(d.preview.is_none());
        assert!(d.sync().is_none(), "no stale plan runs");
    }

    #[test]
    fn changing_the_mode_clears_the_preview() {
        let mut d = dialog(Path::new("/a"), Path::new("/b"));
        d.preview = Some(Ok(Ready::new(Preview {
            steps: vec![copy_step("x")],
            ..Preview::default()
        })));
        let old = d.req;
        d.set_mode(Mode::Mirror);
        assert!(d.preview.is_none());
        assert!(d.sync().is_none(), "no stale plan runs");
        // An answer for the old request is dropped.
        d.answered(old, Ok(Preview::default()));
        assert!(d.preview.is_none());
        d.preview = Some(Ok(Ready::new(Preview::default())));
        d.swap();
        assert!(d.preview.is_none());
    }

    /// A request as start_preview makes it, without the worker thread.
    fn request(d: &mut SyncDialog) {
        d.clear();
        d.running = Some(Arc::default());
    }

    #[test]
    fn answers_for_another_dialog_are_dropped() {
        let mut a = dialog(Path::new("/a"), Path::new("/b"));
        let mut b = dialog(Path::new("/c"), Path::new("/d"));
        request(&mut a);
        request(&mut b);
        assert_ne!(a.req, b.req);
        let plan = Preview {
            steps: vec![copy_step("x")],
            ..Preview::default()
        };
        b.answered(a.req, Ok(plan));
        assert!(b.preview.is_none(), "A's plan never lands in B");
        assert!(b.running.is_some(), "B still waits for its own answer");
    }

    #[test]
    fn totals_are_kept_with_the_answer() {
        let mut d = dialog(Path::new("/a"), Path::new("/b"));
        request(&mut d);
        let p = Preview {
            steps: vec![
                copy_step("x"),
                copy_step("y"),
                Step::Delete {
                    rel: "old".into(),
                    folder: false,
                },
            ],
            ..Preview::default()
        };
        let want = totals(&p);
        d.answered(d.req, Ok(p));
        let r = d.ready().expect("answer kept");
        assert_eq!(r.totals, want);
        assert_eq!((r.totals.copy, r.totals.delete), (2, 1));
        assert!(r.work);
        d.clear();
        assert!(d.preview.is_none(), "totals go with the preview");
    }

    #[test]
    fn a_copy_sync_runs_as_a_job_and_copies_the_new_file() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(src.path().join("new.txt"), "hello").unwrap();
        std::fs::write(src.path().join("skip.tmp"), "no").unwrap();
        let no = AtomicBool::new(false);
        let p = preview(src.path(), dst.path(), Mode::Copy, "*.tmp, x", false, &no).unwrap();
        let mut d = dialog(src.path(), dst.path());
        d.preview = Some(Ok(Ready::new(p)));
        let Some(Action::SyncFoldersRun {
            src: s,
            dst: t,
            mode,
            preview,
        }) = d.sync()
        else {
            panic!("a copy with work syncs without asking");
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut jobs = Jobs::new(egui::Context::default());
        let id = jobs.folder_sync(s, t, mode, preview, tx);
        let mut note = None;
        loop {
            match rx
                .recv_timeout(Duration::from_secs(10))
                .expect("job answers")
            {
                Msg::Note(text) => note = Some(text),
                Msg::JobDone { id: got, result } => {
                    assert_eq!(got, id);
                    result.expect("sync ok");
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(std::fs::read(dst.path().join("new.txt")).unwrap(), b"hello");
        assert!(!dst.path().join("skip.tmp").exists(), "excluded");
        assert!(note.unwrap().contains("1 copied"));
    }

    #[test]
    fn step_list_is_capped_at_1000_rows() {
        let p = Preview {
            steps: (0..1500).map(|i| copy_step(&format!("f{i}"))).collect(),
            ..Preview::default()
        };
        let (shown, more) = rows(&p);
        assert_eq!((shown.len(), more), (1000, 500));
        let small = Preview {
            steps: vec![copy_step("x")],
            ..Preview::default()
        };
        assert_eq!(rows(&small).1, 0);
    }

    #[test]
    fn mirror_sync_asks_before_trashing() {
        let mut d = dialog(Path::new("/a"), Path::new("/b"));
        d.set_mode(Mode::Mirror);
        d.preview = Some(Ok(Ready::new(Preview {
            steps: vec![Step::Delete {
                rel: "old".into(),
                folder: false,
            }],
            ..Preview::default()
        })));
        assert!(d.sync().is_none(), "asks first");
        assert!(d.confirm);
        assert!(matches!(
            d.sync(),
            Some(Action::SyncFoldersRun {
                mode: Mode::Mirror,
                ..
            })
        ));
        // A preview with nothing to do never syncs.
        d.preview = Some(Ok(Ready::new(Preview {
            steps: vec![Step::KeepNewer { rel: "x".into() }],
            ..Preview::default()
        })));
        assert!(d.sync().is_none());
    }

    #[test]
    fn archive_mode_counts_sources_and_asks_before_trashing() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(src.path().join("a.txt"), "a").unwrap();
        std::fs::write(src.path().join("b.txt"), "b").unwrap();
        let mut d = dialog(src.path(), dst.path());
        d.set_mode(Mode::Archive);
        request(&mut d);
        let no = AtomicBool::new(false);
        let p = preview(src.path(), dst.path(), d.mode, "", false, &no);
        d.answered(d.req, p);
        let t = &d.ready().expect("answer kept").totals;
        assert_eq!((t.copy, t.archive), (2, 2));
        assert!(d.sync().is_none(), "asks first");
        assert!(d.confirm);
        assert!(matches!(
            d.sync(),
            Some(Action::SyncFoldersRun {
                mode: Mode::Archive,
                ..
            })
        ));
    }

    #[test]
    fn archive_summary_names_trashed_sources() {
        let a = Applied {
            archived: 3,
            ..Applied::default()
        };
        assert!(summary(&a).contains("3 source files moved to the Trash"));
        assert!(!summary(&Applied::default()).contains("source files"));
    }
}
