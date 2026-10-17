use crate::local::long;
use crate::sys;
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current: String,
    pub done_items: usize,
    pub total_items: usize,
    /// Items left alone because they already existed (`Conflict::Skip`).
    pub skipped: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    Overwrite,
    RenameNew,
}

/// Includes directories in the item count. Links and junctions are refused, not followed.
pub fn plan_size(src: &[PathBuf]) -> Result<(u64, usize)> {
    plan_counts(src).map(|(bytes, items, _)| (bytes, items))
}

/// `plan_size` and the number of files among the items.
fn plan_counts(src: &[PathBuf]) -> Result<(u64, usize, usize)> {
    let (mut bytes, mut items, mut files) = (0u64, 0usize, 0usize);
    for root in src {
        for item in walkdir::WalkDir::new(long(root)?)
            .follow_links(false)
            .follow_root_links(false)
        {
            let item = item.with_context(|| format!("scan {}", root.display()))?;
            let metadata = fs::symlink_metadata(item.path())?;
            ensure_regular(item.path(), &metadata)?;
            items = items.checked_add(1).context("too many items")?;
            if metadata.is_file() {
                bytes = bytes.checked_add(metadata.len()).context("size overflow")?;
                files += 1;
            }
        }
    }
    Ok((bytes, items, files))
}

fn ensure_regular(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    // On Windows `is_symlink` covers symlinks and junctions (name-surrogate reparse points).
    anyhow::ensure!(
        !metadata.file_type().is_symlink(),
        "copy/move of links is unsupported: {}",
        path.display()
    );
    Ok(())
}

pub fn copy_local(
    src: &[PathBuf],
    dst_dir: &Path,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    transfer_local(
        src,
        dst_dir,
        on_conflict,
        progress,
        cancel,
        false,
        None,
        None,
    )
}

/// Same volume: rename. Other volume: per file, copy with progress, then delete that source
/// only after its copy succeeded. Skipped or failed sources (and their folders) are kept.
pub fn move_local(
    src: &[PathBuf],
    dst_dir: &Path,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    transfer_local(
        src,
        dst_dir,
        on_conflict,
        progress,
        cancel,
        true,
        None,
        None,
    )
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    Ok(())
}

/// Canonical path, case-folded where the filesystem is case-insensitive (Windows).
fn canonical_key(path: &Path) -> Result<PathBuf> {
    let p = fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))?;
    #[cfg(windows)]
    let p = PathBuf::from(p.to_string_lossy().to_lowercase());
    Ok(p)
}

/// A resumable transfer records its progress after this many placed files...
pub const RECORD_FILES: usize = 256;
/// ...or this many bytes (placed, or written to the file in progress).
pub const RECORD_BYTES: u64 = 4 << 20;

/// A file's size and modified time (nanoseconds since 1970), as a resumable transfer
/// records it; for undo also which file it is ([`Stamp::with_file_id`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stamp {
    pub size: u64,
    pub mtime: Option<i64>,
    /// The file's identity: volume serial and file index on Windows, device and inode
    /// elsewhere. None when not read (transfers never read it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<(u64, u64)>,
}

impl Stamp {
    pub fn new(size: u64, modified: Option<std::time::SystemTime>) -> Stamp {
        let mtime = modified.and_then(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).ok(),
            Err(e) => i64::try_from(e.duration().as_nanos()).ok().map(|n| -n),
        });
        Stamp {
            size,
            mtime,
            id: None,
        }
    }

    /// This stamp with the identity of the local file at `path` (None when it cannot be
    /// read): a copy keeps its original's size and modified time, never its identity.
    pub fn with_file_id(mut self, path: &Path) -> Stamp {
        #[cfg(windows)]
        let path = &match long(path) {
            Ok(p) => p,
            Err(_) => return self,
        };
        self.id = crate::sys::file_id(path);
        self
    }
    pub(crate) fn of(m: &fs::Metadata) -> Stamp {
        Stamp::new(m.len(), m.modified().ok())
    }
    fn entry(e: &crate::Entry) -> Stamp {
        Stamp::new(e.size, e.modified)
    }
}

/// What a resumable transfer placed for one source path.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Placed {
    pub target: crate::VPath,
    /// The placed file as it was then. None: a folder the transfer made, so everything in
    /// it is the transfer's own.
    pub file: Option<Stamp>,
    /// Into a zip: recorded before the archive's one rewrite, with the archive as it was
    /// then. Placed once the archive changed and holds `target`; until then, not at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<Stamp>,
}

/// The file a resumable transfer was writing when it last recorded.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unfinished {
    pub source: crate::VPath,
    pub source_stamp: Stamp,
    pub target: crate::VPath,
    /// Where the bytes go until the file is placed at `target`.
    pub staging: crate::VPath,
    /// Bytes of `staging` written (and flushed) by then, and its modified time then.
    pub bytes: u64,
    pub staging_mtime: Option<i64>,
}

/// Whether `staging` (now `now`) can be continued at `u.bytes`: it holds at least those
/// bytes and was last written at the record (exactly that long) or after it (what came
/// after the record is cut off). Anything else is not the file recorded: start over.
fn continues(u: &Unfinished, now: Stamp) -> bool {
    match now.size.cmp(&u.bytes) {
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => now.mtime == u.staging_mtime,
        std::cmp::Ordering::Greater => now.mtime >= u.staging_mtime,
    }
}

/// A resumed transfer found a target it had placed (or a file inside a folder it made)
/// different from what it placed: it never overwrites it.
#[derive(Debug)]
pub struct TargetChanged(pub String);

impl std::fmt::Display for TargetChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} changed since the preview (this operation had copied it there before it \
             stopped): confirm a new preview",
            self.0
        )
    }
}

impl std::error::Error for TargetChanged {}

/// A resumed transfer found a source different from the file its earlier run placed: a new
/// file at a moved source's path, or a copy's source changed since. It is neither copied
/// nor removed.
#[derive(Debug)]
pub struct SourceChanged(pub String);

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} changed since the stopped run; it was not copied or removed",
            self.0
        )
    }
}

impl std::error::Error for SourceChanged {}

type Record<'j> =
    Box<dyn FnMut(Vec<(crate::VPath, Placed)>, Option<&Unfinished>) -> Result<()> + 'j>;

/// A resumable transfer's memory (`transfer_resumable`): what earlier runs placed, the file
/// they were writing, and where this run records its own progress: after [`RECORD_FILES`]
/// files or [`RECORD_BYTES`] bytes, before it makes a folder or a renamed file at a new
/// name, and when it stops.
pub struct Journal<'j> {
    /// Placed by earlier runs, by source path.
    pub placed: HashMap<crate::VPath, Placed>,
    pub unfinished: Option<Unfinished>,
    /// Files placed so far, by earlier runs too.
    pub files: u64,
    /// For the job log: what became of an unfinished file.
    pub notes: Vec<String>,
    record: Record<'j>,
    fresh: Vec<(crate::VPath, Placed)>,
    bytes: u64,
    /// What was placed, by this run or recorded by an earlier one: case-folded target ->
    /// the targets as placed, and whether each is a folder (made, or moved whole).
    landed: HashMap<String, Vec<(crate::VPath, bool)>>,
}

impl<'j> Journal<'j> {
    /// `record` gets what was placed since its last call and the file being written (if
    /// any), and must make both durable before it returns.
    pub fn new(
        placed: HashMap<crate::VPath, Placed>,
        unfinished: Option<Unfinished>,
        record: impl FnMut(Vec<(crate::VPath, Placed)>, Option<&Unfinished>) -> Result<()> + 'j,
    ) -> Journal<'j> {
        let files = placed.values().filter(|p| p.file.is_some()).count() as u64;
        let mut landed: HashMap<String, Vec<(crate::VPath, bool)>> = HashMap::new();
        for p in placed.values() {
            landed
                .entry(folded_target(&p.target))
                .or_default()
                .push((p.target.clone(), p.file.is_none()));
        }
        Journal {
            landed,
            placed,
            unfinished,
            files,
            notes: Vec::new(),
            record: Box::new(record),
            fresh: Vec::new(),
            bytes: 0,
        }
    }

    /// Records what is not recorded yet.
    pub fn flush(&mut self) -> Result<()> {
        let fresh = std::mem::take(&mut self.fresh);
        self.bytes = 0;
        (self.record)(fresh, self.unfinished.as_ref())
    }

    /// `source` is placed at `placed`; `now`: record it before going on.
    pub(crate) fn placed(&mut self, source: crate::VPath, placed: Placed, now: bool) -> Result<()> {
        if let Some(stamp) = placed.file {
            self.files += 1;
            self.bytes += stamp.size;
        }
        (self
            .landed
            .entry(folded_target(&placed.target))
            .or_default())
        .push((placed.target.clone(), placed.file.is_none()));
        self.fresh.push((source, placed));
        if now || self.fresh.len() >= RECORD_FILES || self.bytes >= RECORD_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// A file (`dir` false) or a folder was placed at `target`, or at another spelling of
    /// it that is the same file (`A.txt` for `a.txt` on a disk that ignores case).
    fn landed_at(&self, target: &crate::VPath, dir: bool) -> bool {
        let same = |p: &crate::VPath| match (p.to_local_path(), target.to_local_path()) {
            (Some(a), Some(b)) => same_file::is_same_file(a, b).unwrap_or(false),
            _ => false,
        };
        (self.landed.get(&folded_target(target))).is_some_and(|placed| {
            (placed.iter()).any(|(p, d)| *d == dir && (p == target || same(p)))
        })
    }

    /// A file was placed at `target`.
    fn landed(&self, target: &crate::VPath) -> bool {
        self.landed_at(target, false)
    }

    /// `target` was placed, or is inside a folder that was (made, or moved whole).
    fn holds(&self, target: &crate::VPath) -> bool {
        self.landed(target)
            || std::iter::successors(target.parent(), crate::VPath::parent)
                .any(|dir| self.landed_at(&dir, true))
    }

    /// The unfinished record of `source`, taken out.
    fn take_unfinished(&mut self, source: &crate::VPath) -> Option<Unfinished> {
        self.unfinished.take_if(|u| u.source == *source)
    }
}

fn folded_target(p: &crate::VPath) -> String {
    format!("{}://{}{}", p.scheme, p.authority, fold_path(&p.path))
}

/// One key for the spellings a disk takes for one path: case-blind everywhere, and on
/// macOS and Windows also NFC / NFD blind ([`fold_key`]).
/// shortcut: accent-only different names (resume / résumé) share a key too, so they land
/// one at a time or settle as a clash, never overwrite silently; use real Unicode
/// normalisation if a dependency for it is ever allowed.
fn fold_path(p: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        fold_key(p)
    } else {
        p.to_lowercase()
    }
}

/// What a move placed (files, and folders moved whole by one rename): Overwrite never
/// replaces one of them, or a file inside one, since its source is gone. Local targets
/// are known by file identity (so `a.txt` is `A.txt` exactly where the disk ignores case),
/// others by path.
#[derive(Default)]
struct Moved {
    ids: std::collections::HashSet<(u64, u64)>,
    paths: std::collections::HashSet<crate::VPath>,
}
impl Moved {
    fn add(&mut self, p: &crate::VPath) {
        match p.to_local_path() {
            Some(local) => {
                if let Some(id) = long(&local).ok().and_then(|l| sys::file_id(&l)) {
                    self.ids.insert(id);
                }
            }
            None => {
                self.paths.insert(p.clone());
            }
        }
    }
    /// `p` exists and is (or is inside) something this move placed.
    fn holds(&self, p: &crate::VPath) -> bool {
        match p.to_local_path() {
            Some(local) => {
                let Ok(local) = long(&local) else {
                    return false;
                };
                !self.ids.is_empty()
                    && sys::file_id(&local).is_some()
                    && (local.ancestors())
                        .any(|a| sys::file_id(a).is_some_and(|id| self.ids.contains(&id)))
            }
            None => std::iter::successors(Some(p.clone()), crate::VPath::parent)
                .any(|a| self.paths.contains(&a)),
        }
    }
}

/// `target` exists and this move placed it (or a folder holding it), in this run or, from
/// its journal, an earlier one.
fn moved_here(moved: &Moved, journal: Option<&Journal>, target: &crate::VPath) -> bool {
    moved.holds(target) || journal.is_some_and(|j| j.holds(target))
}

/// How a journaled transfer takes one source before its conflict policy.
enum Settle {
    /// Placed already, at this target: counted, never written again.
    Done(crate::VPath),
    /// Goes to this target, which is the transfer's own (no conflict policy): a folder it
    /// made, or the target of the file it was writing.
    Into(crate::VPath),
    Normal,
}

