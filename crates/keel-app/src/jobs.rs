//! File operation jobs: copy / move / trash / extract / add to zip on worker threads with
//! progress and cancel, shown in a panel at the bottom of the window.

use crate::clipboard::Clipboard;
use crate::i18n::{items as n_items, tr};
use crate::state::Msg;
use crate::worker::{send, spawn};
use crossbeam_channel::Sender;
use keel_vfs::{Conflict, Progress, Router, VPath};
use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Progress messages are sent at most this often per job.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(50);
/// Finished jobs (not failed ones) leave the panel after this long.
pub const CLEAR_AFTER: Duration = Duration::from_secs(5);

pub struct Job {
    pub id: u64,
    pub title: String,
    pub progress: Progress,
    pub cancel: Arc<AtomicBool>,
    pub done: Option<anyhow::Result<()>>,
    finished: Option<Instant>,
    remote: bool,
    /// Cancelled when the app quits (PDF edits: nothing resumes them, and a killed child's
    /// partial and reserved output are only removed by its job).
    stop_on_exit: bool,
    /// True until the job's thread has returned from its work.
    running: Arc<AtomicBool>,
}

/// The error a job returns when its Cancel flag stopped it.
pub fn is_cancel(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.to_string() == "operation cancelled")
}

impl Job {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Finished and nothing to report: Ok with nothing skipped, or stopped by Cancel.
    /// Real errors and skipped items stay until dismissed.
    fn clears(&self) -> bool {
        match &self.done {
            Some(Ok(())) => self.progress.skipped == 0,
            Some(Err(e)) => is_cancel(e),
            None => false,
        }
    }

    fn fraction(&self) -> f32 {
        let p = &self.progress;
        match (&self.done, p.total_bytes, p.total_items) {
            (Some(Ok(())), ..) => 1.0,
            (_, b, _) if b > 0 => p.done_bytes as f32 / b as f32,
            (_, _, n) if n > 0 => p.done_items as f32 / n as f32,
            _ => 0.0,
        }
    }
}

/// A copy, move or extraction waiting for its conflict policy (local or remote on either
/// side, extraction too).
#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    pub src: Vec<VPath>,
    pub dst: VPath,
    pub mv: bool,
    /// Extract from this archive instead of copying `src` (then empty).
    pub extract: Option<ArchiveSrc>,
}

/// Entries of one archive to extract: `archive` is the archive file (possibly itself
/// inside an archive), `base` the folder inside it they are taken relative to, `entries`
/// normalised inner names (empty = everything under `base`).
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveSrc {
    pub archive: VPath,
    pub base: String,
    pub entries: Vec<String>,
}

impl ArchiveSrc {
    /// The whole archive file `archive`.
    pub fn whole(archive: VPath) -> Self {
        Self {
            archive,
            base: String::new(),
            entries: Vec::new(),
        }
    }

    /// `paths` inside the archive folder `dir` (`x.zip!/sub`); None outside archives.
    pub fn picked(dir: &VPath, paths: &[VPath]) -> Option<Self> {
        let (archive, base) = dir.split_archive()?;
        let entries = paths
            .iter()
            .map(|p| p.split_archive().map(|(_, inner)| inner))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            archive,
            base,
            entries,
        })
    }
}

/// Where a transfer's sources come from.
pub enum Source {
    /// Dropped or dragged paths; `true` = move.
    Paths(Vec<VPath>, bool),
    /// Ctrl+V: resolved against the system clipboard on the planning thread.
    Clipboard(Clipboard),
    /// Extract (Ctrl+V of entries copied inside an archive when `clipboard`, else a
    /// context-menu extract or a drag out of an archive). Clashes are listed from the archive.
    Archive { src: ArchiveSrc, clipboard: bool },
}

pub struct Jobs {
    pub list: Vec<Job>,
    next_id: u64,
    ctx: egui::Context,
    /// Setting: local transfers touching the same drive run one after another.
    pub one_per_drive: bool,
    /// The undo journal's generation, which jobs started now tag what they did with.
    pub undo_generation: u64,
}

impl Jobs {
    pub fn new(ctx: egui::Context) -> Self {
        Self {
            list: Vec::new(),
            next_id: 1,
            ctx,
            one_per_drive: false,
            undo_generation: 0,
        }
    }

    /// Copy or move through `ops::transfer`: local to local takes the OS fast path, anything
    /// involving a remote host streams with staged writes. Extractions go through `extract`.
    /// What a transfer that can be undone did goes to the undo journal when it ends
    /// (`Msg::Undoable`).
    pub fn start(
        &mut self,
        t: Transfer,
        conflict: Conflict,
        router: Arc<Router>,
        tx: Sender<Msg>,
    ) -> u64 {
        if let Some(src) = t.extract {
            return self.extract(src, t.dst, conflict, router, tx);
        }
        let key = if t.mv {
            "jobs.title.move"
        } else {
            "jobs.title.copy"
        };
        let dst = t.dst.display();
        let title = fill(
            tr(key),
            &[("{items}", &n_items(t.src.len())), ("{dst}", &dst)],
        );
        let remote = t.src.iter().chain([&t.dst]).any(crate::remotes::is_network);
        let queue = self.one_per_drive;
        let record = crate::undo::transfer_refusal(&t, conflict).is_none();
        let (utx, uctx, generation) = (tx.clone(), self.ctx.clone(), self.undo_generation);
        let id = self.spawn(title, tx, move |report, cancel| {
            let _drives = if queue {
                let keys = t
                    .src
                    .iter()
                    .chain([&t.dst])
                    .filter_map(volume_key)
                    .collect();
                Some(DriveLock::acquire(keys, report, cancel)?)
            } else {
                None
            };
            if !record {
                return keel_vfs::ops::transfer(
                    &t.src, &t.dst, t.mv, conflict, report, cancel, &router,
                );
            }
            let mut landed = Vec::new();
            let result = keel_vfs::ops::transfer_landed(
                &t.src,
                &t.dst,
                t.mv,
                conflict,
                report,
                cancel,
                &router,
                &mut landed,
            );
            // What was done, also when the job stopped partway.
            let items = crate::undo::landed(&landed, t.mv, crate::undo::stat_fn(&router));
            let op = if t.mv {
                crate::undo::Op::Move
            } else {
                crate::undo::Op::Copy
            };
            send(&utx, &uctx, Msg::Undoable(generation, Ok((op, items))));
            result
        });
        self.mark_remote(id, remote);
        id
    }

    /// Undoes a journal entry (already checked once and confirmed): `undo::run`.
    pub fn undo(&mut self, e: crate::undo::Entry, router: Arc<Router>, tx: Sender<Msg>) -> u64 {
        let n = n_items(e.items.len());
        let title = fill(
            tr("jobs.title.undo"),
            &[("{what}", e.noun()), ("{items}", &n)],
        );
        let remote = e.items.iter().any(|i| crate::remotes::is_network(&i.now));
        let id = self.spawn(title, tx, move |report, cancel| {
            crate::undo::run(&e, &router, report, cancel)
        });
        self.mark_remote(id, remote);
        id
    }

    /// Extracts into `dst`, creating it first (Extract to folder).
    pub fn extract(
        &mut self,
        src: ArchiveSrc,
        dst: VPath,
        conflict: Conflict,
        router: Arc<Router>,
        tx: Sender<Msg>,
    ) -> u64 {
        let title = fill(tr("jobs.title.extract"), &[("{name}", src.archive.name())]);
        let remote = crate::remotes::is_network(&dst);
        let id = self.spawn(title, tx, move |report, cancel| {
            match dst.to_local_path() {
                Some(local) => std::fs::create_dir_all(local)?,
                // Extract to folder on a host: the new folder first.
                None => {
                    let provider = router
                        .provider_for(&dst)
                        .ok_or_else(|| anyhow::anyhow!("no provider for {}", dst.display()))?;
                    if provider.stat(&dst).is_err() {
                        provider.mkdir(&dst)?;
                    }
                }
            }
            keel_vfs::extract_to(
                &src.archive,
                &src.base,
                &src.entries,
                &dst,
                conflict,
                report,
                cancel,
                &router,
            )
        });
        self.mark_remote(id, remote);
        id
    }

    /// Adds `src` to `zip` (created when missing; same-named entries are replaced).
    pub fn add_to_zip(&mut self, zip: PathBuf, src: Vec<PathBuf>, tx: Sender<Msg>) -> u64 {
        let name = zip.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = name.unwrap_or_default();
        let title = fill(tr("jobs.title.add_to_zip"), &[("{name}", &name)]);
        self.spawn(title, tx, move |report, cancel| {
            keel_vfs::ops::add_to_archive(&zip, &src, "", report, cancel)
        })
    }