/// Placed files are known from the record, and from what is in a folder the transfer made
/// (`fresh`) or at the target of the file it was writing: an earlier run placed those, so
/// they must match the source or the transfer stops ([`TargetChanged`]). Any other target
/// that exists gets the conflict policy, as in a first run. `stat` gives a target's (is a
/// folder, stamp), None when it is missing. `exact`: targets keep the source's modified
/// time (local copies), so it is compared too (to the 2 s of FAT); else sizes only.
#[allow(clippy::too_many_arguments)]
fn settle(
    j: &Journal,
    key: &crate::VPath,
    source: Stamp,
    source_dir: bool,
    proposed: &crate::VPath,
    fresh: bool,
    exact: bool,
    stat: impl Fn(&crate::VPath) -> Result<Option<(bool, Stamp)>>,
) -> Result<Settle> {
    // FAT keeps modified times to 2 s.
    let close = |a: Option<i64>, b: Option<i64>| match (a, b) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 2_000_000_000,
        (a, b) => a == b,
    };
    let same = |now: Stamp| now.size == source.size && (!exact || close(now.mtime, source.mtime));
    match j.placed.get(key) {
        Some(Placed {
            target,
            file: Some(stamp),
            ..
        }) => {
            return match stat(target)? {
                // A move's source went once it was placed: a file there now is a new one.
                Some((false, now)) if now == *stamp && !same(now) => {
                    Err(SourceChanged(key.display()).into())
                }
                Some((false, now)) if now == *stamp => Ok(Settle::Done(target.clone())),
                _ => Err(TargetChanged(target.display()).into()),
            };
        }
        Some(Placed {
            target, file: None, ..
        }) => return Ok(Settle::Into(target.clone())),
        None => {}
    }
    let unfinished = j
        .unfinished
        .as_ref()
        .filter(|u| u.source == *key)
        .map(|u| u.target.clone());
    let ours = fresh || unfinished.is_some();
    let target = unfinished.clone().unwrap_or_else(|| proposed.clone());
    Ok(match stat(&target)? {
        None if unfinished.is_some() => Settle::Into(target),
        None => Settle::Normal,
        Some((true, _)) if source_dir && ours => Settle::Into(target),
        // Another source of this transfer landed there (`A.txt` and `a.txt` from a disk
        // that tells case apart): a clash, never a file of this one.
        Some((false, _)) if unfinished.is_none() && j.landed(&target) => Settle::Normal,
        Some((false, now)) if !source_dir && ours => {
            anyhow::ensure!(same(now), TargetChanged(target.display()));
            Settle::Done(target)
        }
        Some(_) => Settle::Normal,
    })
}

fn local_target(t: &crate::VPath) -> Result<PathBuf> {
    long(
        &t.to_local_path()
            .with_context(|| format!("not a local path: {}", t.display()))?,
    )
}

fn local_stat(t: &crate::VPath) -> Result<Option<(bool, Stamp)>> {
    match fs::symlink_metadata(local_target(t)?) {
        Ok(m) => Ok(Some((m.is_dir(), Stamp::of(&m)))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_local(
    src: &[PathBuf],
    dst_dir: &Path,
    conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    moving: bool,
    journal: Option<&mut Journal>,
    landed: Option<&mut Vec<Landed>>,
) -> Result<()> {
    check_cancel(cancel)?;
    let dst = long(dst_dir)?;
    anyhow::ensure!(
        dst.is_dir(),
        "destination is not a directory: {}",
        dst_dir.display()
    );
    let dst_key = canonical_key(&dst)?;
    // Preflight the entire selection before any writes.
    let sources = src.iter().map(|p| long(p)).collect::<Result<Vec<_>>>()?;
    let mut keys: Vec<(PathBuf, usize)> = Vec::with_capacity(sources.len());
    // Files are counted here; folders are walked below.
    let (mut total_bytes, mut total_items, mut folders) = (0u64, 0usize, Vec::new());
    for (i, path) in sources.iter().enumerate() {
        let metadata =
            fs::symlink_metadata(path).with_context(|| format!("source {}", path.display()))?;
        ensure_regular(path, &metadata)?;
        let key = canonical_key(path)?;
        if metadata.is_dir() {
            anyhow::ensure!(
                !dst_key.starts_with(&key),
                "cannot copy a folder into itself: {}",
                path.display()
            );
            folders.push(path.clone());
        } else {
            total_bytes += metadata.len();
            total_items += 1;
        }
        keys.push((key, i));
        let target = dst.join(path.file_name().context("cannot copy a root")?);
        if target.try_exists()? {
            anyhow::ensure!(
                !same_file::is_same_file(path, &target)?,
                "cannot copy a file onto itself: {}",
                path.display()
            );
        }
    }
    // Sorted by components, the paths inside a path come right after it: checking
    // neighbours finds every overlap without comparing each pair.
    keys.sort_unstable();
    for pair in keys.windows(2) {
        let ((outer, _), (inner, i)) = (&pair[0], &pair[1]);
        anyhow::ensure!(
            !inner.starts_with(outer),
            "overlapping source selection: {}",
            sources[*i].display()
        );
    }
    let top_files = total_items;
    let (bytes, items, files) = plan_counts(&folders)?;
    let total_bytes = total_bytes.checked_add(bytes).context("size overflow")?;
    let total_items = total_items + items;
    // Workers only for two files or more (a folder holding one file copies it here).
    let threads = copy_threads().min(top_files + files);
    std::thread::scope(|scope| {
        let mut job = Job {
            state: Progress {
                done_bytes: 0,
                total_bytes,
                current: String::new(),
                done_items: 0,
                total_items,
                skipped: 0,
            },
            conflict,
            progress,
            cancel,
            moving,
            swept: Default::default(),
            moved: Moved::default(),
            journal,
            top: None,
            pool: (threads > 1)
                .then(|| Pool::start(scope, threads, cancel))
                .flatten(),
            source: 0,
            unplaced: Vec::new(),
        };
        let mut reached = Vec::new();
        let mut result = Ok(());
        for (i, (source, shown)) in sources.iter().zip(src).enumerate() {
            job.top = None;
            job.source = i;
            let done = check_cancel(cancel).and_then(|()| {
                let destination = dst.join(source.file_name().context("source has no name")?);
                job.node(source, &destination, false)
            });
            if let Some((at, new)) = job.top.take() {
                // The paths as given, not their extended-length form.
                let target = dst_dir.join(at.file_name().unwrap_or_default());
                let landed = Landed {
                    source: crate::VPath::local(shown),
                    target: crate::VPath::local(target),
                    new,
                    complete: matches!(done, Ok(true)),
                };
                reached.push((i, at, landed));
            }
            result = done.map(drop);
            if result.is_err() {
                break;
            }
        }
        // The pool's files were queued before anything the walk stopped at.
        result = job.land(0).and(result);
        job.close();
        if let Some(out) = landed {
            for (i, at, mut l) in reached {
                l.complete &= !job.unplaced.contains(&i);
                // Stopped before its file was placed: nothing of it is there.
                if l.complete || fs::symlink_metadata(at).is_ok() {
                    out.push(l);
                }
            }
        }
        if let (Err(_), Some(j)) = (&result, job.journal.as_deref_mut()) {
            if let Err(e) = j.flush() {
                tracing::warn!("recording a transfer's progress: {e:#}");
            }
        }
        result
    })
}

/// Files up to this size are copied on the worker pool; bigger ones one at a time, each in
/// one sequential stream that reports its progress as it goes.
const POOL_MAX: u64 = 1 << 20;

#[cfg(test)]
thread_local! {
    /// Tests: the worker count for transfers started on this thread.
    static TEST_THREADS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Workers that copy small files: `KEEL_COPY_THREADS` (1: one file at a time), else
/// min(8, available parallelism).
fn copy_threads() -> usize {
    #[cfg(test)]
    if let Some(n) = TEST_THREADS.get() {
        return n;
    }
    std::env::var("KEEL_COPY_THREADS")
        .ok()
        .and_then(|n| n.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 64))
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(8)))
}

/// A small file the pool copies: (queue number, source, target, size).
type Work = (u64, PathBuf, PathBuf, u64);

/// Copies small files to their staging names on worker threads. The walking thread places
/// them (`Job::land`) in the order it queued them, so what lands, the journal, the progress
/// and where a failure stops read as in a copy of one file at a time.
struct Pool {
    work: crossbeam_channel::Sender<Work>,
    done: crossbeam_channel::Receiver<(u64, Result<Staged>)>,
    /// Workers skip what is still queued (the pool stopped).
    halt: std::sync::Arc<AtomicBool>,
    /// Queued and not placed yet, in order; the first has number `first`.
    queued: std::collections::VecDeque<Queued>,
    first: u64,
    /// Copies done out of order, by number.
    ready: HashMap<u64, Result<Staged>>,
    /// The queued targets, case-folded: names about to be taken.
    taken: std::collections::HashSet<PathBuf>,
    /// At most this many queued (staging files on disk at once).
    most: usize,
}

struct Queued {
    source: PathBuf,
    target: PathBuf,
    key: crate::VPath,
    size: u64,
    /// The top-level source it belongs to.
    top: usize,
}

impl Pool {
    /// None when no worker thread could be started (the transfer then runs on its own).
    fn start<'s>(
        scope: &'s std::thread::Scope<'s, '_>,
        threads: usize,
        cancel: &'s AtomicBool,
    ) -> Option<Pool> {
        let (work, queue) = crossbeam_channel::unbounded::<Work>();
        let (finished, done) = crossbeam_channel::unbounded();
        let halt = std::sync::Arc::new(AtomicBool::new(false));
        let mut started = 0;
        for _ in 0..threads {
            let (queue, finished, halt) = (queue.clone(), finished.clone(), halt.clone());
            let worker = move || {
                for (n, source, target, size) in queue {
                    let staged = if halt.load(Ordering::Relaxed) {
                        Err(anyhow::anyhow!("operation cancelled"))
                    } else {
                        // A panic must still answer: the walking thread waits for each file.
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            stage(&source, &target, size, &|_| {}, cancel)
                        }))
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!(
                                "internal error copying {}",
                                source.display()
                            ))
                        })
                    };
                    if finished.send((n, staged)).is_err() {
                        break;
                    }
                }
            };
            let spawned = std::thread::Builder::new()
                .name("keel-copy".into())
                .spawn_scoped(scope, worker);
            started += usize::from(spawned.is_ok());
        }
        (started > 0).then(|| Pool {
            work,
            done,
            halt,
            queued: Default::default(),
            first: 0,
            ready: HashMap::new(),
            taken: Default::default(),
            most: 16 * started,
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Copies still running finish or stop; their staging files go with their results.
        self.halt.store(true, Ordering::Relaxed);
    }
}

/// `p` as one key for the names a case-insensitive disk takes for the same file.
fn folded(p: &Path) -> PathBuf {
    PathBuf::from(fold_path(&p.to_string_lossy()))
}

struct Job<'a, 'j> {
    state: Progress,
    conflict: Conflict,
    progress: &'a dyn Fn(Progress),
    cancel: &'a AtomicBool,
    moving: bool,
    /// Folders already swept for stale staging files.
    swept: std::collections::HashSet<PathBuf>,
    /// What a move placed. A copy's later source of one name replaces an earlier one.
    moved: Moved,
    journal: Option<&'a mut Journal<'j>>,
    /// The target picked for the top-level source being transferred, and whether it was
    /// free (set by the first `node` of each source: the top level picks before it recurses).
    top: Option<(PathBuf, bool)>,
    /// Small files go to the pool (copies and moves to another volume); None: one at a time.
    pool: Option<Pool>,
    /// The top-level source being walked (its index).
    source: usize,
    /// Top-level sources with a file the pool copied but never placed.
    unplaced: Vec<usize>,
}

impl Job<'_, '_> {
    /// Returns false when something under `source` was skipped (so a move keeps it).
    /// `fresh`: `proposed`'s folder was made by this transfer (journaled runs).
    fn node(&mut self, source: &Path, proposed: &Path, fresh: bool) -> Result<bool> {
        check_cancel(self.cancel)?;
        let metadata = fs::symlink_metadata(source)?;
        ensure_regular(source, &metadata)?;
        self.state.current = source.to_string_lossy().into_owned();
        let key = crate::VPath::local(source);
        let settled = match self.journal.as_deref() {
            Some(j) => settle(
                j,
                &key,
                Stamp::of(&metadata),
                metadata.is_dir(),
                &crate::VPath::local(proposed),
                fresh,
                true,
                local_stat,
            )?,
            None => Settle::Normal,
        };
        let mut ours = fresh;
        let target = match settled {
            Settle::Done(target) => return self.already(source, &metadata, key, target),
            Settle::Into(target) => {
                ours = true;
                local_target(&target)?
            }
            Settle::Normal => {
                // A name a queued file is about to take: decided once it is placed.
                let picked = loop {
                    match destination(metadata.is_dir(), proposed, self.conflict)? {
                        Some(t) if self.taken(&t) => self.land(0)?,
                        picked => break picked,
                    }
                };
                // Another source of this move landed there (two picked files of one name,
                // or `A.txt` and `a.txt` into a folder that ignores case): it is skipped,
                // never written over.
                let picked = picked.filter(|t| {
                    metadata.is_dir()
                        || !self.moving
                        || self.conflict != Conflict::Overwrite
                        || !moved_here(
                            &self.moved,
                            self.journal.as_deref(),
                            &crate::VPath::local(t),
                        )
                });
                match picked {
                    Some(target) => target,
                    None => {
                        self.state.skipped += 1;
                        (self.progress)(self.state.clone());
                        return Ok(false);
                    }
                }
            }
        };
        let existing = fs::symlink_metadata(&target);
        if self.top.is_none() {
            self.top = Some((target.clone(), existing.is_err()));
        }
        if let Ok(target_metadata) = existing {
            ensure_regular(&target, &target_metadata)?;
            anyhow::ensure!(
                !same_file::is_same_file(source, &target)?,
                "cannot copy a file onto itself: {}",
                source.display()
            );
            anyhow::ensure!(
                metadata.is_dir() == target_metadata.is_dir(),
                "file/directory conflict: {}",
                target.display()
            );
        } else if self.moving {
            // Same volume: one rename. Another volume: fall through to copy + delete.
            match sys::rename_noreplace(source, &target) {
                Ok(()) => {
                    self.moved.add(&crate::VPath::local(&target));
                    if let Some(j) = self.journal.as_deref_mut() {
                        // Recorded like any placed file; a folder moved whole holds only
                        // the move's own files.
                        let file = (!metadata.is_dir()).then(|| Stamp::of(&metadata));
                        let target = crate::VPath::local(&target);
                        j.placed(
                            key.clone(),
                            Placed {
                                target,
                                file,
                                archive: None,
                            },
                            false,
                        )?;
                    }
                    let (bytes, items) = plan_size(std::slice::from_ref(&target))?;
                    self.state.done_bytes += bytes;
                    self.state.done_items += items;
                    (self.progress)(self.state.clone());
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("move {} to {}", source.display(), target.display())
                    })
                }
            }
        }
        if metadata.is_dir() {
            if !target.try_exists()? {
                if let Some(j) = self.journal.as_deref_mut().filter(|_| !ours) {
                    // Recorded before it exists: a resumed run knows the folder is its own.
                    let placed = Placed {
                        target: crate::VPath::local(&target),
                        file: None,
                        archive: None,
                    };
                    j.placed(key, placed, true)?;
                }
                fs::create_dir(&target)?;
                ours = true;
            }
            let mut complete = true;
            // Stable traversal makes progress and cancellation deterministic.
            let mut children = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|e| e.file_name());
            for child in children {
                complete &= self.node(&child.path(), &target.join(child.file_name()), ours)?;
            }
            if self.moving && complete {
                self.land(0)?;
                // remove_dir only removes an empty folder: every child has been moved.
                fs::remove_dir(source)
                    .with_context(|| format!("remove moved folder {}", source.display()))?;
            }
            self.state.current = source.to_string_lossy().into_owned();
            self.state.done_items += 1;
            (self.progress)(self.state.clone());
            return Ok(complete);
        }
        if let Some(parent) = target.parent() {
            if self.swept.insert(folded(parent)) {
                sweep_local(parent);
            }
        }
        let picked = target != proposed;
        let resumable = self.journal.as_deref().is_some_and(|j| {
            picked
                || metadata.len() > RECORD_BYTES
                || j.unfinished.as_ref().is_some_and(|u| u.source == key)
        });
        if !resumable && metadata.len() <= POOL_MAX && self.pool.is_some() {
            let size = metadata.len();
            let source = source.to_path_buf();
            let top = self.source;
            return self
                .queue(Queued {
                    source,
                    target,
                    key,
                    size,
                    top,
                })
                .map(|()| true);
        }
        // One stream at a time: the pool's files are placed first.
        self.land(0)?;
        let stamp = if resumable {
            self.copy_resumable(source, &target, &metadata, &key, picked)?;
            None
        } else {
            Some(self.copy_file(source, &target, metadata.len())?)
        };
        self.placed_file(source, &target, key, metadata.len(), stamp)?;
        Ok(true)
    }

    /// Whether a queued file is about to take `target`.
    fn taken(&self, target: &Path) -> bool {
        self.pool
            .as_ref()
            .is_some_and(|p| !p.taken.is_empty() && p.taken.contains(&folded(target)))
    }

    /// Hands a small file to the pool, then places what is done (waiting while too many
    /// are queued).
    fn queue(&mut self, q: Queued) -> Result<()> {
        let pool = self.pool.as_mut().context("no copy pool")?;
        let n = pool.first + pool.queued.len() as u64;
        pool.work
            .send((n, q.source.clone(), q.target.clone(), q.size))
            .map_err(|_| anyhow::anyhow!("the copy workers stopped"))?;
        pool.taken.insert(folded(&q.target));
        pool.queued.push_back(q);
        let most = pool.most;
        self.land(most)
    }

    /// Places the pool's copies in the order they were queued: waiting for each until at
    /// most `keep` are queued, then those done already. The first that fails (or a cancel)
    /// stops the pool: the rest are not placed and their staging files are deleted.
    fn land(&mut self, keep: usize) -> Result<()> {
        while let Some(pool) = self.pool.as_mut().filter(|p| !p.queued.is_empty()) {
            let Some(staged) = pool.ready.remove(&pool.first) else {
                let next = if pool.queued.len() > keep {
                    let next = pool.done.recv();
                    Some(next.map_err(|_| anyhow::anyhow!("the copy workers stopped"))?)
                } else {
                    pool.done.try_recv().ok()
                };
                let Some((n, staged)) = next else {
                    return Ok(());
                };
                pool.ready.insert(n, staged);
                continue;
            };
            let q = pool.queued.pop_front().context("nothing queued")?;
            pool.first += 1;
            pool.taken.remove(&folded(&q.target));
            let top = q.top;
            let placed = check_cancel(self.cancel).and(staged).and_then(|staged| {
                place(self.conflict, &q.source, &staged.partial.0, &q.target)?;
                staged.partial.keep();
                self.placed_file(&q.source, &q.target, q.key, q.size, Some(staged.stamp))
            });
            if let Err(e) = placed {
                self.unplaced.push(top);
                self.close();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Stops the pool: what is queued is not placed.
    fn close(&mut self) {
        if let Some(pool) = self.pool.take() {
            self.unplaced.extend(pool.queued.iter().map(|q| q.top));
        }
    }

    /// `source` is in place at `target` (now `stamp`, when known): a move drops the
    /// source, the journal records the target, the progress counts it.
    fn placed_file(
        &mut self,
        source: &Path,
        target: &Path,
        key: crate::VPath,
        size: u64,
        stamp: Option<Stamp>,
    ) -> Result<()> {
        if self.moving {
            self.moved.add(&crate::VPath::local(target));
            // The verified copy is in place at `target`; only now drop the source.
            fs::remove_file(source)
                .with_context(|| format!("remove moved file {}", source.display()))?;
        }
        if let Some(j) = self.journal.as_deref_mut() {
            let file = Some(match stamp {
                Some(stamp) => stamp,
                None => Stamp::of(&fs::symlink_metadata(target)?),
            });
            let target = crate::VPath::local(target);
            j.placed(
                key,
                Placed {
                    target,
                    file,
                    archive: None,
                },
                false,
            )?;
        }
        self.state.current = source.to_string_lossy().into_owned();
        self.state.done_bytes += size;
        self.state.done_items += 1;
        (self.progress)(self.state.clone());
        Ok(())
    }

    /// A file an earlier run placed at `target`: counted, and a move drops its source now.
    fn already(
        &mut self,
        source: &Path,
        metadata: &fs::Metadata,
        key: crate::VPath,
        target: crate::VPath,
    ) -> Result<bool> {
        if self.moving {
            self.moved.add(&target);
            fs::remove_file(source)
                .with_context(|| format!("remove moved file {}", source.display()))?;
        }
        if let Some(j) = self.journal.as_deref_mut() {
            j.take_unfinished(&key);
            if !j.placed.contains_key(&key) {
                let file = local_stat(&target)?.map(|(_, stamp)| stamp);
                j.placed(
                    key,
                    Placed {
                        target,
                        file,
                        archive: None,
                    },
                    false,
                )?;
            }
        }
        self.state.done_bytes += metadata.len();
        self.state.done_items += 1;
        (self.progress)(self.state.clone());
        Ok(true)
    }

    /// Copies to a unique `<target>.keel-partial-<pid>-<n>`, then renames into place. On
    /// cancel or error the partial is deleted and an existing `target` is untouched.
    /// Returns the placed file's stamp.
    fn copy_file(&self, source: &Path, target: &Path, size: u64) -> Result<Stamp> {
        let base = &self.state;
        let staged = stage(
            source,
            target,
            size,
            &|bytes| {
                let mut state = base.clone();
                state.done_bytes += bytes;
                (self.progress)(state);
            },
            self.cancel,
        )?;
        place(self.conflict, source, &staged.partial.0, target)?;
        staged.partial.keep();
        Ok(staged.stamp)
    }

    /// `copy_file` for a journaled transfer: the staging file is recorded every
    /// [`RECORD_BYTES`] and kept when the transfer stops, and a later run continues it
    /// while it still matches the record (else starts over). `force`: record before the
    /// first byte (the target is a name `RenameNew` picked).
    fn copy_resumable(
        &mut self,
        source: &Path,
        target: &Path,
        metadata: &fs::Metadata,
        key: &crate::VPath,
        force: bool,
    ) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        let j = self.journal.as_deref_mut().context("not journaled")?;
        let stamp = Stamp::of(metadata);
        let name = target.file_name().context("target has no name")?;
        let mut staging = target.with_file_name(partial_name(&name.to_string_lossy()));
        let mut offset = 0;
        if let Some(u) = j.take_unfinished(key) {
            let at = local_target(&u.staging)?;
            let now = fs::symlink_metadata(&at)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| Stamp::of(&m));
            let target_key = crate::VPath::local(target);
            if u.source_stamp == stamp
                && u.target == target_key
                && now.is_some_and(|now| continues(&u, now))
            {
                j.notes.push(format!(
                    "continued {} at {} of {} bytes",
                    source.display(),
                    u.bytes,
                    stamp.size
                ));
                (staging, offset) = (at, u.bytes);
            } else {
                let _ = fs::remove_file(&at);
                j.notes.push(format!(
                    "restarted {}: its partial copy no longer matched",
                    source.display()
                ));
            }
        }
        let guard = Partial(staging.clone());
        let mut unfinished = Unfinished {
            source: key.clone(),
            source_stamp: stamp,
            target: crate::VPath::local(target),
            staging: crate::VPath::local(&staging),
            bytes: offset,
            staging_mtime: None,
        };
        let result = (|| -> Result<bool> {
            let mut out = crate::local::open_at(&staging, offset)?;
            let mut input = fs::File::open(source)?;
            input.seek(SeekFrom::Start(offset))?;
            if force {
                record_local(j, &mut unfinished, &out, offset)?;
            }
            let mut buf = vec![0; 1 << 20];
            let (mut done, mut recorded) = (offset, offset);
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    // Kept for the next run (or removed by whoever cancelled).
                    record_local(j, &mut unfinished, &out, done)?;
                    return Ok(true);
                }
                let n = match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e).with_context(|| format!("read {}", source.display())),
                };
                out.write_all(&buf[..n])?;
                done += n as u64;
                let mut state = self.state.clone();
                state.done_bytes += done;
                (self.progress)(state);
                if done - recorded >= RECORD_BYTES {
                    record_local(j, &mut unfinished, &out, done)?;
                    recorded = done;
                }
            }
            out.set_modified(metadata.modified()?)?;
            out.set_permissions(metadata.permissions())?;
            drop(out);
            anyhow::ensure!(
                fs::metadata(&staging)?.len() == metadata.len(),
                "source changed during copy: {}",
                source.display()
            );
            place(self.conflict, source, &staging, target)?;
            Ok(false)
        })();
        match result {
            Ok(true) => {
                guard.keep();
                anyhow::bail!("operation cancelled")
            }
            Ok(false) => {
                j.unfinished = None;
                Ok(())
            }
            Err(e) => {
                j.unfinished = None;
                Err(e)
            }
        }
    }
}

/// A complete copy of a file at its staging name, not placed yet.
struct Staged {
    partial: Partial,
    /// The copy's size and modified time (the placed file keeps both).
    stamp: Stamp,
}

/// Copies `source` (`size` bytes) to a unique staging name next to `target`.
fn stage(
    source: &Path,
    target: &Path,
    size: u64,
    on_bytes: &dyn Fn(u64),
    cancel: &AtomicBool,
) -> Result<Staged> {
    let name = target.file_name().context("target has no name")?;
    let partial = target.with_file_name(partial_name(&name.to_string_lossy()));
    anyhow::ensure!(
        fs::symlink_metadata(&partial).is_err(),
        "leftover partial copy exists: {}",
        partial.display()
    );
    let partial = Partial(partial);
    let result = sys::copy_file(source, &partial.0, on_bytes, cancel);
    check_cancel(cancel)?;
    result?;
    let copied = fs::metadata(&partial.0)?;
    anyhow::ensure!(
        copied.len() == size,
        "source changed during copy: {}",
        source.display()
    );
    Ok(Staged {
        stamp: Stamp::of(&copied),
        partial,
    })
}

/// Syncs a local staging file, then records it as `u` at `bytes`.
fn record_local(j: &mut Journal, u: &mut Unfinished, out: &fs::File, bytes: u64) -> Result<()> {
    out.sync_data()?;
    u.bytes = bytes;
    u.staging_mtime = Stamp::of(&out.metadata()?).mtime;
    j.unfinished = Some(u.clone());
    j.flush()
}

/// Renames a complete `staging` copy of `source` into place at `target`: over an existing
/// file with `Overwrite` (never a folder, a link or the source itself), else only while
/// `target` is free.
fn place(conflict: Conflict, source: &Path, staging: &Path, target: &Path) -> Result<()> {
    if conflict == Conflict::Overwrite {
        if let Ok(metadata) = fs::symlink_metadata(target) {
            anyhow::ensure!(
                metadata.is_file() && !same_file::is_same_file(source, target)?,
                "unsafe overwrite: {}",
                target.display()
            );
        }
        fs::rename(staging, target)
    } else {
        // A file that appeared at `target` during the copy is never replaced.
        sys::rename_noreplace(staging, target)
    }
    .with_context(|| format!("place {}", target.display()))
}

/// This job's own incomplete copy; removed on every exit path (a no-op after the rename)
/// unless kept.
struct Partial(PathBuf);
impl Partial {
    /// Leaves the file for a later run.
    fn keep(mut self) {
        self.0 = PathBuf::new();
    }
}
impl Drop for Partial {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// Worker-thread transfer with a 1 MiB buffer, staged writes and verified moves.
pub fn transfer(
    src: &[crate::VPath],
    dst_dir: &crate::VPath,
    mv: bool,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
) -> Result<()> {
    transfer_with(
        src,
        dst_dir,
        mv,
        on_conflict,
        progress,
        cancel,
        router,
        None,
        None,
    )
}

/// What a transfer did with one top-level source ([`transfer_landed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    pub source: crate::VPath,
    /// Where it went: `source`'s name in the destination, or the free name `RenameNew`
    /// picked.
    pub target: crate::VPath,
    /// `target` did not exist before: the transfer made it. Else it merged into a folder
    /// that was there, or replaced a file (`Overwrite`).
    pub new: bool,
    /// Everything under `source` was placed (a move removed `source`). False when the
    /// source was partly skipped or the transfer stopped inside it.
    pub complete: bool,
}