    /// Task 85: Compress (NTFS)… on local `paths`; the saving arrives as a toast, and the
    /// folders shown are refreshed.
    pub fn compress(&mut self, start: crate::compress_ui::CompressStart, tx: Sender<Msg>) -> u64 {
        let title = match start.what {
            keel_vfs::compress::Action::Compress(alg) => {
                let n = n_items(start.paths.len());
                fill(
                    tr("jobs.title.compress"),
                    &[("{items}", &n), ("{alg}", alg.label())],
                )
            }
            keel_vfs::compress::Action::Uncompress => {
                let n = n_items(start.paths.len());
                fill(tr("jobs.title.uncompress"), &[("{items}", &n)])
            }
        };
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        self.spawn(title, tx, move |report, cancel| {
            let progress = |p: &keel_vfs::compress::Progress| {
                report(Progress {
                    current: p.current.display().to_string(),
                    done_items: p.done as usize,
                    total_items: p.total as usize,
                    ..Progress::default()
                })
            };
            let done = keel_vfs::compress::run(
                &start.paths,
                start.what,
                start.recurse,
                start.files,
                &progress,
                cancel,
            );
            let refresh = |paths: &[PathBuf]| {
                for p in paths {
                    let own = p.is_dir().then_some(p.as_path());
                    for dir in [own, p.parent()].into_iter().flatten() {
                        let dir = VPath::local(dir);
                        send(&ntx, &ctx, Msg::Changed { dir });
                    }
                }
            };
            let r = match done {
                Ok(r) => r,
                Err(e) if e.is::<keel_vfs::compress::Cancelled>() => {
                    refresh(&start.paths);
                    anyhow::bail!("operation cancelled")
                }
                Err(e) => return Err(e),
            };
            refresh(&start.paths);
            send(
                &ntx,
                &ctx,
                Msg::Note(crate::compress_ui::summary(start.what, &r)),
            );
            match r.failed.first() {
                None => Ok(()),
                Some((path, why)) => anyhow::bail!(
                    "{} failed; the first: {}: {why}",
                    items(r.failed_count as usize),
                    path.display()
                ),
            }
        })
    }

    /// Task 85: a confirmed user-defined cleanup (`cleanups::run`); the folders shown are
    /// refreshed after when it says so.
    pub fn cleanup(&mut self, p: crate::cleanups::Prepared, tx: Sender<Msg>) -> u64 {
        let title = fill(tr("jobs.title.cleanup"), &[("{name}", &p.cleanup.title)]);
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        self.spawn(title, tx, move |report, cancel| {
            let result = crate::cleanups::run(&p, report, cancel);
            if p.cleanup.refresh && p.cleanup.wait {
                for dir in &p.refresh {
                    send(&ntx, &ctx, Msg::Changed { dir: dir.clone() });
                }
            }
            result
        })
    }

    /// Restores, permanently deletes or empties the Recycle Bin / Trash (a `trash://` tab).
    pub fn trash_op(&mut self, op: TrashOp, tx: Sender<Msg>) -> u64 {
        let title = match &op {
            TrashOp::Restore(p) | TrashOp::RestoreTo(p, _) => {
                fill(tr("jobs.title.restore"), &[("{items}", &n_items(p.len()))])
            }
            TrashOp::Purge(p) => fill(tr("jobs.title.purge"), &[("{items}", &n_items(p.len()))]),
            TrashOp::Empty => fill(
                tr("jobs.title.empty_trash"),
                &[("{bin}", keel_vfs::trashbin::label())],
            ),
        };
        self.spawn(title, tx, move |_, _| {
            let bin = keel_vfs::TrashProvider;
            match op {
                TrashOp::Restore(p) => bin.restore_paths(&p),
                TrashOp::RestoreTo(p, dst) => bin.restore_to(&p, &dst),
                TrashOp::Purge(p) => bin.purge_paths(&p),
                TrashOp::Empty => bin.empty().map(drop),
            }
        })
    }

    /// Task 46: walks each of `folders` (subfolders of `dir`) for its total; every folder
    /// below one arrives as `Msg::FolderSizes` when that one is done (also after a cancel,
    /// for what was finished). Folders that cannot be read count as empty, and say so.
    pub fn folder_sizes(
        &mut self,
        dir: &VPath,
        folders: Vec<(VPath, Option<std::time::SystemTime>)>,
        router: Arc<Router>,
        tx: Sender<Msg>,
    ) -> u64 {
        let title = fill(tr("jobs.title.sizes"), &[("{dir}", &dir.display())]);
        let remote = crate::remotes::is_network(dir);
        let (out, ctx) = (tx.clone(), self.ctx.clone());
        let id = self.spawn(title, tx, move |report, cancel| {
            let mut p = Progress {
                total_items: folders.len(),
                ..Progress::default()
            };
            let mut unreadable = 0;
            for (folder, mtime) in &folders {
                p.current = folder.name().to_owned();
                report(p.clone());
                let mut found = Vec::new();
                let walked = keel_vfs::sizes::folder_total(
                    &router,
                    folder,
                    *mtime,
                    cancel,
                    &mut |at, t, w| {
                        let total = keel_core::Total {
                            bytes: w.bytes,
                            files: w.files,
                        };
                        found.push((at.clone(), t, total));
                    },
                );
                send(&out, &ctx, Msg::FolderSizes(found));
                match walked {
                    Ok(w) => unreadable += w.unreadable,
                    Err(e) if is_cancel(&e) => return Err(e),
                    Err(_) => unreadable += 1,
                }
                p.done_items += 1;
            }
            report(p);
            anyhow::ensure!(
                unreadable == 0,
                "{} could not be read: the totals count what could",
                folders_text(unreadable)
            );
            Ok(())
        });
        self.mark_remote(id, remote);
        id
    }

    /// Marks job `id` to be cancelled when the app quits; `id` back.
    fn mark_stop_on_exit(&mut self, id: u64) -> u64 {
        if let Some(job) = self.list.iter_mut().find(|j| j.id == id) {
            job.stop_on_exit = true;
        }
        id
    }