/// `transfer` that also tells, in `landed`, where each top-level source went (in order, the
/// sources it reached; one that left nothing at its target, skipped or stopped before its
/// file was placed, is not listed). Only between local folders: anything else leaves
/// `landed` empty.
#[allow(clippy::too_many_arguments)]
pub fn transfer_landed(
    src: &[crate::VPath],
    dst_dir: &crate::VPath,
    mv: bool,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
    landed: &mut Vec<Landed>,
) -> Result<()> {
    transfer_with(
        src,
        dst_dir,
        mv,
        on_conflict,
        progress,
        cancel,
        router,
        None,
        Some(landed),
    )
}

/// `transfer` that records its progress in `journal` and, run again with what an earlier
/// run recorded there (after a crash or a close), skips the files that run placed, refuses
/// to overwrite one changed since, and continues the file it was writing where the target
/// can be written in place (local folders, SFTP), else writes that file again.
#[allow(clippy::too_many_arguments)]
pub fn transfer_resumable(
    src: &[crate::VPath],
    dst_dir: &crate::VPath,
    mv: bool,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
    journal: &mut Journal,
) -> Result<()> {
    transfer_with(
        src,
        dst_dir,
        mv,
        on_conflict,
        progress,
        cancel,
        router,
        Some(journal),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn transfer_with(
    src: &[crate::VPath],
    dst_dir: &crate::VPath,
    mv: bool,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
    journal: Option<&mut Journal>,
    landed: Option<&mut Vec<Landed>>,
) -> Result<()> {
    // Into a folder inside a zip: one rewrite of the archive (atomic; the journal gets
    // what it places before it runs).
    #[cfg(feature = "zip")]
    if dst_dir.split_archive().is_some() {
        return crate::archive::zipedit::transfer_into(
            src,
            dst_dir,
            mv,
            on_conflict,
            progress,
            cancel,
            router,
            journal,
        );
    }
    // Paths inside a local archive are `file:` too, but have no local path of their own.
    let local_paths = src
        .iter()
        .map(crate::VPath::to_local_path)
        .collect::<Option<Vec<_>>>();
    if let (Some(paths), Some(dst)) = (local_paths, dst_dir.to_local_path()) {
        return transfer_local(
            &paths,
            &dst,
            on_conflict,
            progress,
            cancel,
            mv,
            journal,
            landed,
        );
    }
    check_cancel(cancel)?;
    if mv {
        for source in src {
            anyhow::ensure!(
                routed(router, source)?.caps().delete,
                "cannot move out of a read-only location (copy instead): {}",
                source.display()
            );
        }
    }
    let target_provider = routed(router, dst_dir)?;
    let dst = target_provider.stat(dst_dir)?;
    anyhow::ensure!(
        dst.kind == crate::Kind::Dir && !dst.is_link,
        "destination must be a real directory: {}",
        dst_dir.display()
    );
    let dst_key = target_provider.canonicalize(dst_dir)?;
    // Providers are resolved once: re-registering a host mid-job (new settings) must not
    // switch the remaining files of this job to another connection.
    let mut sources = Vec::with_capacity(src.len());
    let mut roots = Vec::new();
    let mut state = Progress {
        done_bytes: 0,
        total_bytes: 0,
        current: String::new(),
        done_items: 0,
        total_items: 0,
        skipped: 0,
    };
    for source in src {
        let provider = routed(router, source)?;
        let entry = provider.stat(source)?;
        anyhow::ensure!(
            !source.name().is_empty() && !entry.is_link && entry.kind != crate::Kind::Symlink,
            "unsupported source: {}",
            source.display()
        );
        let key = provider.canonicalize(source)?;
        anyhow::ensure!(
            !within(&dst_key, &key),
            "cannot transfer a folder into itself: {}",
            source.display()
        );
        for previous in &roots {
            anyhow::ensure!(
                !within(&key, previous) && !within(previous, &key),
                "overlapping source selection"
            );
        }
        roots.push(key);
        scan_remote(&*provider, source, dst_dir, &mut state, cancel, 0)?;
        sources.push(provider);
    }
    let mut job = ProviderJob {
        dst: target_provider,
        root: dst_dir.clone(),
        state,
        conflict: on_conflict,
        progress,
        cancel,
        moving: mv,
        swept: Default::default(),
        moved: Moved::default(),
        journal,
    };
    let mut result = Ok(());
    for (source, provider) in src.iter().zip(&sources) {
        result = entry_target(dst_dir, dst_dir, source.name())
            .and_then(|to| job.node(provider, source, &to, 0, false))
            .map(drop);
        if result.is_err() {
            break;
        }
    }
    if let (Err(_), Some(j)) = (&result, job.journal) {
        if let Err(e) = j.flush() {
            tracing::warn!("recording a transfer's progress: {e:#}");
        }
    }
    result
}

fn routed(
    router: &crate::Router,
    path: &crate::VPath,
) -> Result<std::sync::Arc<dyn crate::Provider>> {
    router
        .provider_for(path)
        .with_context(|| format!("no provider: {}", path.display()))
}
/// Whether `name`, one entry name read from a provider (a server's listing), is usable as
/// a single name in a folder on `dst`'s provider. Anywhere: not empty, `.`, `..`, and no `/`
/// or NUL. In a local folder also no control characters, and on Windows the portable rules
/// of `archive::safe_name` (no `\`, `:`, `<>"|?*`, trailing dot or space, device names),
/// so a name cannot climb out, name a stream or open a device.
pub fn safe_entry_name(dst: &crate::VPath, name: &str) -> bool {
    let plain = !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0']);
    if !plain || dst.to_local_path().is_none() {
        return plain;
    }
    if cfg!(windows) {
        crate::archive::safe_name(name).is_ok_and(|safe| safe == name)
    } else {
        !name.chars().any(char::is_control)
    }
}
/// `parent` (a folder at or under the destination `root`) joined with the provider entry
/// name `name`, refused unless the name is safe there (`safe_entry_name`) and the result
/// stays under `root` (`stays_under`).
fn entry_target(root: &crate::VPath, parent: &crate::VPath, name: &str) -> Result<crate::VPath> {
    check_entry_name(root, parent, name)?;
    let target = parent.join(name);
    stays_under(root, &target)?;
    Ok(target)
}
fn check_entry_name(root: &crate::VPath, parent: &crate::VPath, name: &str) -> Result<()> {
    anyhow::ensure!(
        safe_entry_name(root, name),
        "refusing an unsafe name in {}: {name:?} cannot be used in {}",
        parent.display(),
        root.display()
    );
    Ok(())
}
/// Refuses `target` unless it is strictly below `root`: for local folders by path
/// components (nothing but plain names after `root`'s), elsewhere by the `/`-path.
fn stays_under(root: &crate::VPath, target: &crate::VPath) -> Result<()> {
    let inside = match (root.to_local_path(), target.to_local_path()) {
        (Some(r), Some(t)) => t.strip_prefix(&r).is_ok_and(|rest| {
            rest.components().next().is_some()
                && rest
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        }),
        (None, None) => {
            within(target, root)
                && target.path.len() > root.path.trim_end_matches('/').len() + 1
                && !target.path.split('/').any(|p| p == "." || p == "..")
        }
        _ => false,
    };
    anyhow::ensure!(
        inside,
        "refusing to write outside the destination {}: {}",
        root.display(),
        target.display()
    );
    Ok(())
}
fn within(path: &crate::VPath, root: &crate::VPath) -> bool {
    if path.scheme != root.scheme || path.authority != root.authority {
        return false;
    }
    let (mut p, mut r) = (
        path.path.clone(),
        root.path.trim_end_matches('/').to_owned(),
    );
    if cfg!(windows) && path.scheme == "file" {
        p.make_ascii_lowercase();
        r.make_ascii_lowercase();
    }
    p == r || p.starts_with(&format!("{r}/"))
}
/// Counts `p`'s tree into `state`, refusing any entry name that is unsafe in `dst`
/// (`safe_entry_name`) before anything is written.
fn scan_remote(
    provider: &dyn crate::Provider,
    p: &crate::VPath,
    dst: &crate::VPath,
    state: &mut Progress,
    cancel: &AtomicBool,
    depth: usize,
) -> Result<()> {
    check_cancel(cancel)?;
    anyhow::ensure!(depth < 256, "directory nesting limit: {}", p.display());
    let e = provider.stat(p)?;
    anyhow::ensure!(
        !e.is_link && e.kind != crate::Kind::Symlink,
        "copy/move of links unsupported: {}",
        p.display()
    );
    state.total_items = state.total_items.checked_add(1).context("too many items")?;
    if e.kind == crate::Kind::Dir {
        for child in provider.list(p)? {
            check_entry_name(dst, p, &child.name)?;
            scan_remote(provider, &child.path, dst, state, cancel, depth + 1)?;
        }
    } else {
        state.total_bytes = state
            .total_bytes
            .checked_add(e.size)
            .context("size overflow")?;
    }
    Ok(())
}
fn maybe_stat(provider: &dyn crate::Provider, p: &crate::VPath) -> Result<Option<crate::Entry>> {
    match provider.stat(p) {
        Ok(e) => Ok(Some(e)),
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
struct ProviderJob<'a, 'j> {
    dst: std::sync::Arc<dyn crate::Provider>,
    state: Progress,
    conflict: Conflict,
    progress: &'a dyn Fn(Progress),
    cancel: &'a AtomicBool,
    moving: bool,
    /// The destination folder: nothing is written outside it.
    root: crate::VPath,
    /// Destination folders already swept for stale staging files.
    swept: std::collections::HashSet<String>,
    /// What a move placed.
    moved: Moved,
    journal: Option<&'a mut Journal<'j>>,
}
fn provider_stat(
    provider: &dyn crate::Provider,
    p: &crate::VPath,
) -> Result<Option<(bool, Stamp)>> {
    Ok(maybe_stat(provider, p)?.map(|e| (e.kind == crate::Kind::Dir, Stamp::entry(&e))))
}
impl ProviderJob<'_, '_> {
    /// `fresh`: `proposed`'s folder was made by this transfer (journaled runs).
    fn node(
        &mut self,
        src: &std::sync::Arc<dyn crate::Provider>,
        source: &crate::VPath,
        proposed: &crate::VPath,
        depth: usize,
        fresh: bool,
    ) -> Result<bool> {
        use crate::Kind;
        check_cancel(self.cancel)?;
        anyhow::ensure!(depth < 256, "directory nesting limit");
        let dst = self.dst.clone();
        let before = src.stat(source)?;
        anyhow::ensure!(
            !before.is_link && before.kind != Kind::Symlink,
            "source is a link: {}",
            source.display()
        );
        let settled = match self.journal.as_deref() {
            // Targets get a new modified time: only sizes compare.
            Some(j) => settle(
                j,
                source,
                Stamp::entry(&before),
                before.kind == Kind::Dir,
                proposed,
                fresh,
                false,
                |t| provider_stat(&*dst, t),
            )?,
            None => Settle::Normal,
        };
        let mut ours = fresh;
        let mut target = proposed.clone();
        // What occupies the final target (None once `RenameNew` picked a free name).
        let mut occupied;
        match settled {
            Settle::Done(target) => return self.already(src, source, &before, target),
            Settle::Into(into) => {
                ours = true;
                target = into;
                occupied = maybe_stat(&*dst, &target)?;
            }
            Settle::Normal => {
                let existing = maybe_stat(&*dst, &target)?;
                occupied = existing.clone();
                if let Some(e) = &existing {
                    let key = src.canonicalize(source)?;
                    let target_key = dst.canonicalize(&target)?;
                    anyhow::ensure!(
                        key != target_key,
                        "cannot copy onto itself: {}",
                        source.display()
                    );
                    // Another source of this move landed there (two picked files of one name,
                    // or `A.txt` and `a.txt` into a folder that ignores case): skipped, never
                    // written over.
                    let ours = self.moving
                        && self.conflict == Conflict::Overwrite
                        && before.kind != Kind::Dir
                        && moved_here(&self.moved, self.journal.as_deref(), &target);
                    if ours
                        || self.conflict == Conflict::Skip
                            && !(before.kind == Kind::Dir && e.kind == Kind::Dir && !e.is_link)
                    {
                        self.state.skipped += 1;
                        (self.progress)(self.state.clone());
                        return Ok(false);
                    }
                    if self.conflict == Conflict::RenameNew {
                        let parent = target.parent().context("target has no parent")?;
                        let (stem, ext) = if before.kind == Kind::Dir {
                            (target.name(), None)
                        } else {
                            target
                                .name()
                                .rsplit_once('.')
                                .filter(|(s, _)| !s.is_empty())
                                .map(|(s, e)| (s, Some(e)))
                                .unwrap_or((target.name(), None))
                        };
                        for n in 2u64.. {
                            let name = match ext {
                                Some(ext) => format!("{stem} ({n}).{ext}"),
                                None => format!("{stem} ({n})"),
                            };
                            let candidate = parent.join(&name);
                            if maybe_stat(&*dst, &candidate)?.is_none() {
                                target = candidate;
                                occupied = None;
                                break;
                            }
                        }
                    } else {
                        anyhow::ensure!(
                            !e.is_link && (e.kind == Kind::Dir) == (before.kind == Kind::Dir),
                            "unsafe destination: {}",
                            target.display()
                        );
                    }
                }
            }
        }
        stays_under(&self.root, &target)?;
        if self.moving && same_remote(source, &target) {
            // Merging into an existing folder still walks its children; everything else
            // is one rename on the server.
            let merge = before.kind == Kind::Dir && occupied.is_some();
            if !merge && self.rename_on_server(src, &dst, source, &target, occupied.is_some())? {
                self.moved.add(&target);
                return Ok(true);
            }
        }
        if before.kind == Kind::Dir {
            if maybe_stat(&*dst, &target)?.is_none() {
                if let Some(j) = self.journal.as_deref_mut().filter(|_| !ours) {
                    // Recorded before it exists: a resumed run knows the folder is its own.
                    let placed = Placed {
                        target: target.clone(),
                        file: None,
                        archive: None,
                    };
                    j.placed(source.clone(), placed, true)?;
                }
                dst.mkdir(&target)?;
                ours = true;
            }
            let mut complete = true;
            for child in src.list(source)? {
                let to = entry_target(&self.root, &target, &child.name)?;
                complete &= self.node(src, &child.path, &to, depth + 1, ours)?;
            }
            if self.moving && complete {
                src.remove_empty_dir(source)?;
            }
            self.state.done_items += 1;
            (self.progress)(self.state.clone());
            return Ok(complete);
        }
        let folder = target.parent().context("missing parent")?;
        if self.swept.insert(folder.display()) {
            sweep_provider(&*dst, &folder);
        }
        let picked = target != *proposed;
        let placed = self.copy(src, source, &before, &target, picked)?;
        if self.moving {
            self.moved.add(&target);
            check_cancel(self.cancel)?;
            // The copy is verified: delete the source permanently, like `move_local` (the
            // local provider's `remove` would only send it to the Recycle Bin).
            match source.to_local_path() {
                Some(local) => fs::remove_file(&local)
                    .with_context(|| format!("remove moved file {}", local.display()))?,
                None => src.remove(source)?,
            }
        }
        if let Some(j) = self.journal.as_deref_mut() {
            let file = Some(Stamp::entry(&placed));
            j.placed(
                source.clone(),
                Placed {
                    target,
                    file,
                    archive: None,
                },
                false,
            )?;
        }
        self.state.done_bytes += placed.size;
        self.state.done_items += 1;
        self.state.current = source.display();
        (self.progress)(self.state.clone());
        Ok(true)
    }

    /// A file an earlier run placed at `target`: counted, and a move drops its source now.
    fn already(
        &mut self,
        src: &std::sync::Arc<dyn crate::Provider>,
        source: &crate::VPath,
        before: &crate::Entry,
        target: crate::VPath,
    ) -> Result<bool> {
        if self.moving {
            self.moved.add(&target);
            match source.to_local_path() {
                Some(local) => fs::remove_file(&local)
                    .with_context(|| format!("remove moved file {}", local.display()))?,
                None => src.remove(source)?,
            }
        }
        if let Some(j) = self.journal.as_deref_mut() {
            j.take_unfinished(source);
            if !j.placed.contains_key(source) {
                let file = provider_stat(&*self.dst, &target)?.map(|(_, stamp)| stamp);
                j.placed(
                    source.clone(),
                    Placed {
                        target,
                        file,
                        archive: None,
                    },
                    false,
                )?;
            }
        }
        self.state.done_bytes += before.size;
        self.state.done_items += 1;
        self.state.current = source.display();
        (self.progress)(self.state.clone());
        Ok(true)
    }

    /// Streams `source` into a staging file beside `target`, checks it and places it;
    /// returns the placed file. Journaled, a file over [`RECORD_BYTES`] (or the one an
    /// earlier run was writing, or one at a name `RenameNew` picked: `picked`, recorded
    /// before the first byte) is written in place where the target allows it
    /// (`Provider::write_at`): recorded every [`RECORD_BYTES`], kept when the transfer
    /// stops, and continued by a later run while it still matches the record.
    fn copy(
        &mut self,
        src: &std::sync::Arc<dyn crate::Provider>,
        source: &crate::VPath,
        before: &crate::Entry,
        target: &crate::VPath,
        picked: bool,
    ) -> Result<crate::Entry> {
        use crate::Kind;
        let dst = self.dst.clone();
        let folder = target.parent().context("missing parent")?;
        let stamp = Stamp::entry(before);
        let resumable = self.journal.as_deref().is_some_and(|j| {
            picked
                || before.size > RECORD_BYTES
                || j.unfinished.as_ref().is_some_and(|u| u.source == *source)
        });
        // (staging, offset, writer, written in place)
        let mut start = None;
        if let Some(j) = self.journal.as_deref_mut() {
            if let Some(u) = j.take_unfinished(source) {
                let now = maybe_stat(&*dst, &u.staging)?
                    .filter(|e| e.kind == Kind::File && !e.is_link)
                    .map(|e| Stamp::entry(&e));
                let matches = u.source_stamp == stamp
                    && u.target == *target
                    && now.is_some_and(|now| continues(&u, now));
                let writer = if matches {
                    dst.write_at(&u.staging, u.bytes)?
                } else {
                    None
                };
                match writer {
                    Some(w) => {
                        j.notes.push(format!(
                            "continued {} at {} of {} bytes",
                            source.display(),
                            u.bytes,
                            stamp.size
                        ));
                        start = Some((u.staging.clone(), u.bytes, w, true));
                    }
                    None => {
                        if now.is_some() {
                            let _ = dst.remove(&u.staging);
                        }
                        j.notes.push(format!(
                            "restarted {}: its partial copy no longer matched",
                            source.display()
                        ));
                    }
                }
            }
        }
        let (staging, offset, mut writer, in_place) = match start {
            Some(start) => start,
            None => {
                let staging = folder.join(&partial_name(target.name()));
                let direct = if resumable {
                    dst.write_at(&staging, 0)?
                } else {
                    None
                };
                match direct {
                    Some(w) => (staging, 0, w, true),
                    None => {
                        let w = dst.create_new_cancellable(&staging, self.cancel)?;
                        (staging, 0, w, false)
                    }
                }
            }
        };
        let mut guard = ProviderPartial {
            provider: dst.clone(),
            path: Some(staging.clone()),
        };
        let mut unfinished = Unfinished {
            source: source.clone(),
            source_stamp: stamp,
            target: target.clone(),
            staging: staging.clone(),
            bytes: offset,
            staging_mtime: None,
        };
        let result = (|| -> Result<Option<crate::Entry>> {
            if picked {
                if let Some(j) = self.journal.as_deref_mut() {
                    // A staged upload is never flushed early: that would place it.
                    let writer = in_place.then_some(&mut *writer);
                    record_provider(j, &mut unfinished, writer, &*dst, offset)?;
                }
            }
            let mut reader = match offset {
                0 => src.read(source)?,
                at => match src.read_range(source, at, before.size - at)? {
                    Some(r) => r,
                    None => {
                        let mut r = src.read(source)?;
                        io::copy(&mut (&mut r).take(at), &mut io::sink())?;
                        r
                    }
                },
            };
            let uploading = dst.uploads_on_flush();
            let mut buffer = vec![0; 1024 * 1024];
            let (mut copied, mut recorded) = (offset, offset);
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    if let Some(j) = self.journal.as_deref_mut().filter(|_| in_place) {
                        // Kept for the next run (or removed by whoever cancelled).
                        record_provider(j, &mut unfinished, Some(&mut *writer), &*dst, copied)?;
                        return Ok(None);
                    }
                    check_cancel(self.cancel)?;
                }
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buffer[..n])?;
                copied += n as u64;
                let mut progress = self.state.clone();
                match uploading {
                    // Only buffered so far: the bytes count once `flush()` has sent them.
                    Some(service) => {
                        progress.current = format!("Uploading to {service}… {}", source.display())
                    }
                    None => {
                        progress.done_bytes += copied;
                        progress.current = source.display();
                    }
                }
                (self.progress)(progress);
                if in_place && copied - recorded >= RECORD_BYTES {
                    if let Some(j) = self.journal.as_deref_mut() {
                        record_provider(j, &mut unfinished, Some(&mut *writer), &*dst, copied)?;
                        recorded = copied;
                    }
                }
            }
            check_cancel(self.cancel)?;
            writer.flush()?;
            drop(writer);
            let after = src.stat(source)?;
            anyhow::ensure!(
                copied == before.size
                    && after.size == before.size
                    && after.modified == before.modified
                    && !after.is_link
                    && dst.stat(&staging)?.size == copied,
                "source changed or copy size mismatch: {}",
                source.display()
            );
            check_cancel(self.cancel)?;
            if self.conflict == Conflict::Overwrite {
                if let Some(e) = maybe_stat(&*dst, target)? {
                    anyhow::ensure!(
                        !e.is_link && e.kind == Kind::File,
                        "unsafe overwrite: {}",
                        target.display()
                    );
                }
                dst.rename_replace(&staging, target)?;
            } else {
                dst.rename_noreplace(&staging, target)?;
            }
            guard.path = None;
            let placed = dst.stat(target)?;
            anyhow::ensure!(
                placed.size == copied,
                "destination verification failed: {}",
                target.display()
            );
            Ok(Some(placed))
        })();
        let ours = |u: &Unfinished| u.source == *source;
        match result {
            Ok(Some(placed)) => {
                if let Some(j) = self.journal.as_deref_mut() {
                    j.unfinished.take_if(|u| ours(u));
                }
                Ok(placed)
            }
            Ok(None) => {
                guard.path = None;
                anyhow::bail!("operation cancelled")
            }
            Err(e) => {
                if let Some(j) = self.journal.as_deref_mut() {
                    j.unfinished.take_if(|u| ours(u));
                }
                Err(e)
            }
        }
    }
}
/// Flushes a staging file written in place (`writer`), then records it as `u` at `bytes`.
fn record_provider(
    j: &mut Journal,
    u: &mut Unfinished,
    writer: Option<&mut (dyn Write + Send + '_)>,
    dst: &dyn crate::Provider,
    bytes: u64,
) -> Result<()> {
    if let Some(writer) = writer {
        writer.flush()?;
        u.staging_mtime = maybe_stat(dst, &u.staging)?.and_then(|e| Stamp::entry(&e).mtime);
    }
    u.bytes = bytes;
    j.unfinished = Some(u.clone());
    j.flush()
}
/// Both paths on the same `sftp://<id>` or `ftp://<id>` host (one server, so a rename can
/// move the data).
fn same_remote(a: &crate::VPath, b: &crate::VPath) -> bool {
    crate::is_remote_scheme(&a.scheme)
        && a.scheme == b.scheme
        && a.authority == b.authority
        && a.split_archive().is_none()
        && b.split_archive().is_none()
}
impl ProviderJob<'_, '_> {
    /// Moves `source` to `target` with a server-side rename. `Ok(false)`: the rename was
    /// refused (e.g. across devices) and nothing changed, so the caller streams instead.
    fn rename_on_server(
        &mut self,
        src: &std::sync::Arc<dyn crate::Provider>,
        dst: &std::sync::Arc<dyn crate::Provider>,
        source: &crate::VPath,
        target: &crate::VPath,
        replace: bool,
    ) -> Result<bool> {
        let mut counted = Progress {
            total_items: 0,
            total_bytes: 0,
            ..self.state.clone()
        };
        scan_remote(&**src, source, &self.root, &mut counted, self.cancel, 0)?;
        check_cancel(self.cancel)?;
        let renamed = if replace {
            dst.rename_replace(source, target)
        } else {
            dst.rename_noreplace(source, target)
        };
        if let Err(e) = renamed {
            // Unchanged source and no new target: a cross-device style refusal.
            if src.stat(source).is_ok() && maybe_stat(&**dst, target)?.is_none() {
                return Ok(false);
            }
            return Err(e);
        }
        self.state.done_bytes += counted.total_bytes;
        self.state.done_items += counted.total_items;
        self.state.current = source.display();
        (self.progress)(self.state.clone());
        Ok(true)
    }
}
/// Staging files are `<name>.keel-partial-<pid>-<n>` (the SFTP provider stages uploads the
/// same way): unique per attempt, so a crashed run's leftover never blocks a retry.
const PARTIAL: &str = ".keel-partial";
/// Staging files older than this are leftovers of a crash or a lost connection.
const STALE_PARTIAL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// A staging name for `name`, unique to this attempt and at most 255 bytes (NAME_MAX).
pub fn partial_name(name: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let suffix = format!(
        "{PARTIAL}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut keep = name.len().min(255 - suffix.len());
    while !name.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{suffix}", &name[..keep])
}
/// `<stem>.keel-partial` (v0.1 builds) or exactly `<stem>.keel-partial-<pid>-<n>`, both
/// numbers written as `partial_name` writes them (no leading zeros), so a user's
/// `report.keel-partial-2024-05` is never taken for a staging file and swept. Also used by
/// the SFTP provider, which stages under the same names.
pub fn is_partial(name: &str) -> bool {
    name.rsplit_once(PARTIAL).is_some_and(|(stem, rest)| {
        let number = |n: &str| {
            n.bytes().all(|c| c.is_ascii_digit())
                && (n == "0" || !n.is_empty() && !n.starts_with('0'))
        };
        !stem.is_empty()
            && (rest.is_empty()
                || rest
                    .strip_prefix('-')
                    .and_then(|r| r.split_once('-'))
                    .is_some_and(|(pid, n)| number(pid) && number(n)))
    })
}
/// A day-old staging file another process left: this process's own (`<pid>` is ours) may
/// be in flight in another job or under another spelling of the folder, whatever its time
/// (staging files keep their source's modified time).
fn sweepable(name: &str, modified: Option<std::time::SystemTime>) -> bool {
    let ours = name
        .rsplit_once(PARTIAL)
        .and_then(|(_, rest)| rest.strip_prefix('-')?.split_once('-'))
        .is_some_and(|(pid, _)| pid == std::process::id().to_string());
    is_partial(name) && !ours && stale(modified)
}
fn stale(modified: Option<std::time::SystemTime>) -> bool {
    modified
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > STALE_PARTIAL)
}
/// Deletes day-old staging files (never links) from the local folder `dir`. Best effort.
pub(crate) fn sweep_local(dir: &Path) {
    for item in fs::read_dir(dir).into_iter().flatten().flatten() {
        // `DirEntry::metadata` does not follow links.
        let Ok(meta) = item.metadata() else { continue };
        let name = item.file_name();
        if meta.is_file()
            && name
                .to_str()
                .is_some_and(|n| sweepable(n, meta.modified().ok()))
        {
            let _ = fs::remove_file(item.path());
        }
    }
}
/// `sweep_local` for any provider; a local folder is swept directly (no trash).
fn sweep_provider(provider: &dyn crate::Provider, dir: &crate::VPath) {
    if let Some(local) = dir.to_local_path() {
        return sweep_local(&local);
    }
    for item in provider.list(dir).into_iter().flatten() {
        if item.kind == crate::Kind::File && !item.is_link && sweepable(&item.name, item.modified) {
            let _ = provider.remove(&item.path);
        }
    }
}

/// This job's own staged file; removed on every early exit, disarmed once renamed into place.
struct ProviderPartial {
    provider: std::sync::Arc<dyn crate::Provider>,
    path: Option<crate::VPath>,
}
impl Drop for ProviderPartial {
    fn drop(&mut self) {
        match self.path.as_ref().map(|p| (p, p.to_local_path())) {
            // A local partial is permanently deleted, not sent to the trash.
            Some((_, Some(local))) => drop(fs::remove_file(local)),
            Some((p, None)) => drop(self.provider.remove(p)),
            None => {}
        }
    }
}

fn destination(is_dir: bool, proposed: &Path, conflict: Conflict) -> Result<Option<PathBuf>> {
    let existing = match fs::symlink_metadata(proposed) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(proposed.to_path_buf())),
        // Propagate access errors, and count dangling links as collisions.
        Err(e) => return Err(e.into()),
        Ok(m) => m,
    };
    match conflict {
        // Folders merge (as in Explorer); the policy applies to the files inside.
        Conflict::Skip if is_dir && existing.is_dir() => Ok(Some(proposed.to_path_buf())),
        Conflict::Skip => Ok(None),
        Conflict::Overwrite => Ok(Some(proposed.to_path_buf())),
        Conflict::RenameNew => {
            let stem = if is_dir {
                proposed.file_name()
            } else {
                proposed.file_stem()
            }
            .context("target has no name")?;
            for n in 2u64.. {
                let mut name = stem.to_os_string();
                name.push(format!(" ({n})"));
                if !is_dir {
                    if let Some(ext) = proposed.extension() {
                        name.push(".");
                        name.push(ext);
                    }
                }
                let candidate = proposed.with_file_name(name);
                match fs::symlink_metadata(&candidate) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(candidate)),
                    Err(e) => return Err(e.into()),
                    Ok(_) => {}
                }
            }
            unreachable!()
        }
    }
}