    /// Cancels every running stop-on-exit job and waits up to `wait` for them to stop.
    /// Other jobs (copies) are left alone: they checkpoint and resume (Task 29).
    pub fn stop_for_exit(&mut self, wait: Duration) {
        let running: Vec<Arc<AtomicBool>> = self
            .list
            .iter()
            .filter(|j| j.stop_on_exit && j.running.load(Ordering::Acquire))
            .map(|j| {
                j.cancel.store(true, Ordering::Relaxed);
                j.running.clone()
            })
            .collect();
        let until = Instant::now() + wait;
        while running.iter().any(|r| r.load(Ordering::Acquire)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn mark_remote(&mut self, id: u64, remote: bool) {
        if let Some(job) = self.list.iter_mut().find(|j| j.id == id) {
            job.remote = remote;
        }
    }

    /// A job that touched a remote host (its failure is also toasted).
    pub fn is_remote(&self, id: u64) -> bool {
        self.list.iter().any(|j| j.id == id && j.remote)
    }

    /// Sends each path to the OS trash (remote: deletes it; the user confirmed that); stops
    /// at the first failure.
    pub fn delete(&mut self, paths: Vec<VPath>, router: Arc<Router>, tx: Sender<Msg>) -> u64 {
        // Entries of a zip: one rewrite of the archive for all of them, progress by bytes.
        if let Some((archive, _)) = paths.first().and_then(VPath::split_archive) {
            if paths.iter().all(|p| p.split_archive().is_some()) {
                let (n, name) = (n_items(paths.len()), archive.name());
                let title = fill(
                    tr("jobs.title.delete_entries"),
                    &[("{items}", &n), ("{name}", name)],
                );
                return self.spawn(title, tx, move |report, cancel| {
                    keel_vfs::ops::remove_entries(&paths, report, cancel)
                });
            }
        }
        // Task 51: WSL folders have no Recycle Bin; the prompt said this is for good.
        let wsl = crate::wsl::one_distro(&paths).is_some();
        let remote = wsl || paths.first().is_some_and(crate::remotes::is_network);
        let (utx, uctx, generation) = (tx.clone(), self.ctx.clone(), self.undo_generation);
        let (key, did) = if remote {
            ("jobs.title.delete", "deleted")
        } else {
            ("jobs.title.trash", "moved to trash")
        };
        let title = fill(tr(key), &[("{items}", &n_items(paths.len()))]);
        let id = self.spawn(title, tx, move |report, cancel| {
            let mut p = Progress {
                done_bytes: 0,
                total_bytes: 0,
                current: String::new(),
                done_items: 0,
                total_items: paths.len(),
                skipped: 0,
            };
            // Local items go to the trash, and where each went is kept for undo.
            let since = std::time::SystemTime::now();
            let mut trashed = Vec::new();
            let journal = |trashed: &[(VPath, Option<PathBuf>)]| {
                if !trashed.is_empty() {
                    let stat = crate::undo::stat_fn(&router);
                    let items = crate::undo::trashed(trashed, since, stat);
                    let done = items.map(|items| (crate::undo::Op::Trash, items));
                    send(&utx, &uctx, Msg::Undoable(generation, done));
                }
            };
            for path in &paths {
                if cancel.load(Ordering::Relaxed) {
                    journal(&trashed);
                    anyhow::ensure!(p.done_items > 0, "operation cancelled");
                    anyhow::bail!("Cancelled: {} of {} {did}", p.done_items, paths.len());
                }
                p.current = path.display();
                report(p.clone());
                let removed = if wsl {
                    keel_vfs::local::delete_permanently(path)
                } else if path.to_local_path().is_some() {
                    keel_vfs::local::trash(path).map(|kept| trashed.push((path.clone(), kept)))
                } else {
                    router
                        .provider_for(path)
                        .ok_or_else(|| anyhow::anyhow!("no provider for {}", path.display()))
                        .and_then(|provider| provider.remove(path))
                };
                if let Err(e) = removed {
                    journal(&trashed);
                    if p.done_items == 0 {
                        return Err(e);
                    }
                    // "nothing deleted" is about this item only; earlier ones are gone.
                    let why = format!("{e:#}").replace("; nothing deleted", "");
                    anyhow::bail!(
                        "{} of {} {did}; stopped at {}: {why}",
                        p.done_items,
                        paths.len(),
                        path.display()
                    );
                }
                p.done_items += 1;
            }
            journal(&trashed);
            report(p);
            Ok(())
        });
        self.mark_remote(id, remote);
        id
    }

    #[allow(clippy::too_many_arguments)]
    pub fn convert_images(
        &mut self,
        src: Vec<PathBuf>,
        format: crate::image_convert::Format,
        quality: crate::image_convert::JpegQuality,
        turn: crate::image_convert::Turn,
        flip: crate::image_convert::Flip,
        max: Option<u32>,
        crop: crate::image_convert::Crop,
        black_and_white: bool,
        tx: Sender<Msg>,
    ) -> u64 {
        let id = self.spawn(
            fill(
                tr("jobs.title.convert"),
                &[("{items}", &n_items(src.len()))],
            ),
            tx,
            move |report, cancel| {
                crate::image_convert::run(
                    &src,
                    format,
                    quality,
                    turn,
                    flip,
                    max,
                    crop,
                    black_and_white,
                    report,
                    cancel,
                )
                .map(|_| ())
            },
        );
        self.mark_stop_on_exit(id)
    }

    pub fn convert_media(
        &mut self,
        src: Vec<PathBuf>,
        format: crate::video_convert::Format,
        max_height: Option<u32>,
        trim: crate::video_convert::Trim,
        edit: crate::video_convert::Edit,
        tx: Sender<Msg>,
    ) -> u64 {
        self.spawn(
            fill(
                tr("jobs.title.convert"),
                &[("{items}", &n_items(src.len()))],
            ),
            tx,
            move |report, cancel| {
                crate::video_convert::run(&src, format, max_height, trim, edit, report, cancel)
                    .map(drop)
            },
        )
    }

    /// Join clips into one file: a toast names the new file and its folder is refreshed.
    pub fn join_media(&mut self, src: Vec<PathBuf>, tx: Sender<Msg>) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let n = src.len().to_string();
        let note = tr("jobs.note.joined_media").replace("{n}", &n);
        let id = self.spawn(
            fill(
                tr("jobs.title.join_media"),
                &[("{items}", &n_items(src.len()))],
            ),
            tx,
            move |report, cancel| {
                let file = crate::video_join::run(&src, report, cancel)?;
                send(&ntx, &ctx, Msg::Note(note.replace("{file}", &file)));
                if let Some(dir) = src[0].parent() {
                    let dir = VPath::local(dir);
                    send(&ntx, &ctx, Msg::Changed { dir });
                }
                Ok(())
            },
        );
        self.mark_stop_on_exit(id)
    }

    /// Merge PDFs: a toast names the new file and its folder is refreshed.
    pub fn merge_pdfs(&mut self, src: Vec<PathBuf>, name: String, tx: Sender<Msg>) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let n = src.len().to_string();
        let note = tr("jobs.note.merged_pdfs").replace("{n}", &n);
        let id = self.spawn(
            fill(tr("jobs.title.merge_pdfs"), &[("{n}", &n)]),
            tx,
            move |report, cancel| {
                let out = crate::pdf_merge::run(&src, &name, report, cancel)?;
                let file = out.file_name().unwrap_or_default().to_string_lossy();
                let note = note.replace("{file}", &file);
                send(&ntx, &ctx, Msg::Note(note));
                if let Some(dir) = out.parent() {
                    let dir = VPath::local(dir);
                    send(&ntx, &ctx, Msg::Changed { dir });
                }
                Ok(())
            },
        );
        self.mark_stop_on_exit(id)
    }