/// Deletes entries or folders inside zips on this computer, rewriting each archive once
/// (`archive::editable` says which can be changed). The folders holding them stay.
pub fn remove_entries(
    paths: &[crate::VPath],
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    #[cfg(feature = "zip")]
    return crate::archive::zipedit::remove_entries(paths, progress, cancel);
    #[cfg(not(feature = "zip"))]
    {
        let _ = (progress, cancel);
        anyhow::bail!(
            "archives are read-only in this build: {}",
            paths.first().map(crate::VPath::display).unwrap_or_default()
        )
    }
}

/// Extracts `entries` (normalised inner names, files or folders; empty = everything) of the
/// archive at `archive` into `dst_dir`. Zip-slip safe: every name in the archive is checked
/// before the first write and one unsafe name refuses the whole archive; links already in the
/// destination are never followed; links inside the archive are not extracted. Each file is
/// written to a temp file beside its target and renamed into place, so cancel or an error
/// never leaves a half-written file or touches an existing one it was not told to replace.
pub fn extract(
    archive: &crate::VPath,
    entries: &[String],
    dst_dir: &Path,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
) -> Result<()> {
    extract_under(
        archive,
        "",
        entries,
        dst_dir,
        on_conflict,
        progress,
        cancel,
        router,
    )
}

/// `extract` with names taken relative to the archive folder `base` (empty = the root):
/// `base/a.txt` lands at `dst_dir/a.txt`; names outside `base` are left out. This is what a
/// copy out of a folder inside an archive does.
#[allow(clippy::too_many_arguments)]
pub fn extract_under(
    archive: &crate::VPath,
    base: &str,
    entries: &[String],
    dst_dir: &Path,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
) -> Result<()> {
    check_cancel(cancel)?;
    let (mut reader, chosen) = open_selection(archive, base, entries, progress, cancel, router)?;
    let Selection {
        dirs,
        files,
        total_bytes,
        _pin,
    } = chosen;
    let dst = long(dst_dir)?;
    anyhow::ensure!(
        dst.is_dir(),
        "destination is not a directory: {}",
        dst_dir.display()
    );
    if let Some(free) = free_space(&dst) {
        anyhow::ensure!(
            total_bytes <= free,
            "not enough free space in {}: extracting needs {total_bytes} bytes, {free} are free",
            dst_dir.display()
        );
    }
    let mut state = Progress {
        done_bytes: 0,
        total_bytes,
        current: String::new(),
        done_items: 0,
        total_items: dirs.len() + files.len(),
        skipped: 0,
    };
    progress(state.clone());
    for name in &dirs {
        check_cancel(cancel)?;
        let target = below(&dst, name)?;
        fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;
        state.done_items += 1;
    }
    // Parent folders already created and re-checked during this extraction.
    let mut ready = std::collections::HashSet::new();
    let mut seen = std::collections::HashMap::new();
    // Fold keys of the names written so far: a later member that lands on one of them is
    // another member of this archive, never a file to replace.
    let mut written = std::collections::HashSet::new();
    reader.visit(&|raw| files.contains_key(raw), &mut |raw, input| {
        check_cancel(cancel)?;
        let (name, size, copies) = &files[raw];
        if skip_older_copy(&mut seen, raw, *copies, input)? {
            return Ok(());
        }
        state.current = name.clone();
        let proposed = below(&dst, name)?;
        let key = fold_key(name);
        let conflict = if written.contains(&key) {
            Conflict::RenameNew
        } else {
            on_conflict
        };
        let target = destination(false, &proposed, conflict)?;
        state.skipped += usize::from(target.is_none());
        if let Some(target) = target {
            let parent = target.parent().context("destination has no parent")?;
            if !ready.contains(parent) {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
                // Re-check: nothing on the way down may have become a link meanwhile.
                below(&dst, name)?;
                ready.insert(parent.to_path_buf());
            }
            // The usual umask-filtered mode, not the temp file's private 0600.
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut staging = tempfile::Builder::new();
            #[cfg(unix)]
            staging.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
            let mut partial = staging.tempfile_in(parent)?;
            let copied = copy_archive_bytes(input, &mut partial, &mut state, progress, cancel)?;
            // Readers already hold bodies to their declared size; never persist a short file.
            anyhow::ensure!(copied == *size, "archive entry is truncated: {name}");
            // A file that appeared at `target` meanwhile is replaced only under Overwrite.
            if let Err(e) = partial.persist_noclobber(&target) {
                anyhow::ensure!(
                    conflict == Conflict::Overwrite
                        && e.error.kind() == io::ErrorKind::AlreadyExists
                        && fs::symlink_metadata(&target)?.is_file(),
                    "refusing to replace {}: {}",
                    target.display(),
                    e.error
                );
                e.file.persist(&target)?;
            }
            written.insert(key);
        }
        state.done_items += 1;
        progress(state.clone());
        Ok(())
    })?;
    progress(state);
    Ok(())
}

/// `extract_under` into any writable folder: a local one, or a folder on another provider
/// (an SFTP host, a cloud account), where each entry is streamed
/// through the provider (one pass over the archive, no copy of the extracted tree on disk):
/// written as a staging file beside its target (`<name>.keel-partial-<pid>-<n>`), its size
/// checked against the archive's, then renamed into place, so cancel or an error never
/// leaves a half-written file. Clashes follow `on_conflict` (folders merge). Not into a
/// folder inside an archive: `transfer` copies entries into a zip.
#[allow(clippy::too_many_arguments)]
pub fn extract_to(
    archive: &crate::VPath,
    base: &str,
    entries: &[String],
    dst_dir: &crate::VPath,
    on_conflict: Conflict,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
) -> Result<()> {
    if let Some(local) = dst_dir.to_local_path() {
        return extract_under(
            archive,
            base,
            entries,
            &local,
            on_conflict,
            progress,
            cancel,
            router,
        );
    }
    check_cancel(cancel)?;
    anyhow::ensure!(
        dst_dir.split_archive().is_none(),
        "cannot extract into a folder inside an archive (paste copies entries into a zip): {}",
        dst_dir.display()
    );
    let dst = routed(router, dst_dir)?;
    let folder = dst.stat(dst_dir)?;
    anyhow::ensure!(
        folder.kind == crate::Kind::Dir && !folder.is_link,
        "destination is not a directory: {}",
        dst_dir.display()
    );
    let (mut reader, chosen) = open_selection(archive, base, entries, progress, cancel, router)?;
    let Selection {
        dirs,
        files,
        total_bytes,
        _pin,
    } = chosen;
    let mut state = Progress {
        done_bytes: 0,
        total_bytes,
        current: String::new(),
        done_items: 0,
        total_items: dirs.len() + files.len(),
        skipped: 0,
    };
    progress(state.clone());
    let mut job = RemoteExtract {
        dst,
        root: dst_dir.clone(),
        ready: Default::default(),
        swept: Default::default(),
        written: Default::default(),
    };
    for name in &dirs {
        check_cancel(cancel)?;
        job.folder(name)?;
        state.done_items += 1;
    }
    let mut seen = std::collections::HashMap::new();
    reader.visit(&|raw| files.contains_key(raw), &mut |raw, input| {
        check_cancel(cancel)?;
        let (name, size, copies) = &files[raw];
        if skip_older_copy(&mut seen, raw, *copies, input)? {
            return Ok(());
        }
        state.current = name.clone();
        job.file(
            name,
            *size,
            input,
            on_conflict,
            &mut state,
            progress,
            cancel,
        )?;
        state.done_items += 1;
        progress(state.clone());
        Ok(())
    })?;
    progress(state);
    Ok(())
}