    /// Make a PDF from images: a toast names the new file and its folder is refreshed.
    pub fn images_to_pdf(&mut self, src: Vec<PathBuf>, name: String, tx: Sender<Msg>) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let n = src.len();
        let key = match n {
            1 => "jobs.note.made_pdf_one",
            _ => "jobs.note.made_pdf",
        };
        let note = tr(key).replace("{n}", &n.to_string());
        let id = self.spawn(
            fill(tr("jobs.title.images_to_pdf"), &[("{items}", &n_items(n))]),
            tx,
            move |report, cancel| {
                let out = crate::pdf_from_images::run(&src, &name, report, cancel)?;
                let file = out.file_name().unwrap_or_default().to_string_lossy();
                let note = note.replace("{file}", &file);
                send(&ntx, &ctx, Msg::Note(note));
                if let Some(dir) = out.parent() {
                    let dir = VPath::local(dir);
                    send(&ntx, &ctx, Msg::Changed { dir });
                }
                Ok(())
            },
        );
        self.mark_stop_on_exit(id)
    }

    /// Split a PDF: a toast names the new folder and the PDF's folder is refreshed.
    pub fn split_pdf(&mut self, src: PathBuf, ranges: Option<String>, tx: Sender<Msg>) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = src.file_name().unwrap_or_default().to_string_lossy();
        let title = fill(tr("jobs.title.split_pdf"), &[("{name}", &name)]);
        let note = tr("jobs.note.split_pdf").replace("{name}", &name);
        let id = self.spawn(title, tx, move |report, cancel| {
            let (folder, count) = crate::pdf_split::run(&src, ranges.as_deref(), report, cancel)?;
            let into = folder.file_name().unwrap_or_default().to_string_lossy();
            let note = fill(&note, &[("{count}", &count.to_string()), ("{into}", &into)]);
            send(&ntx, &ctx, Msg::Note(note));
            if let Some(dir) = folder.parent() {
                let dir = VPath::local(dir);
                send(&ntx, &ctx, Msg::Changed { dir });
            }
            Ok(())
        });
        self.mark_stop_on_exit(id)
    }

    /// Backlog 8: runs the folder sync `preview` the user saw; a toast gives the counts (and
    /// the first failure) and both folders are refreshed.
    pub fn folder_sync(
        &mut self,
        src: PathBuf,
        dst: PathBuf,
        mode: keel_vfs::folder_sync::Mode,
        preview: Arc<keel_vfs::folder_sync::Preview>,
        tx: Sender<Msg>,
    ) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = dst.file_name().unwrap_or_default().to_string_lossy();
        let title = fill(tr("jobs.title.sync"), &[("{name}", &name)]);
        let id = self.spawn(title, tx, move |_report, cancel| {
            let done = crate::folder_sync_ui::run(&src, &dst, mode, &preview, cancel)?;
            let text = crate::folder_sync_ui::summary(&done);
            let msg = match done.failed.is_empty() {
                true => Msg::Note(text),
                false => Msg::Toast(text),
            };
            send(&ntx, &ctx, msg);
            for dir in [&src, &dst] {
                let dir = VPath::local(dir);
                send(&ntx, &ctx, Msg::Changed { dir });
            }
            Ok(())
        });
        self.mark_stop_on_exit(id)
    }

    /// Save a PDF's text as a .txt file: a toast names the new file and the PDF's folder is
    /// refreshed.
    pub fn pdf_text(&mut self, src: PathBuf, pages: Option<String>, tx: Sender<Msg>) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = src.file_name().unwrap_or_default().to_string_lossy();
        let note = tr("jobs.note.pdf_text").to_owned();
        let id = self.spawn(
            fill(tr("jobs.title.pdf_text"), &[("{name}", &name)]),
            tx,
            move |report, cancel| {
                let (out, count) = crate::pdf_text::run(&src, pages.as_deref(), report, cancel)?;
                let into = out.file_name().unwrap_or_default().to_string_lossy();
                let note = fill(&note, &[("{count}", &count.to_string()), ("{into}", &into)]);
                send(&ntx, &ctx, Msg::Note(note));
                if let Some(dir) = out.parent() {
                    let dir = VPath::local(dir);
                    send(&ntx, &ctx, Msg::Changed { dir });
                }
                Ok(())
            },
        );
        self.mark_stop_on_exit(id)
    }

    /// Save a PDF's pages as images: a toast names the new folder and the PDF's folder is
    /// refreshed.
    pub fn pdf_images(
        &mut self,
        src: PathBuf,
        ranges: Option<String>,
        dpi: u32,
        tx: Sender<Msg>,
    ) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = src.file_name().unwrap_or_default().to_string_lossy();
        let note = tr("jobs.note.pdf_images").replace("{name}", &name);
        let id = self.spawn(
            fill(tr("jobs.title.pdf_images"), &[("{name}", &name)]),
            tx,
            move |report, cancel| {
                let (folder, count) =
                    crate::pdf_images::run(&src, ranges.as_deref(), dpi, report, cancel)?;
                let into = folder.file_name().unwrap_or_default().to_string_lossy();
                let note = fill(&note, &[("{count}", &count.to_string()), ("{into}", &into)]);
                send(&ntx, &ctx, Msg::Note(note));
                if let Some(dir) = folder.parent() {
                    let dir = VPath::local(dir);
                    send(&ntx, &ctx, Msg::Changed { dir });
                }
                Ok(())
            },
        );
        self.mark_stop_on_exit(id)
    }

    /// Rotate or remove a PDF's pages: a toast names the new file and its folder is refreshed.
    pub fn pdf_pages(
        &mut self,
        src: PathBuf,
        op: crate::pdf_pages::PageOp,
        pages: Option<String>,
        tx: Sender<Msg>,
    ) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = src.file_name().unwrap_or_default().to_string_lossy();
        let (title, note) = page_op_text(&op, &name);
        let id = self.spawn(title, tx, move |report, cancel| {
            let (out, count) = crate::pdf_pages::run(&src, op, pages.as_deref(), report, cancel)?;
            let name = out.file_name().unwrap_or_default().to_string_lossy();
            let note = fill(&note, &[("{count}", &count.to_string()), ("{name}", &name)]);
            send(&ntx, &ctx, Msg::Note(note));
            if let Some(dir) = out.parent() {
                let dir = VPath::local(dir);
                send(&ntx, &ctx, Msg::Changed { dir });
            }
            Ok(())
        });
        self.mark_stop_on_exit(id)
    }

    /// Insert another PDF's pages into a copy of `base`: a toast names the new file and its
    /// folder is refreshed.
    pub fn pdf_insert(
        &mut self,
        base: PathBuf,
        from: PathBuf,
        at: u32,
        pages: Option<String>,
        tx: Sender<Msg>,
    ) -> u64 {
        let (ntx, ctx) = (tx.clone(), self.ctx.clone());
        let name = base.file_name().unwrap_or_default().to_string_lossy();
        let title = fill(tr("jobs.title.insert_pages"), &[("{name}", &name)]);
        let note = tr("jobs.note.inserted_pages").to_owned();
        let id = self.spawn(title, tx, move |report, cancel| {
            let (out, count) =
                crate::pdf_insert::run(&base, &from, at, pages.as_deref(), report, cancel)?;
            let name = out.file_name().unwrap_or_default().to_string_lossy();
            let note = fill(&note, &[("{name}", &name), ("{count}", &count.to_string())]);
            send(&ntx, &ctx, Msg::Note(note));
            if let Some(dir) = out.parent() {
                let dir = VPath::local(dir);
                send(&ntx, &ctx, Msg::Changed { dir });
            }
            Ok(())
        });
        self.mark_stop_on_exit(id)
    }

    pub(crate) fn spawn(
        &mut self,
        title: String,
        tx: Sender<Msg>,
        work: impl FnOnce(&dyn Fn(Progress), &AtomicBool) -> anyhow::Result<()> + Send + 'static,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        self.list.push(Job {
            id,
            title,
            progress: Progress {
                done_bytes: 0,
                total_bytes: 0,
                current: String::new(),
                done_items: 0,
                total_items: 0,
                skipped: 0,
            },
            cancel: cancel.clone(),
            done: None,
            finished: None,
            remote: false,
            stop_on_exit: false,
            running: running.clone(),
        });
        let ctx = self.ctx.clone();
        let ran = running.clone();
        let lang = crate::i18n::current();
        let started = spawn("keel-job", move || {
            crate::i18n::set(lang);
            let last = Cell::new(None::<Instant>);
            // The newest report held back by the throttle; sent before JobDone so the
            // final counts (skipped items) always arrive.
            let held = RefCell::new(None::<Progress>);
            let report = |p: Progress| {
                if last.get().is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
                    last.set(Some(Instant::now()));
                    held.borrow_mut().take();
                    send(&tx, &ctx, Msg::JobProgress { id, p });
                } else {
                    *held.borrow_mut() = Some(p);
                }
            };
            // A panicking job still answers, so its Cancel button never hangs around.
            let result = keel_api::crash::quiet(|| {
                std::panic::catch_unwind(AssertUnwindSafe(|| work(&report, &cancel)))
            })
            .unwrap_or_else(|panic| {
                Err(anyhow::anyhow!("internal error: {}", panic_text(&*panic)))
            });
            if let Some(p) = held.take() {
                send(&tx, &ctx, Msg::JobProgress { id, p });
            }
            ran.store(false, Ordering::Release);
            send(&tx, &ctx, Msg::JobDone { id, result });
        });
        if !started {
            running.store(false, Ordering::Release);
            self.finish(id, Err(anyhow::anyhow!("could not start a worker thread")));
        }
        id
    }

    pub fn progress(&mut self, id: u64, p: Progress) {
        if let Some(job) = self.list.iter_mut().find(|j| j.id == id) {
            job.progress = p;
        }
    }

    pub fn finish(&mut self, id: u64, result: anyhow::Result<()>) {
        if let Some(job) = self.list.iter_mut().find(|j| j.id == id) {
            if let Err(e) = &result {
                tracing::warn!("{}: {e:#}", job.title);
            }
            job.done = Some(result);
            job.finished = Some(Instant::now());
        }
    }

    /// Drops finished jobs after `CLEAR_AFTER` unless they failed; failures stay until
    /// dismissed. Cancelled jobs count as finished.
    pub fn tick(&mut self) {
        let now = Instant::now();
        self.list.retain(|j| match j.finished {
            Some(at) if j.clears() => now < at + CLEAR_AFTER,
            _ => true,
        });
        // Only jobs that will clear need a wake-up; failures stay until dismissed.
        if let Some(next) = self
            .list
            .iter()
            .filter(|j| j.clears())
            .filter_map(|j| j.finished)
            .min()
        {
            self.ctx
                .request_repaint_after((next + CLEAR_AFTER).saturating_duration_since(now));
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let mut dismiss = None;
        egui::ScrollArea::vertical()
            .max_height(150.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for job in &self.list {
                    job_row(ui, job, &mut dismiss);
                }
            });
        if let Some(id) = dismiss {
            self.list.retain(|j| j.id != id);
        }
    }
}

fn job_row(ui: &mut egui::Ui, job: &Job, dismiss: &mut Option<u64>) {
    {
        {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match &job.done {
                        None => {
                            if ui.button(tr("jobs.cancel")).clicked() {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                        }
                        Some(_) if job.clears() => {}
                        Some(_) => {
                            if ui
                                .small_button("×")
                                .on_hover_text(tr("jobs.dismiss"))
                                .clicked()
                            {
                                *dismiss = Some(job.id);
                            }
                        }
                    }
                    ui.add(
                        egui::ProgressBar::new(job.fraction())
                            .desired_width(180.0)
                            .show_percentage(),
                    );
                    let (text, error) = match &job.done {
                        None if job.cancelled() => (tr("jobs.cancelling").to_owned(), false),
                        None => (job.progress.current.clone(), false),
                        Some(Ok(())) if job.cancelled() => {
                            (tr("jobs.done_too_late").to_owned(), false)
                        }
                        Some(Ok(())) if job.progress.skipped > 0 => (
                            tr("jobs.done_skipped")
                                .replace("{items}", &crate::i18n::items(job.progress.skipped)),
                            false,
                        ),
                        Some(Ok(())) => (tr("jobs.done").to_owned(), false),
                        Some(Err(e)) if is_cancel(e) => (tr("jobs.cancelled").to_owned(), false),
                        Some(Err(e)) => (format!("{e:#}"), true),
                    };
                    let mut label = egui::RichText::new(text);
                    if error {
                        label = label.color(ui.visuals().error_fg_color);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(&job.title).strong()))
                            .on_hover_text(&job.title);
                        ui.add(egui::Label::new(label).truncate());
                    });
                });
            });
        }
    }
}