/// An extraction into a folder on another provider.
struct RemoteExtract {
    dst: std::sync::Arc<dyn crate::Provider>,
    root: crate::VPath,
    /// Folders known to exist (made or found) during this extraction.
    ready: std::collections::HashSet<String>,
    /// Folders already swept for stale staging files.
    swept: std::collections::HashSet<String>,
    /// Fold keys of the files written during this extraction (see `extract_under`).
    written: std::collections::HashSet<String>,
}
impl RemoteExtract {
    fn path(&self, name: &str) -> crate::VPath {
        name.split('/')
            .fold(self.root.clone(), |p, part| p.join(part))
    }
    /// `name` and the folders above it, made where missing; a file in the way fails.
    fn folder(&mut self, name: &str) -> Result<()> {
        let mut done = String::new();
        for part in name.split('/') {
            done = if done.is_empty() {
                part.to_owned()
            } else {
                format!("{done}/{part}")
            };
            if self.ready.contains(&done) {
                continue;
            }
            let path = self.path(&done);
            match maybe_stat(&*self.dst, &path)? {
                Some(e) => anyhow::ensure!(
                    e.kind == crate::Kind::Dir && !e.is_link,
                    "not a folder: {}",
                    path.display()
                ),
                None => self.dst.mkdir(&path)?,
            }
            self.ready.insert(done.clone());
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn file(
        &mut self,
        name: &str,
        size: u64,
        input: &mut dyn io::Read,
        conflict: Conflict,
        state: &mut Progress,
        progress: &dyn Fn(Progress),
        cancel: &AtomicBool,
    ) -> Result<()> {
        let (parent, leaf) = name.rsplit_once('/').unwrap_or(("", name));
        if !parent.is_empty() {
            self.folder(parent)?;
        }
        let folder = if parent.is_empty() {
            self.root.clone()
        } else {
            self.path(parent)
        };
        let mut target = folder.join(leaf);
        let mut replace = false;
        let key = fold_key(name);
        // A member written earlier in this run is kept, whatever `conflict` says.
        let conflict = if self.written.contains(&key) {
            Conflict::RenameNew
        } else {
            conflict
        };
        if let Some(existing) = maybe_stat(&*self.dst, &target)? {
            match conflict {
                Conflict::Skip => {
                    state.skipped += 1;
                    state.done_bytes = state.done_bytes.saturating_add(size);
                    return Ok(());
                }
                Conflict::Overwrite => {
                    anyhow::ensure!(
                        existing.kind == crate::Kind::File && !existing.is_link,
                        "refusing to replace {}",
                        target.display()
                    );
                    replace = true;
                }
                Conflict::RenameNew => {
                    let (stem, ext) = leaf
                        .rsplit_once('.')
                        .filter(|(s, _)| !s.is_empty())
                        .map_or((leaf, None), |(s, e)| (s, Some(e)));
                    for n in 2u64.. {
                        let candidate = folder.join(&match ext {
                            Some(ext) => format!("{stem} ({n}).{ext}"),
                            None => format!("{stem} ({n})"),
                        });
                        if maybe_stat(&*self.dst, &candidate)?.is_none() {
                            target = candidate;
                            break;
                        }
                    }
                }
            }
        }
        if self.swept.insert(folder.display()) {
            sweep_provider(&*self.dst, &folder);
        }
        let partial = folder.join(&partial_name(target.name()));
        // Declared before the writer, so it drops (and removes the partial) after it.
        let mut guard = ProviderPartial {
            provider: self.dst.clone(),
            path: Some(partial.clone()),
        };
        let mut writer = self.dst.create_new_cancellable(&partial, cancel)?;
        let copied = copy_archive_bytes(input, &mut writer, state, progress, cancel)?;
        anyhow::ensure!(copied == size, "archive entry is truncated: {name}");
        check_cancel(cancel)?;
        writer.flush()?;
        drop(writer);
        anyhow::ensure!(
            self.dst.stat(&partial)?.size == copied,
            "upload size mismatch: {}",
            target.display()
        );
        if replace {
            self.dst.rename_replace(&partial, &target)?;
        } else {
            self.dst.rename_noreplace(&partial, &target)?;
        }
        guard.path = None;
        self.written.insert(key);
        Ok(())
    }
}

/// What an extraction writes: folders and files (by raw name: normalised name relative
/// to the base, the last copy's declared size, how many copies the archive holds) and their
/// total size. `_pin` keeps a nested archive's cache file until the extraction ends.
struct Selection {
    dirs: Vec<String>,
    files: std::collections::HashMap<String, (String, u64, usize)>,
    total_bytes: u64,
    _pin: Option<Box<dyn std::any::Any + Send>>,
}

/// A raw name stored more than once (tar `-r`/`-u`, 7z) extracts its last copy, as tar
/// does: an older copy's body is drained and `true` returned.
fn skip_older_copy(
    seen: &mut std::collections::HashMap<String, usize>,
    raw: &str,
    copies: usize,
    input: &mut dyn io::Read,
) -> Result<bool> {
    let count = seen.entry(raw.to_owned()).or_insert(0);
    *count += 1;
    if *count < copies {
        io::copy(input, &mut io::sink())?;
        return Ok(true);
    }
    Ok(false)
}

/// The key two extracted names share when they are one file on the destination disk:
/// case- and accent-blind on macOS and Windows (README / readme, NFC / NFD), exact elsewhere.
/// shortcut: also folds names that differ only by accent (resume / résumé), which then keep
/// both with a rename; use real Unicode normalisation if that ever matters.
fn fold_key(name: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        name.chars()
            .filter(|c| !crate::fold::is_combining(*c))
            .map(crate::fold::strip_accent)
            .flat_map(char::to_lowercase)
            .collect()
    } else {
        name.to_owned()
    }
}

/// Opens the archive (fetching or materialising it when it is not a local file) and picks
/// the entries to extract. Every name is checked first: one unsafe name refuses the whole
/// archive, as does a password-protected entry or a selected name that is not there.
fn open_selection(
    archive: &crate::VPath,
    base: &str,
    entries: &[String],
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    router: &crate::Router,
) -> Result<(Box<dyn crate::archive::ArchiveReader>, Selection)> {
    use crate::archive::safe_name;
    let base = if base.trim_matches('/').is_empty() {
        String::new()
    } else {
        safe_name(base)?
    };
    let relative = |name: &str| -> Option<String> {
        if base.is_empty() {
            return Some(name.to_owned());
        }
        let rest = name.strip_prefix(&base)?.strip_prefix('/')?;
        Some(rest.to_owned())
    };
    let archive = match archive.split_archive() {
        Some((outer, inner)) if inner.trim_matches('/').is_empty() => outer,
        _ => archive.clone(),
    };
    let (local, pin) = router
        .provider_for(&archive)
        .with_context(|| format!("no provider for {}", archive.display()))?
        .local_copy_pinned(&archive, progress, cancel)?;
    let mut reader = crate::archive::open_archive(&local)?;
    let selection = entries
        .iter()
        .map(|s| safe_name(s))
        .collect::<Result<Vec<_>>>()?;
    let under = |name: &str, root: &str| {
        name.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let (mut dirs, mut files) = (Vec::new(), std::collections::HashMap::new());
    let mut total_bytes = 0u64;
    for entry in reader.entries()? {
        // A tarball's own `./` entry names the destination itself.
        if entry.is_dir
            && entry
                .inner
                .split(['/', '\\'])
                .all(|p| p.is_empty() || p == ".")
        {
            continue;
        }
        let name = safe_name(&entry.inner)?;
        if !selection.is_empty() && !selection.iter().any(|s| under(&name, s)) {
            continue;
        }
        let Some(name) = relative(&name) else {
            continue;
        };
        anyhow::ensure!(
            !entry.encrypted,
            "password-protected archive entry: {}",
            entry.inner
        );
        if entry.is_dir {
            dirs.push(name);
        } else {
            // A repeated raw name: the last copy wins, counted once.
            let copies = match files.get(&entry.inner) {
                Some((_, older, n)) => {
                    total_bytes -= older;
                    n + 1
                }
                None => 1,
            };
            total_bytes = total_bytes
                .checked_add(entry.size)
                .context("archive size overflow")?;
            files.insert(entry.inner, (name, entry.size, copies));
        }
    }
    for wanted in &selection {
        anyhow::ensure!(
            relative(wanted).is_some_and(|w| dirs
                .iter()
                .chain(files.values().map(|(n, _, _)| n))
                .any(|n| under(n, &w))),
            "not in the archive: {wanted}"
        );
    }
    Ok((
        reader,
        Selection {
            dirs,
            files,
            total_bytes,
            _pin: pin,
        },
    ))
}

/// `dst` joined with the `/`-separated `name`, refusing any existing link (or junction) on
/// the way down from `dst`. `dst` itself and its ancestors are the user's choice.
fn below(dst: &Path, name: &str) -> Result<PathBuf> {
    let mut path = dst.to_path_buf();
    for part in name.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => anyhow::ensure!(
                !meta.file_type().is_symlink(),
                "archive destination contains a link: {}",
                path.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}

/// Free bytes on the volume holding `dir`, if it can be told (`statvfs` / `GetDiskFreeSpaceExW`
/// on the path itself, so tmpfs and bind mounts count too).
fn free_space(dir: &Path) -> Option<u64> {
    let dir = fs::canonicalize(dir).ok()?;
    fs4::available_space(&dir).ok()
}

/// Copies `input` to `output`, returning the byte count.
fn copy_archive_bytes(
    input: &mut dyn io::Read,
    output: &mut dyn io::Write,
    state: &mut Progress,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<u64> {
    let mut buffer = vec![0; 64 << 10];
    let mut copied = 0u64;
    loop {
        check_cancel(cancel)?;
        let n = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(copied);
        }
        output.write_all(&buffer[..n])?;
        copied += n as u64;
        state.done_bytes = state.done_bytes.saturating_add(n as u64);
        progress(state.clone());
    }
}

/// What `add_*` writes: archive entry name (folders end in `/`) -> source path and metadata.
#[cfg(any(feature = "zip", feature = "sevenz", feature = "tar"))]
pub(crate) type AddFiles = std::collections::BTreeMap<String, (PathBuf, fs::Metadata)>;

/// Walks `src` into `<inner_dir>/<name>/...` entries, refusing links and `archive` itself.
#[cfg(any(feature = "zip", feature = "sevenz", feature = "tar"))]
fn collect_add(archive: &Path, exists: bool, src: &[PathBuf], inner_dir: &str) -> Result<AddFiles> {
    let prefix = if inner_dir.trim_matches('/').is_empty() {
        String::new()
    } else {
        format!("{}/", crate::archive::safe_name(inner_dir)?)
    };
    let mut files = AddFiles::new();
    for root in src {
        let root = long(root)?;
        let parent = root.parent().context("cannot add a root")?;
        for item in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .follow_root_links(false)
        {
            let item = item?;
            let meta = fs::symlink_metadata(item.path())?;
            ensure_regular(item.path(), &meta)?;
            // Before `is_same_file`, which opens the path and would block on a FIFO.
            anyhow::ensure!(
                meta.is_dir() || meta.is_file(),
                "not a regular file or folder: {}",
                item.path().display()
            );
            anyhow::ensure!(
                !(exists && same_file::is_same_file(item.path(), archive)?),
                "cannot add an archive to itself"
            );
            let relative = item
                .path()
                .strip_prefix(parent)?
                .to_str()
                .context("file name is not valid UTF-8")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            let name = crate::archive::safe_name(&format!("{prefix}{relative}"))?;
            let name = if meta.is_dir() {
                format!("{name}/")
            } else {
                name
            };
            anyhow::ensure!(
                files
                    .insert(name.clone(), (item.path().to_path_buf(), meta))
                    .is_none(),
                "two sources map to the same archive entry: {name}"
            );
        }
    }
    Ok(files)
}

#[cfg(any(feature = "zip", feature = "sevenz", feature = "tar"))]
fn add_progress(files: &AddFiles) -> Result<Progress> {
    Ok(Progress {
        done_bytes: 0,
        total_bytes: files
            .values()
            .filter(|(_, m)| m.is_file())
            .try_fold(0u64, |s, (_, m)| {
                s.checked_add(m.len()).context("size overflow")
            })?,
        current: String::new(),
        done_items: 0,
        total_items: files.len(),
        skipped: 0,
    })
}

/// Reads `inner` while counting bytes into `state` and failing once `cancel` is set.
#[cfg(any(feature = "sevenz", feature = "tar"))]
pub(crate) struct Feed<'a> {
    pub inner: &'a mut dyn io::Read,
    pub state: &'a mut Progress,
    pub progress: &'a dyn Fn(Progress),
    pub cancel: &'a AtomicBool,
}
#[cfg(any(feature = "sevenz", feature = "tar"))]
impl io::Read for Feed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("operation cancelled"));
        }
        let n = self.inner.read(buf)?;
        self.state.done_bytes = self.state.done_bytes.saturating_add(n as u64);
        (self.progress)(self.state.clone());
        Ok(n)
    }
}

/// A staging file path; the file is removed on drop unless committed.
#[cfg(any(feature = "zip", feature = "sevenz", feature = "tar"))]
struct Staging(Option<PathBuf>);
#[cfg(any(feature = "zip", feature = "sevenz", feature = "tar"))]
impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Adds files and folders to the archive at `archive` (zip, 7z, `.tar`, `.tar.gz`/`.tgz`),
/// creating it if missing. Same-named entries are replaced. The new archive is staged beside
/// the old one (`.keel-partial-<pid>-<n>`), fsynced and renamed over it, so cancel or an
/// error leaves the original alone and no staging file behind. 7z entries are re-encoded
/// (the writer has no raw copy); tar entries are streamed through.
pub fn add_to_archive(
    archive: &Path,
    src: &[PathBuf],
    inner_dir: &str,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    #[cfg(feature = "zip")]
    if name.ends_with(".zip") || name.ends_with(".jar") {
        return add_to_zip(archive, src, inner_dir, progress, cancel);
    }
    #[cfg(feature = "sevenz")]
    if name.ends_with(".7z") {
        return rewrite_archive(archive, src, inner_dir, progress, cancel, |job| {
            crate::archive::sevenz_rewrite(job)
        });
    }
    #[cfg(feature = "tar")]
    if name.ends_with(".tar") || name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let gzip = !name.ends_with(".tar");
        return rewrite_archive(archive, src, inner_dir, progress, cancel, move |job| {
            crate::archive::tar_rewrite(job, gzip)
        });
    }
    let _ = (src, inner_dir, progress, cancel);
    if name.ends_with(".rar") {
        anyhow::bail!("RAR archives are read-only; cannot add to {name}");
    }
    anyhow::bail!("cannot add to {name}: only zip, 7z, tar and tar.gz archives can be changed")
}

/// Everything a format writer needs to rewrite one archive.
#[cfg(any(feature = "sevenz", feature = "tar"))]
pub(crate) struct Rewrite<'a> {
    /// The archive being replaced, if it exists.
    pub old: Option<&'a Path>,
    pub files: AddFiles,
    pub out: &'a mut fs::File,
    pub state: &'a mut Progress,
    pub progress: &'a dyn Fn(Progress),
    pub cancel: &'a AtomicBool,
}