/// A file that opens as a folder (by name: `open_archive` checks the bytes later).
pub fn is_archive_file(e: &keel_vfs::Entry) -> bool {
    e.kind != keel_vfs::Kind::Dir && VPath::is_archive_name(&e.name)
}

/// A file `add_to_archive` can extend (zip, 7z, tar, tar.gz; not rar).
pub fn is_addable_archive(e: &keel_vfs::Entry) -> bool {
    e.kind != keel_vfs::Kind::Dir && crate::settings::ArchiveFormat::of_name(&e.name).is_some()
}

/// "Add to <archive>…" for a selection: exactly one addable archive plus at least one other
/// item, all in the archive's folder. Returns the archive and the others.
pub fn add_target<'a>(
    targets: &[&'a keel_vfs::Entry],
) -> Option<(&'a keel_vfs::Entry, Vec<&'a keel_vfs::Entry>)> {
    let mut archives = targets.iter().copied().filter(|e| is_addable_archive(e));
    let (Some(archive), None) = (archives.next(), archives.next()) else {
        return None;
    };
    let others: Vec<_> = targets
        .iter()
        .copied()
        .filter(|e| e.path != archive.path)
        .collect();
    let dir = archive.path.parent();
    (!others.is_empty() && others.iter().all(|e| e.path.parent() == dir))
        .then_some((archive, others))
}

/// `photos.tar.gz` -> `photos`: the folder Extract to folder creates.
pub fn archive_stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".zip", ".jar", ".7z", ".tar", ".rar",
    ]
    .iter()
    .find(|ext| lower.ends_with(*ext) && lower.len() > ext.len())
    .map_or(name, |ext| &name[..name.len() - ext.len()])
}

/// Add to "<name>.zip": one target names it (a file without its extension), several take
/// the folder's name.
pub fn zip_name(tab: &crate::tab::Tab) -> String {
    let targets = tab.targets();
    let stem = match targets.as_slice() {
        [one] if one.kind == keel_vfs::Kind::Dir => one.name.clone(),
        [one] => match one.name.rsplit_once('.') {
            Some((stem, _)) if !stem.is_empty() => stem.to_owned(),
            _ => one.name.clone(),
        },
        _ => match tab.dir.name() {
            "" => "Archive".to_owned(),
            name => name.trim_end_matches(':').to_owned(),
        },
    };
    let name = format!("{stem}.zip");
    // Never one of the items being added: "Add to "site.zip"" on site.zip itself could
    // only fail ("cannot add an archive to itself").
    if targets.iter().any(|t| t.name.eq_ignore_ascii_case(&name)) {
        return format!("{name}.zip");
    }
    name
}

/// A Recycle Bin / Trash job (`trash_op`).
pub enum TrashOp {
    Restore(Vec<VPath>),
    /// Into a folder the user picked (macOS: the Trash does not record origins).
    RestoreTo(Vec<VPath>, std::path::PathBuf),
    Purge(Vec<VPath>),
    Empty,
}

/// `template` with each `(placeholder, value)` filled in. Job titles are made on the UI
/// thread from `tr(..)`; result notes are made on a worker thread (English there), so their
/// template is looked up before the job starts and filled inside it.
fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut text = template.to_owned();
    for (key, value) in args {
        text = text.replace(key, value);
    }
    text
}

/// A Rotate / Remove / Extract / Number / Stamp pages job's title, and its result note's template
/// (`{count}` and `{name}`, the new file, are filled when it is done).
fn page_op_text(op: &crate::pdf_pages::PageOp, name: &str) -> (String, String) {
    use crate::pdf_pages::PageOp;
    let (title, note) = match op {
        PageOp::Rotate(_) => ("jobs.title.rotate_pages", "jobs.note.rotated_pages"),
        PageOp::Remove => ("jobs.title.remove_pages", "jobs.note.removed_pages"),
        PageOp::Extract => ("jobs.title.extract_pages", "jobs.note.extracted_pages"),
        PageOp::Number(_) => ("jobs.title.number_pages", "jobs.note.numbered_pages"),
        PageOp::Stamp { .. } => ("jobs.title.stamp_pages", "jobs.note.stamped_pages"),
    };
    (fill(tr(title), &[("{name}", name)]), tr(note).to_owned())
}

/// "1 folder" / "N folders".
fn folders_text(n: u64) -> String {
    if n == 1 {
        "1 folder".into()
    } else {
        format!("{n} folders")
    }
}

pub fn items(n: usize) -> String {
    match n {
        1 => "1 item".to_owned(),
        n => format!("{n} items"),
    }
}

/// The volume a local path is on: on Windows its volume GUID (the same through `subst`
/// drives, junctions and folder mount points; `keel_vfs::desktop::volume_id`) or share root,
/// else the path prefix (`c:`, `\\server\share`) when it can't be read; the device number
/// elsewhere. A path that does not exist yet counts by its nearest existing parent. None for
/// remote paths. May touch the disk: workers only.
pub fn volume_key(p: &VPath) -> Option<String> {
    let local = p.to_local_path()?;
    #[cfg(windows)]
    {
        let real = local.ancestors().find_map(keel_vfs::desktop::volume_id);
        real.or_else(|| match local.components().next()? {
            std::path::Component::Prefix(pre) => {
                Some(pre.as_os_str().to_string_lossy().to_lowercase())
            }
            _ => None,
        })
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        let mut probe = local.as_path();
        loop {
            if let Ok(m) = std::fs::metadata(probe) {
                return Some(m.dev().to_string());
            }
            probe = probe.parent()?;
        }
    }
}

/// Transfers holding or waiting for drives (setting "one transfer per drive"), in ticket
/// order: (ticket, drives).
struct DriveQueue {
    next: u64,
    queue: Vec<(u64, Vec<String>)>,
}

static DRIVES: parking_lot::Mutex<DriveQueue> = parking_lot::Mutex::new(DriveQueue {
    next: 0,
    queue: Vec::new(),
});
/// Signalled whenever a transfer leaves the queue.
static DRIVES_FREED: parking_lot::Condvar = parking_lot::Condvar::new();

/// Holds drives for a transfer (its ticket in the queue); released on drop.
pub struct DriveLock(u64);

impl DriveLock {
    /// Takes a ticket for `keys` (drives) and waits until no earlier ticket shares one of
    /// them, showing that it waits: transfers on one drive run in the order they asked, none
    /// waits forever behind later ones, and transfers on other drives are not held up.
    /// Cancel stops the wait.
    pub fn acquire(
        mut keys: Vec<String>,
        report: &dyn Fn(Progress),
        cancel: &AtomicBool,
    ) -> anyhow::Result<Self> {
        keys.sort();
        keys.dedup();
        let mut drives = DRIVES.lock();
        let ticket = drives.next;
        drives.next += 1;
        drives.queue.push((ticket, keys.clone()));
        let mut told = false;
        loop {
            let blocked = drives
                .queue
                .iter()
                .take_while(|(t, _)| *t != ticket)
                .any(|(_, held)| held.iter().any(|k| keys.contains(k)));
            if !blocked {
                return Ok(Self(ticket));
            }
            if cancel.load(Ordering::Relaxed) {
                drives.queue.retain(|(t, _)| *t != ticket);
                DRIVES_FREED.notify_all();
                anyhow::bail!("operation cancelled");
            }
            if !told {
                told = true;
                report(Progress {
                    current: tr("jobs.waiting_drive").into(),
                    ..Progress::default()
                });
            }
            // Wakes on a release, or after a while to look at `cancel`.
            DRIVES_FREED.wait_for(&mut drives, Duration::from_millis(100));
        }
    }
}

impl Drop for DriveLock {
    fn drop(&mut self) {
        DRIVES.lock().queue.retain(|(t, _)| *t != self.0);
        DRIVES_FREED.notify_all();
    }
}

/// Top-level names in `src` that already exist in `dst` (a stat on the remote host when
/// `dst` is remote). Local names go through the extended-length form, so long paths and
/// names ending in a dot or space are found too. Blocks: workers only.
pub fn plan_conflicts(src: &[VPath], dst: &VPath, router: &Router) -> Vec<String> {
    src.iter()
        .map(VPath::name)
        .filter(|name| exists_in(dst, name, router))
        .map(str::to_owned)
        .collect()
}