#[cfg(any(feature = "sevenz", feature = "tar"))]
fn rewrite_archive(
    archive: &Path,
    src: &[PathBuf],
    inner_dir: &str,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    write: impl FnOnce(Rewrite<'_>) -> Result<()>,
) -> Result<()> {
    check_cancel(cancel)?;
    let archive = long(archive)?;
    let exists = match fs::symlink_metadata(&archive) {
        Ok(meta) => {
            anyhow::ensure!(meta.is_file(), "not an archive file: {}", archive.display());
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let files = collect_add(&archive, exists, src, inner_dir)?;
    let mut state = add_progress(&files)?;
    progress(state.clone());
    let parent = archive.parent().context("archive has no parent folder")?;
    let leaf = archive.file_name().context("archive has no name")?;
    let staged = parent.join(partial_name(&leaf.to_string_lossy()));
    // Declared before `out` so the handle closes before the file is removed (Windows).
    let mut staging = Staging(None);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .with_context(|| format!("create {}", staged.display()))?;
    staging.0 = Some(staged.clone());
    if exists {
        // Keeps the mode bits of the old archive (a new file gets the umask default).
        out.set_permissions(fs::metadata(&archive)?.permissions())?;
    }
    write(Rewrite {
        old: exists.then_some(archive.as_path()),
        files,
        out: &mut out,
        state: &mut state,
        progress,
        cancel,
    })?;
    check_cancel(cancel)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&staged, &archive).with_context(|| format!("replace {}", archive.display()))?;
    staging.0 = None;
    progress(state);
    Ok(())
}

/// Same margin as `zipedit::ZIP64_FROM`: deflate of an incompressible file can grow past 4 GiB.
#[cfg(feature = "zip")]
const ZIP64_FROM: u64 = 0xF000_0000;

/// Adds files and folders (recursively, as `<inner_dir>/<name>/...`) to the zip at
/// `zip_path`, creating it if missing. Entries with the same name are replaced, all others
/// are copied over without recompression. The new zip is staged beside the old one
/// (`.keel-partial-<pid>-<n>`), fsynced and renamed over it, so cancel or an error leaves
/// the original untouched and no staging file behind.
#[cfg(feature = "zip")]
pub fn add_to_zip(
    zip_path: &Path,
    src: &[PathBuf],
    inner_dir: &str,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    let zip_path = long(zip_path)?;
    let exists = match fs::symlink_metadata(&zip_path) {
        Ok(meta) => {
            anyhow::ensure!(meta.is_file(), "not a zip file: {}", zip_path.display());
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let files = collect_add(&zip_path, exists, src, inner_dir)?;
    // Old entries that stay, checked against the new names before anything is staged.
    let mut old = None;
    let mut keep = Vec::new();
    if exists {
        let mut archive = zip::ZipArchive::new(io::BufReader::new(fs::File::open(&zip_path)?))?;
        fn ancestors(n: &str) -> impl Iterator<Item = &str> {
            n.match_indices('/').map(move |(i, _)| &n[..i])
        }
        let new_files: std::collections::HashSet<&str> = files
            .keys()
            .filter(|k| !k.ends_with('/'))
            .map(String::as_str)
            .collect();
        let mut new_dirs = std::collections::HashSet::new();
        for key in files.keys() {
            if let Some(dir) = key.strip_suffix('/') {
                new_dirs.insert(dir);
            }
            new_dirs.extend(ancestors(key.trim_end_matches('/')));
        }
        for index in 0..archive.len() {
            let entry = archive.by_index_raw(index)?;
            let name = crate::archive::replaced_key(entry.name());
            let name = name.trim_end_matches('/');
            let key = if entry.is_dir() {
                format!("{name}/")
            } else {
                name.to_owned()
            };
            if files.contains_key(&key) {
                continue;
            }
            let own = if entry.is_dir() {
                new_files.contains(name)
            } else {
                new_dirs.contains(name)
            };
            let clash = own
                .then_some(name)
                .or_else(|| ancestors(name).find(|a| new_files.contains(a)));
            if let Some(name) = clash {
                anyhow::bail!("the archive would hold a file and a folder named {name}");
            }
            keep.push(index);
        }
        old = Some(archive);
    }
    let mut state = add_progress(&files)?;
    progress(state.clone());
    let parent = zip_path.parent().context("zip has no parent folder")?;
    let leaf = zip_path.file_name().context("zip has no name")?;
    let staged = parent.join(partial_name(&leaf.to_string_lossy()));
    // Declared before `out` so the handle closes before the file is removed (Windows).
    let mut staging = Staging(None);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .with_context(|| format!("create {}", staged.display()))?;
    staging.0 = Some(staged.clone());
    if exists {
        // Keeps the mode bits of the old zip (a new file gets the umask default).
        out.set_permissions(fs::metadata(&zip_path)?.permissions())?;
    }
    let mut output = zip::ZipWriter::new(io::BufWriter::new(&mut out));
    if let Some(mut old) = old {
        output.set_raw_comment(old.comment().into());
        for index in keep {
            check_cancel(cancel)?;
            output.raw_copy_file(old.by_index_raw(index)?)?;
        }
    }
    for (name, (path, meta)) in files {
        check_cancel(cancel)?;
        state.current = name.clone();
        let mut options =
            zip::write::SimpleFileOptions::default().large_file(meta.len() >= ZIP64_FROM);
        if let Some(time) = meta.modified().ok().and_then(zip_time) {
            options = options.last_modified_time(time);
        }
        #[cfg(unix)]
        {
            options = options
                .unix_permissions(std::os::unix::fs::PermissionsExt::mode(&meta.permissions()));
        }
        if meta.is_dir() {
            output.add_directory(name.as_str(), options)?;
        } else {
            output.start_file(name.as_str(), options)?;
            copy_archive_bytes(
                &mut fs::File::open(&path)?,
                &mut output,
                &mut state,
                progress,
                cancel,
            )?;
        }
        state.done_items += 1;
        progress(state.clone());
    }
    output.finish()?.into_inner().map_err(|e| e.into_error())?;
    check_cancel(cancel)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&staged, &zip_path).with_context(|| format!("replace {}", zip_path.display()))?;
    staging.0 = None;
    Ok(())
}

/// Zip timestamps are local wall-clock time (two-second resolution, 1980 onwards).
#[cfg(feature = "zip")]
fn zip_time(time: std::time::SystemTime) -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};
    let local = chrono::DateTime::<chrono::Local>::from(time);
    zip::DateTime::from_date_and_time(
        u16::try_from(local.year()).ok()?,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{is_partial, partial_name, sweep_local};

    /// macOS and Windows take NFC and NFD spellings as one file: one key for both.
    #[test]
    fn nfc_and_nfd_paths_fold_to_one_key_where_the_disk_ignores_them() {
        let (nfc, nfd) = ("/x/Caf\u{e9}.txt", "/x/cafe\u{301}.txt");
        let folded = |p: &str| super::folded(std::path::Path::new(p));
        assert_eq!(
            folded(nfc) == folded(nfd),
            cfg!(any(windows, target_os = "macos"))
        );
        let target = |p: &str| super::folded_target(&crate::VPath::local(p));
        assert_eq!(
            target(nfc) == target(nfd),
            cfg!(any(windows, target_os = "macos"))
        );
        assert_eq!(folded("/x/A.txt"), folded("/x/a.txt"));
    }
    #[test]
    fn partial_names_are_unique_bounded_and_recognised() {
        let (a, b) = (partial_name("report.pdf"), partial_name("report.pdf"));
        assert_ne!(a, b);
        assert!(a.starts_with("report.pdf.keel-partial-") && is_partial(&a));
        let long = partial_name(&"\u{e9}".repeat(200));
        assert!(long.len() <= 255 && is_partial(&long), "{}", long.len());
        assert!(is_partial("x.bin.keel-partial"));
        assert!(is_partial("x.keel-partial-1234-0") && is_partial("x.keel-partial-7-10"));
        for not in [
            "notes.keel-partial-draft.txt",
            ".keel-partial",
            "x.keel-partial-1-",
            "x.keel-partial-1",
            "report.keel-partial-2024-05",
            "x.keel-partial-01-2",
            "x.keel-partial-1-2-3",
            "x.keel-partial-1-2.txt",
            "x.keel-partial--1-2",
            "x.keel-partial-+1-2",
        ] {
            assert!(!is_partial(not), "{not}");
        }
    }

    /// A sweep deletes another process's day-old staging files, never this process's own
    /// (in flight in another job, or under another spelling of the folder): staging files
    /// keep their source's modified time, so their age says nothing.
    #[test]
    fn a_sweep_leaves_this_process_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        let ours = partial_name("a.txt");
        let theirs = format!("b.txt.keel-partial-{}-0", std::process::id() + 1);
        for name in [&ours, &theirs] {
            let f = std::fs::File::create(dir.path().join(name)).unwrap();
            f.set_modified(old).unwrap();
        }
        sweep_local(dir.path());
        assert!(dir.path().join(&ours).exists());
        assert!(!dir.path().join(&theirs).exists());
    }

    /// Entry names from a server (the in-memory provider stands in for SFTP) cannot leave a
    /// local copy destination. On Windows every name that is not one plain file name is
    /// refused before anything is written; on Unix only control characters are, and the
    /// rest land as one file each. The final "stays under" check holds on its own.
    #[test]
    fn remote_names_cannot_escape_a_local_destination() {
        use super::{stays_under, transfer, Conflict};
        use crate::{memory::MemoryProvider, Router, VPath};
        use std::sync::{atomic::AtomicBool, Arc};
        let names = [
            "..\\x",
            "..\\..\\y",
            "a\\b",
            "c:d",
            "CON",
            "aux.txt",
            "x.",
            "x ",
            "bell\u{7}",
            "new\nline",
        ];
        for name in names {
            let refused = cfg!(windows) || name.chars().any(char::is_control);
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path().join("dl").join("inner");
            std::fs::create_dir_all(&dest).unwrap();
            let mem = Arc::new(MemoryProvider::new());
            mem.put(&format!("/trav/{name}"), b"payload".to_vec());
            let router = Router::new();
            router.register_remote_provider("box".into(), mem);
            for conflict in [Conflict::Overwrite, Conflict::RenameNew] {
                let result = transfer(
                    &[VPath::parse("sftp://box/trav").unwrap()],
                    &VPath::local(&dest),
                    false,
                    conflict,
                    &|_| {},
                    &AtomicBool::new(false),
                    &router,
                );
                let top: Vec<_> = std::fs::read_dir(tmp.path().join("dl"))
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                assert_eq!(top, ["inner"], "{name:?}");
                if refused {
                    let e = result.unwrap_err();
                    assert!(format!("{e:#}").contains("unsafe name"), "{name:?}: {e:#}");
                    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "{name:?}");
                } else {
                    result.unwrap();
                    assert_eq!(
                        std::fs::read(dest.join("trav").join(name)).unwrap(),
                        b"payload"
                    );
                }
            }
        }
        let root = VPath::local(std::env::temp_dir());
        assert!(stays_under(&root, &root.join("..")).is_err());
        assert!(stays_under(&root, &root).is_err());
        assert!(stays_under(&root, &root.join("ok.txt")).is_ok());
        // Windows reads `\` as a separator: a joined `..\x` climbs out and is caught here.
        assert_eq!(
            stays_under(&root, &root.join("..\\x")).is_err(),
            cfg!(windows)
        );
        let remote = VPath::parse("sftp://box/dest").unwrap();
        assert!(stays_under(&remote, &remote.join("a")).is_ok());
        assert!(stays_under(&remote, &remote.join("..")).is_err());
        assert!(stays_under(&remote, &VPath::parse("sftp://box/destx").unwrap()).is_err());
    }
}

/// A journaled move from a source that tells case apart (an SFTP host, a Linux disk) into
/// a folder that does not (macOS, Windows, a FAT stick): `A.txt` and `a.txt` land on one
/// name. The second is not taken for a file an earlier run placed in the folder this run
/// made: it gets the conflict policy, and its source is never deleted uncopied.
#[cfg(test)]
mod case_twin_tests {
    use super::{transfer_resumable, Conflict, Journal};
    use crate::{memory::MemoryProvider, Provider, Router, VPath};
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn a_case_twin_is_not_taken_for_a_placed_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("PROBE"), b"").unwrap();
        if !tmp.path().join("probe").exists() {
            // This temp folder tells case apart: no twins land on one name.
            eprintln!("skipped: the temp folder is case-sensitive");
            return;
        }
        let router = Router::new();
        let mem = Arc::new(MemoryProvider::new());
        router.register(mem.clone());
        mem.put("/src/A.txt", "one");
        mem.put("/src/a.txt", "two");
        let src = VPath::parse("memory://box/src").unwrap();
        let mut journal = Journal::new(Default::default(), None, |_, _| Ok(()));
        transfer_resumable(
            &[src],
            &VPath::local(tmp.path()),
            true,
            Conflict::Skip,
            &|_| {},
            &AtomicBool::new(false),
            &router,
            &mut journal,
        )
        .unwrap();
        drop(journal);
        let landed = std::fs::read_dir(tmp.path().join("src")).unwrap().count();
        let left = mem
            .list(&VPath::parse("memory://box/src").unwrap())
            .map_or(0, |l| l.len());
        assert_eq!(
            (landed, left),
            (1, 1),
            "one copied, its twin skipped and kept"
        );
    }

    /// On a destination that tells case apart, `A.txt` and `a.txt` are two files: moving
    /// both with Overwrite replaces an `a.txt` that was there, not skips it.
    #[test]
    fn overwrite_replaces_a_case_twin_on_a_case_sensitive_destination() {
        let router = Router::new();
        let mem = Arc::new(MemoryProvider::new());
        router.register(mem.clone());
        mem.put("/src/A.txt", "big");
        mem.put("/src/a.txt", "new");
        mem.put("/dst/src/a.txt", "old");
        super::transfer(
            &[VPath::parse("memory://box/src").unwrap()],
            &VPath::parse("memory://box/dst").unwrap(),
            true,
            Conflict::Overwrite,
            &|_| {},
            &AtomicBool::new(false),
            &router,
        )
        .unwrap();
        let read = |p: &str| {
            let mut body = String::new();
            std::io::Read::read_to_string(
                &mut mem.read(&VPath::parse(p).unwrap()).unwrap(),
                &mut body,
            )
            .unwrap();
            body
        };
        assert_eq!(read("memory://box/dst/src/A.txt"), "big");
        assert_eq!(read("memory://box/dst/src/a.txt"), "new");
    }

    /// Overwrite replaces what was there before, never a file this same move just placed:
    /// moved over it, the first twin would be gone from both sides.
    #[test]
    fn overwrite_never_replaces_what_the_transfer_placed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("PROBE"), b"").unwrap();
        if !tmp.path().join("probe").exists() {
            eprintln!("skipped: the temp folder is case-sensitive");
            return;
        }
        for journaled in [false, true] {
            let dst = tmp.path().join(format!("dst{journaled}"));
            std::fs::create_dir(&dst).unwrap();
            let router = Router::new();
            let mem = Arc::new(MemoryProvider::new());
            router.register(mem.clone());
            mem.put("/src/A.txt", "one");
            mem.put("/src/a.txt", "two!");
            let src = [VPath::parse("memory://box/src").unwrap()];
            let (to, cancel) = (VPath::local(&dst), AtomicBool::new(false));
            let mut journal = Journal::new(Default::default(), None, |_, _| Ok(()));
            match journaled {
                true => transfer_resumable(
                    &src,
                    &to,
                    true,
                    Conflict::Overwrite,
                    &|_| {},
                    &cancel,
                    &router,
                    &mut journal,
                ),
                false => super::transfer(
                    &src,
                    &to,
                    true,
                    Conflict::Overwrite,
                    &|_| {},
                    &cancel,
                    &router,
                ),
            }
            .unwrap();
            drop(journal);
            let mut kept: Vec<Vec<u8>> = std::fs::read_dir(dst.join("src"))
                .unwrap()
                .map(|e| std::fs::read(e.unwrap().path()).unwrap())
                .collect();
            for e in mem.list(&src[0]).unwrap_or_default() {
                let mut body = Vec::new();
                std::io::Read::read_to_end(&mut mem.read(&e.path).unwrap(), &mut body).unwrap();
                kept.push(body);
            }
            kept.sort();
            assert_eq!(
                kept,
                [b"one".to_vec(), b"two!".to_vec()],
                "journaled: {journaled}"
            );
        }
    }
}

#[cfg(all(test, feature = "zip"))]
#[path = "extract_tests.rs"]
mod extract_tests;

#[cfg(test)]
#[path = "pool_tests.rs"]
mod pool_tests;