/// Whether `dst` holds `name` (a stat on the host when `dst` is remote).
fn exists_in(dst: &VPath, name: &str, router: &Router) -> bool {
    match dst.to_local_path() {
        Some(dir) => {
            keel_vfs::long(&dir.join(name)).is_ok_and(|p| std::fs::symlink_metadata(p).is_ok())
        }
        None => router
            .provider_for(dst)
            .is_some_and(|p| p.stat(&dst.join(name)).is_ok()),
    }
}

/// Top-level names an extraction of `src` would create that already exist in `dst`.
fn archive_conflicts(
    src: &ArchiveSrc,
    dst: &VPath,
    router: &Router,
) -> anyhow::Result<Vec<String>> {
    let names: Vec<String> = if src.entries.is_empty() {
        let dir = VPath::join_archive(&src.archive, &src.base);
        let provider = router
            .provider_for(&dir)
            .ok_or_else(|| anyhow::anyhow!("no provider for {}", dir.display()))?;
        provider.list(&dir)?.into_iter().map(|e| e.name).collect()
    } else {
        let last = |e: &String| e.rsplit('/').next().unwrap_or(e).to_owned();
        src.entries.iter().map(last).collect()
    };
    Ok(names
        .into_iter()
        .filter(|name| exists_in(dst, name, router))
        .collect())
}

/// The paths an `ArchiveSrc` names (the children of its folder when it names none).
fn archive_paths(src: &ArchiveSrc, router: &Router) -> anyhow::Result<Vec<VPath>> {
    let dir = VPath::join_archive(&src.archive, &src.base);
    if !src.entries.is_empty() {
        return Ok(src
            .entries
            .iter()
            .map(|e| VPath::join_archive(&src.archive, e))
            .collect());
    }
    let provider = router
        .provider_for(&dir)
        .ok_or_else(|| anyhow::anyhow!("no provider for {}", dir.display()))?;
    Ok(provider.list(&dir)?.into_iter().map(|e| e.path).collect())
}

/// Same folder: local paths compare as paths (separators, trailing slash), others as VPaths.
fn same_dir(a: &VPath, b: &VPath) -> bool {
    match (a.to_local_path(), b.to_local_path()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// Resolves the sources (reading the system clipboard for a paste) and scans `dst` for
/// name clashes off the UI thread, then answers with `Msg::Planned` (or `PlanFailed`, also
/// when planning panics). False when the thread could not start.
pub fn spawn_plan(
    source: Source,
    dst: VPath,
    router: Arc<Router>,
    tx: Sender<Msg>,
    ctx: egui::Context,
) -> bool {
    let lang = crate::i18n::current();
    spawn("keel-plan", move || {
        crate::i18n::set(lang);
        let from_clipboard = matches!(
            source,
            Source::Clipboard(_)
                | Source::Archive {
                    clipboard: true,
                    ..
                }
        );
        let planned = keel_api::crash::quiet(|| {
            std::panic::catch_unwind(AssertUnwindSafe(|| plan(source, dst, &router, &tx, &ctx)))
        });
        if let Err(panic) = planned {
            send(
                &tx,
                &ctx,
                Msg::PlanFailed {
                    text: tr("jobs.plan_panicked").replace("{error}", panic_text(&*panic)),
                    from_clipboard,
                },
            );
        }
    })
}

/// A caught panic's message.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// `spawn_plan`'s body, for callers already on a worker (the folder picker).
pub fn plan(source: Source, dst: VPath, router: &Router, tx: &Sender<Msg>, ctx: &egui::Context) {
    let (src, mv, from_clipboard) = match source {
        // Into a folder inside a zip: entries are copied over (raw within one zip), not
        // extracted.
        Source::Archive { src, clipboard } if dst.split_archive().is_some() => {
            match archive_paths(&src, router) {
                Ok(paths) => (paths, false, clipboard),
                Err(e) => {
                    let text = format!("{e:#}");
                    let from_clipboard = clipboard;
                    return send(
                        tx,
                        ctx,
                        Msg::PlanFailed {
                            text,
                            from_clipboard,
                        },
                    );
                }
            }
        }
        Source::Archive { src, clipboard } => {
            let msg = match archive_conflicts(&src, &dst, router) {
                Ok(conflicts) => Msg::Planned {
                    op: Transfer {
                        src: Vec::new(),
                        dst,
                        mv: false,
                        extract: Some(src),
                    },
                    conflicts,
                    from_clipboard: clipboard,
                },
                Err(e) => Msg::PlanFailed {
                    text: format!("{e:#}"),
                    from_clipboard: clipboard,
                },
            };
            return send(tx, ctx, msg);
        }
        Source::Paths(src, mv) => (src, mv, false),
        Source::Clipboard(clip) => match clip.resolve() {
            Some((src, cut)) => (src, cut, true),
            None => {
                send(
                    tx,
                    ctx,
                    Msg::PlanFailed {
                        text: tr("jobs.clipboard_empty").into(),
                        from_clipboard: true,
                    },
                );
                return;
            }
        },
    };
    // Entries from inside an archive are extracted (one pass over the archive), unless
    // they go into a zip; they never move out of it.
    if let Some(picked) = src
        .first()
        .and_then(VPath::parent)
        .and_then(|dir| ArchiveSrc::picked(&dir, &src))
    {
        let into_same = dst.split_archive().map(|(a, _)| a) == Some(picked.archive.clone());
        if mv && !into_same {
            let text = tr("jobs.archive_move").into();
            return send(
                tx,
                ctx,
                Msg::PlanFailed {
                    text,
                    from_clipboard,
                },
            );
        }
        if dst.split_archive().is_none() {
            let clipboard = from_clipboard;
            return plan(
                Source::Archive {
                    src: picked,
                    clipboard,
                },
                dst,
                router,
                tx,
                ctx,
            );
        }
    }
    let src: Vec<VPath> = src
        .into_iter()
        .filter(|p| !p.parent().is_some_and(|parent| same_dir(&parent, &dst)))
        .collect();
    if src.is_empty() {
        let text = tr(if mv {
            "jobs.already_here"
        } else {
            "jobs.copy_same_folder"
        });
        send(
            tx,
            ctx,
            Msg::PlanFailed {
                text: text.into(),
                from_clipboard,
            },
        );
        return;
    }
    let conflicts = plan_conflicts(&src, &dst, router);
    send(
        tx,
        ctx,
        Msg::Planned {
            op: Transfer {
                src,
                dst,
                mv,
                extract: None,
            },
            conflicts,
            from_clipboard,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(dir: &str, name: &str, kind: keel_vfs::Kind) -> keel_vfs::Entry {
        keel_vfs::Entry {
            path: VPath::local(PathBuf::from(dir).join(name)),
            name: name.into(),
            kind,
            size: 0,
            modified: None,
            hidden: false,
            is_link: false,
            encrypted: false,
            ext: String::new(),
        }
    }

    #[test]
    fn jobs_panel_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let job = |done: Option<anyhow::Result<()>>| Job {
            id: 1,
            title: "Copying 1 item to /x".into(),
            progress: Progress::default(),
            cancel: Arc::default(),
            done,
            finished: None,
            remote: false,
            stop_on_exit: false,
            running: Arc::default(),
        };
        let shows = |lang: &str, done: Option<anyhow::Result<()>>, labels: [&str; 2]| {
            crate::i18n::set(lang);
            let job = job(done);
            let h = egui_kittest::Harness::new_ui(|ui| job_row(ui, &job, &mut None));
            labels.map(|l| h.query_by_label(l).is_some())
        };
        assert_eq!(shows("es", None, ["Cancelar", "Cancel"]), [true, false]);
        assert_eq!(shows("es", Some(Ok(())), ["Hecho", "Done"]), [true, false]);
        assert_eq!(shows("en", None, ["Cancelar", "Cancel"]), [false, true]);
        assert_eq!(shows("en", Some(Ok(())), ["Hecho", "Done"]), [false, true]);
    }

    #[test]
    fn add_to_entry_needs_one_archive_and_siblings() {
        use keel_vfs::Kind::{Dir, File};
        let ok = |sel: &[keel_vfs::Entry]| {
            let r: Vec<&keel_vfs::Entry> = sel.iter().collect();
            add_target(&r).map(|(a, o)| (a.name.clone(), o.len()))
        };
        let zip = file("/d", "a.zip", File);
        let txt = file("/d", "b.txt", File);
        let folder = file("/d", "sub", Dir);
        assert_eq!(
            ok(&[txt.clone(), zip.clone(), folder]),
            Some(("a.zip".into(), 2))
        );
        for name in ["a.7z", "a.tar", "a.tar.gz", "a.TGZ"] {
            assert!(
                ok(&[file("/d", name, File), txt.clone()]).is_some(),
                "{name}"
            );
        }
        // Nothing else selected, rar, two archives, other folders, a folder named like one.
        assert_eq!(ok(std::slice::from_ref(&zip)), None);
        assert_eq!(ok(&[file("/d", "a.rar", File), txt.clone()]), None);
        assert_eq!(
            ok(&[zip.clone(), file("/d", "b.7z", File), txt.clone()]),
            None
        );
        assert_eq!(ok(&[zip.clone(), file("/e", "b.txt", File)]), None);
        assert_eq!(ok(&[file("/d", "x.zip", Dir), txt]), None);
    }

    fn tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::create_dir_all(root.join("dst")).unwrap();
        for f in ["src/a.txt", "src/b.txt", "src/sub/c.txt"] {
            std::fs::write(root.join(f), f).unwrap();
        }
        root
    }

    #[test]
    fn copy_job_lands_files_and_reports_done() {
        let root = tree("keel-job-copy");
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut jobs = Jobs::new(egui::Context::default());
        let op = Transfer {
            src: vec![VPath::local(root.join("src"))],
            dst: VPath::local(root.join("dst")),
            mv: false,
            extract: None,
        };
        let id = jobs.start(op, Conflict::Skip, Arc::new(Router::new()), tx);
        let mut undoable = None;
        loop {
            match rx
                .recv_timeout(Duration::from_secs(10))
                .expect("job answers")
            {
                Msg::JobProgress { id: got, p } => {
                    assert_eq!(got, id);
                    jobs.progress(id, p);
                }
                Msg::Undoable(_, done) => {
                    undoable = Some(done.expect("a local copy can be undone"))
                }
                Msg::JobDone { id: got, result } => {
                    assert_eq!(got, id);
                    result.expect("copy ok");
                    break;
                }
                _ => panic!("unexpected message"),
            }
        }
        // Recorded before the job ends: the copy it made, for undo.
        let (op, items) = undoable.expect("recorded");
        assert_eq!(op, crate::undo::Op::Copy);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].now, VPath::local(root.join("dst/src")));
        for f in ["a.txt", "b.txt", "sub/c.txt"] {
            let copied = root.join("dst/src").join(f);
            assert_eq!(std::fs::read_to_string(copied).unwrap(), format!("src/{f}"));
        }
        assert!(root.join("src/a.txt").exists(), "copy keeps the source");
    }

    #[test]
    fn archive_names() {
        assert_eq!(archive_stem("Photos.TAR.GZ"), "Photos");
        assert_eq!(archive_stem("a.b.zip"), "a.b");
        assert_eq!(archive_stem(".zip"), ".zip");
        let dir = VPath::parse("mem://t/work").unwrap();
        let mut tab = crate::tab::Tab::new(dir.clone());
        tab.set_entries(vec![
            crate::tab::test_entry(&dir, "notes.txt", keel_vfs::Kind::File, 1),
            crate::tab::test_entry(&dir, "src", keel_vfs::Kind::Dir, 0),
        ]);
        tab.visible(false);
        tab.cursor = Some("notes.txt".into());
        assert_eq!(zip_name(&tab), "notes.zip");
        tab.cursor = Some("src".into());
        assert_eq!(zip_name(&tab), "src.zip");
        tab.select_all();
        assert_eq!(zip_name(&tab), "work.zip");
        // QA walkthrough 2026-10-10: a zip's own menu offered to add it to itself.
        tab.set_entries(vec![
            crate::tab::test_entry(&dir, "site.zip", keel_vfs::Kind::File, 1),
            crate::tab::test_entry(&dir, "work.zip", keel_vfs::Kind::File, 1),
        ]);
        tab.visible(false);
        tab.selected.clear();
        tab.cursor = Some("site.zip".into());
        assert_eq!(zip_name(&tab), "site.zip.zip");
        tab.select_all();
        assert_eq!(zip_name(&tab), "work.zip.zip");
        assert_eq!(ArchiveSrc::picked(&dir, &[dir.join("src")]), None);
    }

    #[test]
    fn plan_conflicts_finds_existing_names() {
        let root = tree("keel-job-plan");
        std::fs::write(root.join("dst/a.txt"), "old").unwrap();
        let src = vec![
            VPath::local(root.join("src/a.txt")),
            VPath::local(root.join("src/b.txt")),
        ];
        let dst = VPath::local(root.join("dst"));
        assert_eq!(plan_conflicts(&src, &dst, &Router::new()), ["a.txt"]);
    }

    /// Polish backlog: clashes past MAX_PATH and names with a trailing dot are found.
    #[test]
    fn plan_conflicts_sees_long_and_trailing_dot_names() {
        let root = tree("keel-job-plan-long");
        let mut deep = root.join("dst");
        while deep.as_os_str().len() < 300 {
            deep = deep.join("a-rather-long-folder-name");
        }
        let long = |p: &std::path::Path| keel_vfs::long(p).unwrap();
        std::fs::create_dir_all(long(&deep)).unwrap();
        for name in ["x.txt", "dot."] {
            std::fs::write(long(&deep.join(name)), "old").unwrap();
        }
        let src = vec![
            VPath::local(root.join("src/x.txt")),
            VPath::local(root.join("src/dot.")),
            VPath::local(root.join("src/new.txt")),
        ];
        let found = plan_conflicts(&src, &VPath::local(&deep), &Router::new());
        assert_eq!(found, ["x.txt", "dot."]);
        let _ = std::fs::remove_dir_all(long(&root));
    }

    /// Polish backlog: a job's last progress (with its skipped count) always arrives,
    /// and a job that skipped items stays in the panel.
    #[test]
    fn skipped_items_are_reported_and_kept() {
        let mut jobs = Jobs::new(egui::Context::default());
        let (tx, rx) = crossbeam_channel::unbounded();
        let id = jobs.spawn("copy".into(), tx, |report, _| {
            for skipped in 1..=3 {
                report(Progress {
                    skipped,
                    ..Progress::default()
                });
            }
            Ok(())
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Msg::JobProgress { id, p } => jobs.progress(id, p),
                Msg::JobDone { id, result } => {
                    jobs.finish(id, result);
                    break;
                }
                _ => panic!("unexpected message"),
            }
        }
        let job = jobs.list.iter().find(|j| j.id == id).unwrap();
        assert_eq!(job.progress.skipped, 3, "the throttled last report arrived");
        assert!(!job.clears());
    }

    #[test]
    fn drive_lock_serialises_transfers_on_one_drive() {
        let none = AtomicBool::new(false);
        let first = DriveLock::acquire(vec!["test-drive-q".into()], &|_| {}, &none).unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let waiter = std::thread::spawn(move || {
            let waited = AtomicBool::new(false);
            let lock = DriveLock::acquire(
                vec!["test-drive-q".into(), "test-drive-r".into()],
                &|p| waited.store(p.current.contains("Waiting"), Ordering::Relaxed),
                &AtomicBool::new(false),
            )
            .unwrap();
            tx.send(waited.load(Ordering::Relaxed)).unwrap();
            drop(lock);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "waits"
        );
        drop(first);
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "said it waited"
        );
        waiter.join().unwrap();
        // Cancel stops a wait.
        let _held = DriveLock::acquire(vec!["test-drive-s".into()], &|_| {}, &none).unwrap();
        let cancelled = AtomicBool::new(true);
        assert!(DriveLock::acquire(vec!["test-drive-s".into()], &|_| {}, &cancelled).is_err());
        assert!(volume_key(&VPath::local(std::env::temp_dir())).is_some());
        assert!(volume_key(&VPath::parse("sftp://h/x").unwrap()).is_none());
    }

    /// Waiters on one drive get it in the order they asked; a waiter blocked on a busy
    /// drive holds up later waiters that share a drive with it, but not unrelated ones.
    #[test]
    fn drive_lock_is_first_come_first_served() {
        let none = AtomicBool::new(false);
        let first = DriveLock::acquire(vec!["fifo-a".into()], &|_| {}, &none).unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut waiters = Vec::new();
        for (n, keys) in [
            (1, vec!["fifo-a"]),
            (2, vec!["fifo-a", "fifo-b"]),
            (3, vec!["fifo-b"]),
        ] {
            let tx = tx.clone();
            let keys: Vec<String> = keys.into_iter().map(str::to_owned).collect();
            waiters.push(std::thread::spawn(move || {
                let lock = DriveLock::acquire(keys, &|_| {}, &AtomicBool::new(false)).unwrap();
                tx.send(n).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                drop(lock);
            }));
            // Each has taken its ticket before the next asks.
            std::thread::sleep(Duration::from_millis(150));
        }
        // 3 waits behind 2 (fifo-b), which waits behind 1 and `first` (fifo-a), although
        // fifo-b itself is free.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        // An unrelated drive goes at once.
        drop(DriveLock::acquire(vec!["fifo-c".into()], &|_| {}, &none).unwrap());
        drop(first);
        let order: Vec<i32> = (0..3)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(order, [1, 2, 3]);
        for w in waiters {
            w.join().unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn volume_key_is_the_real_volume() {
        let tmp = std::env::temp_dir();
        let key = volume_key(&VPath::local(&tmp)).unwrap();
        assert!(key.starts_with(r"\\?\volume{"), "{key}");
        // Not there yet: its nearest existing parent's volume.
        let new = tmp.join("keel-no-such-dir").join("x");
        assert_eq!(volume_key(&VPath::local(new)), Some(key.clone()));
        let root = tmp.ancestors().last().unwrap();
        assert_eq!(volume_key(&VPath::local(root)), Some(key));
    }

    #[test]
    fn finished_jobs_clear_but_failures_stay() {
        let mut jobs = Jobs::new(egui::Context::default());
        let (tx, _rx) = crossbeam_channel::unbounded();
        let ok = jobs.delete(Vec::new(), Arc::new(Router::new()), tx.clone());
        let bad = jobs.delete(Vec::new(), Arc::new(Router::new()), tx.clone());
        let stopped = jobs.delete(Vec::new(), Arc::new(Router::new()), tx);
        jobs.finish(ok, Ok(()));
        jobs.finish(
            bad,
            Err(anyhow::anyhow!("Could not move to trash; nothing deleted")),
        );
        jobs.finish(
            stopped,
            Err(anyhow::anyhow!("operation cancelled").context("copy a to b")),
        );
        for j in &mut jobs.list {
            j.finished = Some(Instant::now() - CLEAR_AFTER);
        }
        jobs.tick();
        assert_eq!(jobs.list.iter().map(|j| j.id).collect::<Vec<_>>(), [bad]);
        // The failure that stays never schedules a wake-up (no repaint loop).
        assert!(jobs.list.iter().all(|j| !j.clears()));
    }

    #[test]
    fn job_titles_follow_the_interface_language() {
        use crate::pdf_pages::PageOp;
        let mut jobs = Jobs::new(egui::Context::default());
        let (tx, _rx) = crossbeam_channel::unbounded();
        let missing = PathBuf::from("/no/such/dir/Informe.pdf");
        crate::i18n::set("es");
        jobs.split_pdf(missing.clone(), None, tx.clone());
        let (rotate, _) = page_op_text(&PageOp::Remove, "Informe.pdf");
        let stamp = PageOp::Stamp {
            text: "BORRADOR".into(),
            at: "top",
            size: 12,
        };
        let (stamp_title, stamp_note) = page_op_text(&stamp, "Informe.pdf");
        let copy = fill(
            tr("jobs.title.copy"),
            &[("{items}", &n_items(3)), ("{dst}", "/x")],
        );
        crate::i18n::set("en");
        jobs.split_pdf(missing, None, tx);
        let (rotate_en, _) = page_op_text(&PageOp::Remove, "Informe.pdf");
        assert_eq!(jobs.list[0].title, "Dividiendo Informe.pdf");
        assert_eq!(rotate, "Quitando páginas de Informe.pdf");
        assert_eq!(stamp_title, "Estampando texto en Informe.pdf");
        assert_eq!(stamp_note, "Se estampó texto en {count} páginas de {name}");
        assert_eq!(copy, "Copiando 3 elementos a /x");
        assert_eq!(jobs.list[1].title, "Splitting Informe.pdf");
        assert_eq!(rotate_en, "Removing pages from Informe.pdf");
        let (number, note) = page_op_text(&PageOp::Number(1), "a.pdf");
        assert_eq!(number, "Numbering pages of a.pdf");
        assert_eq!(note, "Numbered {count} pages into {name}");
    }

    #[test]
    fn transfer_messages_speak_spanish() {
        let texts = |lang: &str| {
            crate::i18n::set(lang);
            [
                "jobs.waiting_drive",
                "jobs.clipboard_empty",
                "jobs.already_here",
            ]
            .map(tr)
        };
        let es = texts("es");
        let en = texts("en");
        // The planning thread speaks the language of the thread that asked.
        let planned = |lang: &str, mv: bool| {
            crate::i18n::set(lang);
            let (tx, rx) = crossbeam_channel::unbounded();
            let dir = std::env::temp_dir();
            let src = Source::Paths(vec![VPath::local(dir.join("x"))], mv);
            let ctx = egui::Context::default();
            assert!(spawn_plan(
                src,
                VPath::local(&dir),
                Arc::new(Router::new()),
                tx,
                ctx
            ));
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Msg::PlanFailed { text, .. } => text,
                _ => panic!("planning a drop into its own folder did not fail"),
            }
        };
        assert_eq!(planned("es", true), "Ya está en esta carpeta");
        assert_eq!(
            planned("es", false),
            "Todavía no se puede copiar en la misma carpeta"
        );
        crate::i18n::set("en");
        assert_eq!(planned("en", true), "Already in this folder");
        assert_eq!(
            es,
            [
                "Esperando a otra transferencia en esta unidad…",
                "El portapapeles no contiene archivos",
                "Ya está en esta carpeta",
            ]
        );
        assert_eq!(
            en,
            [
                "Waiting for another transfer on this drive…",
                "The clipboard holds no files",
                "Already in this folder",
            ]
        );
    }

    #[test]
    fn job_notes_are_resolved_before_the_worker_runs() {
        use crate::pdf_pages::PageOp;
        crate::i18n::set("es");
        let (_, note) = page_op_text(&PageOp::Extract, "a.pdf");
        crate::i18n::set("en");
        let filled = std::thread::spawn(move || {
            // Worker threads are English; the template was looked up on this one.
            assert_eq!(
                tr("jobs.note.extracted_pages"),
                "Extracted {count} pages into {name}"
            );
            fill(&note, &[("{count}", "2"), ("{name}", "b.pdf")])
        });
        assert_eq!(filled.join().unwrap(), "Se extrajeron 2 páginas en b.pdf");
    }

    #[test]
    fn a_job_thread_speaks_the_language_of_the_thread_that_started_it() {
        let said = |lang: &str| {
            crate::i18n::set(lang);
            let mut jobs = Jobs::new(egui::Context::default());
            let (tx, rx) = crossbeam_channel::unbounded();
            jobs.spawn("say".into(), tx, |_, _| {
                let text = crate::i18n::tr("tool_jobs.no_folder");
                anyhow::bail!("{} {text}", crate::i18n::current())
            });
            loop {
                if let Msg::JobDone { result, .. } =
                    rx.recv_timeout(Duration::from_secs(5)).unwrap()
                {
                    break result.unwrap_err().to_string();
                }
            }
        };
        assert_eq!(said("es"), "es El PDF no tiene carpeta");
        assert_eq!(said("en"), "en The PDF has no folder");
    }

    #[test]
    fn panicking_job_still_reports_done() {
        let mut jobs = Jobs::new(egui::Context::default());
        let (tx, rx) = crossbeam_channel::unbounded();
        let id = jobs.spawn("boom".into(), tx, |_, _| panic!("disk on fire"));
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::JobDone { id: got, result } => {
                assert_eq!(got, id);
                assert!(format!("{:#}", result.unwrap_err()).contains("disk on fire"));
            }
            _ => panic!("unexpected message"),
        }
    }

    #[test]
    fn stop_for_exit_cancels_pdf_jobs_and_waits() {
        let mut jobs = Jobs::new(egui::Context::default());
        let (tx, _rx) = crossbeam_channel::unbounded();
        let pdf = jobs.spawn("merge".into(), tx.clone(), |_, cancel| {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(anyhow::anyhow!("operation cancelled"))
        });
        jobs.mark_stop_on_exit(pdf);
        let (go, wait) = crossbeam_channel::bounded::<()>(1);
        let copy = jobs.spawn("copy".into(), tx, move |_, _| {
            let _ = wait.recv();
            Ok(())
        });
        jobs.stop_for_exit(Duration::from_secs(2));
        let job = |id| jobs.list.iter().find(|j| j.id == id).unwrap();
        assert!(job(pdf).cancelled());
        assert!(!job(pdf).running.load(Ordering::Acquire));
        assert!(!job(copy).cancelled());
        assert!(job(copy).running.load(Ordering::Acquire));
        go.send(()).unwrap();
    }
}
