//! Spacedrop: send files and folders to a paired device, resumably.
//!
//! Sender: `send` starts a durable keel-core job (kind `drop`). It offers the file list
//! (`Request::DropOffer`), then pushes each file in 4 MiB pieces as `Request::Write` to
//! source `drop:<id>`. Before each file it asks the receiver how much it holds
//! (`Request::StatPartial`) and resumes there, hashing the bytes it skips so the final
//! piece still carries the BLAKE3 of the whole file. A dropped link (or a closed and
//! reopened node) is retried with backoff until nothing moved for `GIVE_UP`; the job
//! survives restarts like any durable job.
//!
//! The offer is answered at once: accepted, declined, or pending while the receiving
//! user decides; the sender then polls (`Request::DropStatus`) until an answer, a cancel
//! or `GIVE_UP`. Every sent file is in the sender's op log (`net.drop-sent`).
//!
//! Receiver: the node hands the offer to its `Handler::drop_offer`, which names the inbox
//! and passes the reply on. An answer holds for that device, drop id and file list only.
//! At most `PENDING_PER_DEVICE` offers of one device (`PENDING_TOTAL` in all) wait for an
//! answer; more are refused (`Denied("busy")`), and an offer its sender stopped polling
//! for `NodeOptions::drop_answer_wait` is withdrawn. A completed drop is remembered for
//! `DONE_KEEP`: a re-offer of the same list, `DropStatus` and `StatPartial` answer from
//! it, so a lost reply to the last piece never asks again or sends the file twice.
//! Offers the receiver cannot take (an invalid name, a staging failure) are `Denied`
//! with the reason: retrying cannot help.
//! Pieces are staged in `<inbox>/.keel-partial-<key>/<n>` (`meta.json` written once, and a
//! line per published file in `published`, so a restarted receiver resumes when the sender
//! re-offers); a file is moved into the inbox only when complete and verified, never
//! replacing anything (`name (1).ext`), and logged (`net.drop-received`, through
//! `Handler::log`).
use crate::{stage, *};
use anyhow::{anyhow, bail, ensure, Context, Result};
use keel_core::{Cancelled, Job, JobCtx, JobId, Library};
use keel_vfs::{Entry, Kind, Provider, Router, VPath};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::watch};

/// The job kind (`Jobs::register`).
pub const KIND: &str = "drop";
/// Piece size.
pub const CHUNK: u64 = 4 << 20;
/// A transfer that moved nothing for this long fails.
pub const GIVE_UP: Duration = Duration::from_secs(10 * 60);
/// Request source prefix for drop pieces.
pub(crate) const SOURCE: &str = "drop:";
const MAX_FILES: usize = 100_000;
/// Offers of one device waiting for the user (or being staged) at once.
pub const PENDING_PER_DEVICE: usize = 4;
/// Offers waiting at once, all devices together.
pub const PENDING_TOTAL: usize = 16;
/// How long a completed drop is remembered (a sender that lost the last reply resumes).
pub const DONE_KEEP: Duration = Duration::from_secs(60 * 60);

/// Open nodes by id, for jobs restored from a checkpoint (one node per identity).
type Nodes = HashMap<NodeId, (Weak<Node>, Handle)>;
static NODES: LazyLock<Mutex<Nodes>> = LazyLock::new(Mutex::default);

pub(crate) fn register_node(node: &Arc<Node>) {
    if let Ok(rt) = Handle::try_current() {
        NODES.lock().insert(node.id(), (Arc::downgrade(node), rt));
    }
}

fn node_for(id: &NodeId) -> Option<(Arc<Node>, Handle)> {
    let nodes = NODES.lock();
    let (node, rt) = nodes.get(id)?;
    Some((node.upgrade()?, rt.clone()))
}

/// Makes drop jobs resumable in `lib` (call before `jobs().resume_all()`).
pub fn register(lib: &Library) {
    lib.jobs().register(KIND, DropJob::restore);
}

/// Sends `paths` (files or folders, any provider) to `peer` as a durable job; its
/// progress comes through `lib.jobs().subscribe()`, cancel with `jobs().cancel`. Folders
/// are walked when the job starts.
pub fn send(node: &Node, lib: &Library, peer: PeerId, paths: Vec<VPath>) -> Result<JobId> {
    ensure!(!paths.is_empty(), "nothing to send");
    spawn(node, lib, peer, paths, None)
}

/// [`send`] of exactly `files` (from [`files`], checked and previewed by the caller): the
/// job sends that list and does not walk the folders again.
pub fn send_files(node: &Node, lib: &Library, peer: PeerId, files: Vec<DropFile>) -> Result<JobId> {
    ensure!(!files.is_empty(), "nothing to send");
    let paths = files.iter().map(|f| f.src.clone()).collect();
    spawn(node, lib, peer, paths, Some(files))
}

fn spawn(
    node: &Node,
    lib: &Library,
    peer: PeerId,
    paths: Vec<VPath>,
    files: Option<Vec<DropFile>>,
) -> Result<JobId> {
    let id = data_encoding::HEXLOWER.encode(&crate::node::random::<16>()?);
    lib.jobs().spawn(Box::new(DropJob {
        id,
        from: node.id(),
        peer,
        paths,
        files,
        next: 0,
        sent: 0,
        errors: (0, 0),
    }))
}

/// What `send` would offer for `paths`: each file with its relative name and size, with
/// the same checks the job makes (portable names, no two items sharing a name, at least one
/// file). Links inside folders are skipped; a link given itself is followed.
pub fn files(router: &Router, paths: &[VPath]) -> Result<Vec<DropFile>> {
    expand(router, paths)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_rel(rel: &str) -> bool {
    !rel.is_empty()
        && scope::valid_path(rel)
        && !rel
            .split('/')
            .any(|part| part.starts_with(".keel-partial-"))
}

/// An 8.3 short name (`KEEL-P~1`, `PROGRA~1.TXT`): Windows resolves one to another
/// entry's long name (a staging folder's, say), so a Windows receiver refuses the shape.
fn short_name(part: &str) -> bool {
    let (base, ext) = part.rsplit_once('.').unwrap_or((part, ""));
    let Some((stem, n)) = base.rsplit_once('~') else {
        return false;
    };
    (1..=6).contains(&stem.len())
        && (1..=6).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_digit())
        && ext.len() <= 3
}

/// Whether one name is also another's folder (`a` with `a/b`). Sorted with `/` below
/// every other byte (valid names hold no NUL), a name's descendants follow it directly,
/// so one sort finds it (hashing every folder prefix would be quadratic in a deep name).
fn file_and_folder(names: HashSet<&str>) -> bool {
    let key = |s: &str| {
        s.bytes()
            .map(|b| if b == b'/' { 0 } else { b })
            .collect::<Vec<_>>()
    };
    let mut sorted: Vec<&str> = names.into_iter().collect();
    sorted.sort_by_cached_key(|s| key(s));
    sorted
        .windows(2)
        .any(|w| w[1].strip_prefix(w[0]).is_some_and(|r| r.starts_with('/')))
}

/// A drop offer a receiver may consider: a 32-hex-digit id and 1..=`MAX_FILES` distinct,
/// valid relative paths, none also another's folder (on Windows, none shaped like an 8.3
/// short name).
pub(crate) fn offer_valid(id: &str, files: &[(String, u64)]) -> bool {
    let names: HashSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    valid_id(id)
        && !files.is_empty()
        && files.len() <= MAX_FILES
        && names.len() == files.len()
        && files.iter().all(|(p, _)| valid_rel(p))
        && !file_and_folder(names)
        && !(cfg!(windows) && files.iter().any(|(p, _)| p.split('/').any(short_name)))
}

/// What a completed drop remembers of its file list.
fn list_hash(files: &[(String, u64)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    for (p, n) in files {
        h.update(p.as_bytes());
        h.update(&[0]);
        h.update(&n.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

// ---- receiver ----

/// Offers by device, then drop id: a decision is the device's and that file list's only.
pub(crate) type Drops = HashMap<PeerId, HashMap<String, Offer>>;

pub(crate) enum Offer {
    /// Waiting for the user (`IncomingDrop::reply`); lands in `inbox` when accepted (None
    /// while the handler is being asked).
    Asking {
        files: Vec<(String, u64)>,
        inbox: Option<PathBuf>,
        answer: watch::Receiver<Option<bool>>,
        /// A `DropStatus` waits for the answer (one at a time).
        waiting: bool,
        /// The sender's last offer or `DropStatus` (unpolled for long: withdrawn).
        polled: Instant,
    },
    /// Accepted; its staging folder is being set up.
    Preparing {
        files: Vec<(String, u64)>,
    },
    Accepted(Incoming),
    /// Every file arrived (kept `DONE_KEEP`).
    Completed {
        list: [u8; 32],
        files: usize,
        at: Instant,
    },
}

impl Offer {
    /// The same file list.
    fn same(&self, files: &[(String, u64)]) -> bool {
        match self {
            Offer::Asking { files: f, .. } | Offer::Preparing { files: f } => f == files,
            Offer::Accepted(d) => d.files == files,
            Offer::Completed { list, .. } => *list == list_hash(files),
        }
    }

    fn count(&self) -> usize {
        match self {
            Offer::Asking { files, .. } | Offer::Preparing { files } => files.len(),
            Offer::Accepted(d) => d.files.len(),
            Offer::Completed { files, .. } => *files,
        }
    }

    /// Waiting for an answer or being staged (counts against the caps).
    fn pending(&self) -> bool {
        matches!(self, Offer::Asking { .. } | Offer::Preparing { .. })
    }

    fn expired(&self, wait: Duration) -> bool {
        match self {
            // A `DropStatus` waiting for the answer is the sender asking.
            Offer::Asking {
                polled, waiting, ..
            } => !*waiting && polled.elapsed() >= wait,
            Offer::Completed { at, .. } => at.elapsed() >= DONE_KEEP,
            _ => false,
        }
    }
}

pub(crate) struct Incoming {
    files: Vec<(String, u64)>,
    /// Offered path to its index in `files`.
    index: HashMap<String, usize>,
    inbox: PathBuf,
    dir: PathBuf,
    published: Vec<bool>,
    /// Files not published yet.
    left: usize,
}

/// Written once, when the drop is accepted; published files are appended to `published`.
#[derive(Serialize, Deserialize)]
struct Meta {
    peer: PeerId,
    files: Vec<(String, u64)>,
}

/// Staging older than this, left by an earlier session, is swept (`sweep`).
pub const STALE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// `<inbox>/.keel-partial-<hash of device and drop id>`: two devices never share one.
fn staging(inbox: &Path, peer: &PeerId, id: &str) -> PathBuf {
    let mut h = blake3::Hasher::new();
    h.update(&peer.0 .0);
    h.update(id.as_bytes());
    let key = data_encoding::HEXLOWER.encode(&h.finalize().as_bytes()[..16]);
    inbox.join(format!(".keel-partial-{key}"))
}

/// Hidden in Explorer too (the dot hides it elsewhere).
#[cfg(windows)]
fn hide(p: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN},
    };
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated path that outlives the call.
    let _ = unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) };
}
#[cfg(not(windows))]
fn hide(_: &Path) {}

/// Blocking: the staging folder of an accepted drop, resumed when an earlier session left
/// one for the same device and files, else new (meta written once).
fn prepare(peer: PeerId, id: &str, files: Vec<(String, u64)>, inbox: PathBuf) -> Result<Incoming> {
    let dir = staging(&inbox, &peer, id);
    let same = std::fs::read(dir.join("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
        .is_some_and(|m| m.peer == peer && m.files == files);
    let mut published = vec![false; files.len()];
    if same {
        let log = std::fs::read_to_string(dir.join("published")).unwrap_or_default();
        for i in log.lines().filter_map(|l| l.parse::<usize>().ok()) {
            if let Some(p) = published.get_mut(i) {
                *p = true;
            }
        }
    } else {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        hide(&dir);
        let meta = Meta {
            peer,
            files: files.clone(),
        };
        std::fs::write(dir.join("meta.json"), serde_json::to_vec(&meta)?)?;
    }
    let index = files
        .iter()
        .enumerate()
        .map(|(i, (p, _))| (p.clone(), i))
        .collect();
    let left = published.iter().filter(|p| !**p).count();
    Ok(Incoming {
        files,
        index,
        inbox,
        dir,
        published,
        left,
    })
}

/// Deletes staging folders in `inbox` that nothing touched for `older_than` (left by a
/// session that ended before its drops did). Best effort.
pub fn sweep(inbox: &Path, older_than: Duration) {
    let touched = |dir: &Path| {
        std::iter::once(std::fs::metadata(dir))
            .chain(
                std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.metadata()),
            )
            .filter_map(|m| m.ok()?.modified().ok())
            .max()
    };
    for e in std::fs::read_dir(inbox).into_iter().flatten().flatten() {
        let stale = e
            .file_name()
            .to_string_lossy()
            .starts_with(".keel-partial-")
            && e.file_type().is_ok_and(|t| t.is_dir())
            && touched(&e.path())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= older_than);
        if stale {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Makes `dir` a real directory unless something else (a file, a link…) is there: true
/// when it is one now.
fn real_dir(dir: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind;
    let made = match dir.symlink_metadata() {
        Ok(m) => return Ok(m.is_dir()),
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::create_dir(dir),
        Err(e) => return Err(e),
    };
    match made {
        Ok(()) => Ok(true),
        // A concurrent drop made it first.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(dir.symlink_metadata()?.is_dir()),
        Err(e) => Err(e),
    }
}

/// Moves the verified staging file to `inbox/rel`, or `name (n).ext` beside it when that
/// is taken; never replaces anything (no-replace rename, so two drops landing one name at
/// once both arrive). `rel`'s folders are walked down from the inbox and made one at a
/// time: a folder name held by a file becomes the first free `name (n)` folder (so the
/// offer's other files under it land there too), and a link or junction is followed only
/// to a folder really inside the inbox and outside any staging folder. Refused otherwise,
/// before anything is made.
pub(crate) fn publish(staged: &Path, inbox: &Path, rel: &str) -> Result<PathBuf> {
    let root = std::fs::canonicalize(inbox)?;
    let staging = |p: &Path| {
        p.components().any(|c| {
            c.as_os_str()
                .to_string_lossy()
                .starts_with(".keel-partial-")
        })
    };
    let mut parts: Vec<&str> = rel.split('/').collect();
    let leaf = parts.pop().unwrap_or_default();
    let mut cur = inbox.to_owned();
    for c in parts {
        ensure!(
            !c.starts_with(".keel-partial-"),
            "{rel} leads into a staging folder"
        );
        let next = cur.join(c);
        cur = if next
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            let real = std::fs::canonicalize(&next).ok();
            let inside = real
                .as_deref()
                .and_then(|r| r.strip_prefix(&root).ok())
                .filter(|_| next.is_dir())
                .ok_or_else(|| anyhow!("{rel} leads outside the inbox"))?;
            ensure!(!staging(inside), "{rel} leads into a staging folder");
            real.unwrap_or_default()
        } else if real_dir(&next)? {
            next
        } else {
            let mut free = None;
            for n in 1..10_000 {
                let p = cur.join(format!("{c} ({n})"));
                if real_dir(&p)? {
                    free = Some(p);
                    break;
                }
            }
            free.ok_or_else(|| anyhow!("no free folder name for {rel}"))?
        };
    }
    let target = cur.join(leaf);
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_owned(), format!(".{ext}")),
        _ => (name.into_owned(), String::new()),
    };
    let from = VPath::local(staged);
    for n in 0..10_000 {
        let to = match n {
            0 => target.clone(),
            n => target.with_file_name(format!("{stem} ({n}){ext}")),
        };
        match keel_vfs::LocalProvider.rename_noreplace(&from, &VPath::local(&to)) {
            Ok(()) => return Ok(to),
            Err(_) if to.symlink_metadata().is_ok() => continue,
            Err(e) => return Err(e),
        }
    }
    bail!("no free name for {rel}")
}

impl Node {
    /// A drop piece is allowed only for the device whose offer was accepted (and asking
    /// how much arrived, also once the drop completed).
    pub(crate) fn drop_permits(&self, peer: PeerId, req: &Request) -> bool {
        let (id, stat) = match req {
            Request::Write { source, .. } => (source.strip_prefix(SOURCE), false),
            Request::StatPartial { source, .. } => (source.strip_prefix(SOURCE), true),
            _ => (None, false),
        };
        id.is_some_and(|id| {
            let drops = self.drops.lock();
            match drops.get(&peer).and_then(|m| m.get(id)) {
                Some(Offer::Accepted(_)) => true,
                Some(Offer::Completed { .. }) => stat,
                _ => false,
            }
        })
    }

    fn log_drop(&self, ctx: &RequestCtx, op: &str, payload: serde_json::Value, ok: bool) {
        self.handler.log(ctx, op, payload, ok);
    }

    /// Answers at once: `Ok` (accepted, or already received), `Pending` (the user is
    /// deciding: poll with `DropStatus`) or `Denied` (declined, invalid, busy). The same
    /// device offering the same id with another file list is asked again.
    pub(crate) async fn drop_offer(
        &self,
        ctx: &RequestCtx,
        id: &str,
        files: Vec<(String, u64)>,
    ) -> Result<Response> {
        if !offer_valid(id, &files) {
            let payload = json!({"drop": id, "files": files.len()});
            self.log_drop(ctx, "drop-offer", payload, false);
            return Ok(Response::Denied("invalid drop offer".into()));
        }
        let wait = self.options.drop_answer_wait;
        // Registered before the handler is asked, so concurrent re-offers ask once.
        let (ask, replaced) = {
            let mut drops = self.drops.lock();
            let mine = drops.entry(ctx.peer).or_default();
            mine.retain(|_, o| !o.expired(wait));
            if mine.get(id).is_some_and(|o| o.same(&files)) {
                (None, None)
            } else {
                let replaced = mine.remove(id);
                let mine_pending = mine.values().filter(|o| o.pending()).count();
                let all_pending: usize = drops
                    .values()
                    .map(|m| m.values().filter(|o| o.pending()).count())
                    .sum();
                let mine = drops.entry(ctx.peer).or_default();
                if mine_pending >= PENDING_PER_DEVICE || all_pending >= PENDING_TOTAL {
                    if let Some(old) = replaced {
                        mine.insert(id.to_owned(), old);
                    }
                    drop(drops);
                    let payload = json!({"drop": id, "files": files.len()});
                    self.log_drop(ctx, "drop-offer", payload, false);
                    return Ok(Response::Denied("busy".into()));
                }
                let (tx, rx) = watch::channel(None);
                let asking = Offer::Asking {
                    files: files.clone(),
                    inbox: None,
                    answer: rx,
                    waiting: false,
                    polled: Instant::now(),
                };
                mine.insert(id.to_owned(), asking);
                (Some(tx), replaced)
            }
        };
        if let Some(Offer::Accepted(old)) = replaced {
            let _ = tokio::fs::remove_dir_all(&old.dir).await;
        }
        if ask.is_some() {
            self.withdraw_unpolled(ctx.clone(), id.to_owned());
        }
        if let Some(tx) = ask {
            let offer = IncomingDrop {
                peer: ctx.peer,
                label: ctx.label.clone(),
                id: id.to_owned(),
                files: files.clone(),
                reply: DropReply(tx),
            };
            let inbox = self.handler.drop_offer(offer);
            let mut drops = self.drops.lock();
            let mine = drops.entry(ctx.peer).or_default();
            match (inbox, mine.get_mut(id)) {
                (Some(dir), Some(Offer::Asking { inbox, .. })) => *inbox = Some(dir),
                (Some(_), _) => {}
                (None, _) => {
                    mine.remove(id);
                    drop(drops);
                    let payload = json!({"drop": id, "files": files.len()});
                    self.log_drop(ctx, "drop-offer", payload, false);
                    return Ok(Response::Denied("declined".into()));
                }
            }
        }
        self.drop_status(ctx, id, Duration::ZERO).await
    }

    /// Withdraws offer `id` of `ctx`'s device once its sender has not asked about it for
    /// `drop_answer_wait` (the prompt sees `DropReply::withdrawn`).
    fn withdraw_unpolled(&self, ctx: RequestCtx, id: String) {
        let (weak, stop) = (self.weak.clone(), self.stop.clone());
        let wait = self.options.drop_answer_wait;
        self.tasks.spawn(async move {
            let mut pause = wait;
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(pause) => {}
                }
                let Some(node) = weak.upgrade() else { return };
                let gone = {
                    let mut drops = node.drops.lock();
                    let Some(mine) = drops.get_mut(&ctx.peer) else {
                        return;
                    };
                    match mine.get(&id) {
                        Some(o @ Offer::Asking { polled, .. }) if !o.expired(wait) => {
                            pause = wait.saturating_sub(polled.elapsed()).max(wait / 4);
                            None
                        }
                        Some(Offer::Asking { .. }) => mine.remove(&id),
                        _ => return,
                    }
                };
                if let Some(offer) = gone {
                    let payload = json!({"drop": id, "files": offer.count(), "expired": true});
                    node.log_drop(&ctx, "drop-offer", payload, false);
                    return;
                }
            }
        });
    }

    /// `DropStatus`: waits up to `wait` for the user (one waiter per offer; others get
    /// `Pending` at once), then answers like `drop_offer`. Unknown: `Error`.
    pub(crate) async fn drop_status(
        &self,
        ctx: &RequestCtx,
        id: &str,
        mut wait: Duration,
    ) -> Result<Response> {
        let peer = ctx.peer;
        loop {
            let decided = {
                let mut drops = self.drops.lock();
                let Some(offer) = drops.get_mut(&peer).and_then(|m| m.get_mut(id)) else {
                    return Ok(Response::Error("no such drop".into()));
                };
                if let Offer::Asking { polled, .. } = offer {
                    *polled = Instant::now();
                }
                match offer {
                    Offer::Accepted(_) | Offer::Completed { .. } => return Ok(Response::Ok),
                    Offer::Preparing { .. } => return Ok(Response::Pending),
                    // The handler is still being asked.
                    Offer::Asking { inbox: None, .. } => return Ok(Response::Pending),
                    Offer::Asking {
                        answer, waiting, ..
                    } => {
                        let seen = *answer.borrow();
                        match seen {
                            Some(accept) => Ok(accept),
                            // Dropped unanswered: declined.
                            None if answer.has_changed().is_err() => Ok(false),
                            None if wait.is_zero() || *waiting => return Ok(Response::Pending),
                            None => {
                                *waiting = true;
                                Err(answer.clone())
                            }
                        }
                    }
                }
            };
            match decided {
                Err(mut answer) => {
                    let _waiting = Waiting {
                        drops: &self.drops,
                        peer,
                        id,
                    };
                    let _ = tokio::time::timeout(wait, answer.wait_for(Option::is_some)).await;
                    wait = Duration::ZERO;
                }
                Ok(false) => {
                    let gone = self.drops.lock().get_mut(&peer).and_then(|m| m.remove(id));
                    let n = gone.map_or(0, |o| o.count());
                    self.log_drop(ctx, "drop-offer", json!({"drop": id, "files": n}), false);
                    return Ok(Response::Denied("declined".into()));
                }
                Ok(true) => return self.accept(ctx, id).await,
            }
        }
    }

    /// The user said yes: sets up the staging folder (no lock held), then takes pieces.
    async fn accept(&self, ctx: &RequestCtx, id: &str) -> Result<Response> {
        let peer = ctx.peer;
        let (files, inbox) = {
            let mut drops = self.drops.lock();
            let Some(offer) = drops.get_mut(&peer).and_then(|m| m.get_mut(id)) else {
                return Ok(Response::Error("no such drop".into()));
            };
            let Offer::Asking {
                files,
                inbox: Some(inbox),
                ..
            } = offer
            else {
                return Ok(Response::Pending);
            };
            let (files, inbox) = (files.clone(), inbox.clone());
            *offer = Offer::Preparing {
                files: files.clone(),
            };
            (files, inbox)
        };
        let n = files.len();
        let owned = id.to_owned();
        let prepared = tokio::task::spawn_blocking(move || prepare(peer, &owned, files, inbox))
            .await
            .map_err(|e| anyhow!("staging failed: {e}"))
            .and_then(|r| r);
        let mut drops = self.drops.lock();
        let slot = drops.get_mut(&peer).and_then(|m| m.get_mut(id));
        let result = match (prepared, slot) {
            // Still wanted (not cancelled or forgotten meanwhile).
            (Ok(incoming), Some(slot @ Offer::Preparing { .. })) => {
                *slot = Offer::Accepted(incoming);
                Ok(Response::Ok)
            }
            (Ok(incoming), _) => {
                drop(drops);
                let _ = std::fs::remove_dir_all(&incoming.dir);
                return Ok(Response::Error("no such drop".into()));
            }
            // For good: a re-offer would fail the same way.
            (Err(e), _) => {
                if let Some(m) = drops.get_mut(&peer) {
                    m.remove(id);
                }
                tracing::warn!("spacedrop: staging drop {id}: {e:#}");
                Err(Response::Denied(format!(
                    "the device could not stage the drop: {e:#}"
                )))
            }
        };
        drop(drops);
        let ok = result.is_ok();
        self.log_drop(ctx, "drop-offer", json!({"drop": id, "files": n}), ok);
        Ok(result.unwrap_or_else(|denied| denied))
    }

    /// (inbox, staging folder, index, size, published) of `path` in drop `id` from `peer`.
    fn drop_file(
        &self,
        peer: PeerId,
        id: &str,
        path: &str,
    ) -> Result<(PathBuf, PathBuf, usize, u64, bool)> {
        let drops = self.drops.lock();
        let Some(Offer::Accepted(d)) = drops.get(&peer).and_then(|m| m.get(id)) else {
            bail!("no such drop");
        };
        let i = *d.index.get(path).context("not in this drop")?;
        Ok((
            d.inbox.clone(),
            d.dir.clone(),
            i,
            d.files[i].1,
            d.published[i],
        ))
    }

    pub(crate) fn drop_partial(&self, peer: PeerId, id: &str, path: &str) -> Result<Response> {
        let done = matches!(
            self.drops.lock().get(&peer).and_then(|m| m.get(id)),
            Some(Offer::Completed { .. })
        );
        if done {
            // Received in full: the sender lost a reply; nothing more to send.
            return Ok(Response::Partial {
                len: 0,
                complete: true,
            });
        }
        let (_, dir, i, size, published) = self.drop_file(peer, id, path)?;
        Ok(if published {
            Response::Partial {
                len: size,
                complete: true,
            }
        } else {
            Response::Partial {
                len: std::fs::metadata(dir.join(i.to_string())).map_or(0, |m| m.len()),
                complete: false,
            }
        })
    }

    pub(crate) async fn drop_piece(
        &self,
        ctx: &RequestCtx,
        id: &str,
        path: &str,
        body: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        at: WriteAt,
    ) -> Result<()> {
        let peer = ctx.peer;
        let (inbox, dir, i, size, published) = self.drop_file(peer, id, path)?;
        let end = at.offset + at.size;
        ensure!(!published, "already received");
        ensure!(end <= size, "piece beyond the offered size");
        ensure!(
            !at.final_ || (end == size && at.expect.is_some()),
            "bad final piece"
        );
        let piece = stage::write_piece(dir.join(i.to_string()), body, at).await?;
        if piece.done {
            return Ok(());
        }
        let (rel, marks, into) = (path.to_owned(), dir.join("published"), inbox.clone());
        let (drops, owned) = (self.drops.clone(), id.to_owned());
        let (target, finished) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut piece = piece;
            piece.verify(at.expect)?;
            let target = publish(&piece.path, &into, &rel)?;
            piece.done = true;
            // Recorded here, not after the await: the request may be dropped meanwhile,
            // and a retry of a published file would land twice.
            let finished = {
                let mut drops = drops.lock();
                let Some(m) = drops.get_mut(&peer) else {
                    return Ok((target, false));
                };
                let done = match m.get_mut(&owned) {
                    Some(Offer::Accepted(d)) if !d.published[i] => {
                        d.published[i] = true;
                        d.left -= 1;
                        // Remembered: a sender that lost this reply re-offers or asks again.
                        (d.left == 0).then(|| Offer::Completed {
                            list: list_hash(&d.files),
                            files: d.files.len(),
                            at: Instant::now(),
                        })
                    }
                    _ => None,
                };
                let finished = done.is_some();
                if let Some(done) = done {
                    m.insert(owned, done);
                }
                finished
            };
            // A restarted receiver knows which files it already published. Best effort:
            // the file is in the inbox and this session knows.
            let logged = (|| -> std::io::Result<()> {
                use std::io::Write;
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&marks)?;
                writeln!(log, "{i}")?;
                log.sync_all()
            })();
            if let Err(e) = logged {
                tracing::warn!("spacedrop: logging {} as published: {e}", marks.display());
            }
            Ok((target, finished))
        })
        .await??;
        // Skipped when the request is dropped at the await above (the file is published
        // and recorded regardless; only the log line, event and staging cleanup are lost).
        if finished {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
        let saved = target
            .strip_prefix(&inbox)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let hash = at.expect.map(|h| data_encoding::HEXLOWER.encode(&h));
        let payload = json!({"drop": id, "path": path, "saved_as": saved, "size": size,
            "blake3": hash});
        self.log_drop(ctx, "drop-received", payload, true);
        self.emit(NetEvent::DropReceived {
            peer,
            id: id.to_owned(),
            path: target,
        });
        Ok(())
    }

    /// The sender gave up: a prompt still waiting is withdrawn, staging is dropped.
    pub(crate) async fn drop_cancel(&self, ctx: &RequestCtx, id: &str) {
        let gone = self
            .drops
            .lock()
            .get_mut(&ctx.peer)
            .and_then(|m| m.remove(id));
        if let Some(offer) = gone {
            if let Offer::Accepted(d) = &offer {
                let _ = tokio::fs::remove_dir_all(&d.dir).await;
            }
            self.log_drop(ctx, "drop-cancel", json!({"drop": id}), true);
        }
    }

    /// `forget_peer`: every offer of `peer` goes (prompts withdrawn, staging deleted).
    pub(crate) fn forget_drops(&self, peer: &PeerId) {
        let gone = self.drops.lock().remove(peer).unwrap_or_default();
        for offer in gone.into_values() {
            if let Offer::Accepted(d) = offer {
                let _ = std::fs::remove_dir_all(&d.dir);
            }
        }
    }
}

/// A `DropStatus` waiting on the user: when it ends (also when the request is dropped
/// mid-wait) the offer takes waiters again and counts as just polled, so it can expire.
struct Waiting<'a> {
    drops: &'a Mutex<Drops>,
    peer: PeerId,
    id: &'a str,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut drops = self.drops.lock();
        if let Some(Offer::Asking {
            waiting, polled, ..
        }) = drops.get_mut(&self.peer).and_then(|m| m.get_mut(self.id))
        {
            *waiting = false;
            *polled = Instant::now();
        }
    }
}

// ---- sender ----

/// An error retrying cannot fix (declined, a file changed, an unsendable name).
#[derive(Debug)]
struct Permanent(String);
impl std::fmt::Display for Permanent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Permanent {}
fn permanent(msg: impl Into<String>) -> anyhow::Error {
    Permanent(msg.into()).into()
}

/// One file of a drop: where it is read from, its name on the device, its size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DropFile {
    pub src: VPath,
    pub rel: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
struct DropJob {
    id: String,
    /// This device (the node that sends).
    from: NodeId,
    peer: PeerId,
    paths: Vec<VPath>,
    /// Expanded on the first run (folders walked).
    files: Option<Vec<DropFile>>,
    /// Files before this one are on the device.
    next: usize,
    #[serde(skip)]
    sent: u64,
    /// (file index, `Response::Error`s in a row for it).
    #[serde(skip)]
    errors: (usize, u32),
}

/// Adds `e` (a file, or a folder's files) to `out`. Links are never followed inside a
/// folder (one could point at the daemon's token or keys); `top`: `e` was given itself,
/// and a link to a file is sent as that file.
fn walk(
    p: &dyn Provider,
    e: &Entry,
    rel: String,
    top: bool,
    out: &mut Vec<DropFile>,
) -> Result<()> {
    ensure!(
        out.len() < MAX_FILES,
        permanent("too many files for one drop")
    );
    match e.kind {
        Kind::Dir if !e.is_link => {
            for child in p.list_complete(&e.path)? {
                let rel = format!("{rel}/{}", child.name);
                walk(p, &child, rel, false, out)?;
            }
        }
        Kind::File if top || !e.is_link => {
            ensure!(
                valid_rel(&rel),
                permanent(format!("cannot send {rel}: the name is not portable"))
            );
            out.push(DropFile {
                src: e.path.clone(),
                rel,
                size: e.size,
            });
        }
        // Links to folders, links inside folders and dangling links are not followed.
        _ => {}
    }
    Ok(())
}

fn expand(router: &Router, paths: &[VPath]) -> Result<Vec<DropFile>> {
    let mut out = Vec::new();
    for path in paths {
        let p = router
            .provider_for(path)
            .with_context(|| format!("no provider for {}", path.display()))?;
        let e = p.stat(path)?;
        walk(p.as_ref(), &e, e.name.clone(), true, &mut out)?;
    }
    let names: HashSet<&str> = out.iter().map(|f| f.rel.as_str()).collect();
    ensure!(
        names.len() == out.len(),
        permanent("two items share a name")
    );
    ensure!(!out.is_empty(), permanent("no files to send"));
    Ok(out)
}

impl DropJob {
    fn total(&self) -> u64 {
        self.files
            .iter()
            .flatten()
            .map(|f| f.size)
            .sum::<u64>()
            .max(1)
    }

    fn done_before(&self) -> u64 {
        self.files
            .iter()
            .flatten()
            .take(self.next)
            .map(|f| f.size)
            .sum()
    }

    fn cancel_remote(&self) {
        if let Some((node, rt)) = node_for(&self.from) {
            let req = Request::DropCancel {
                id: self.id.clone(),
            };
            let _ = rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), node.request(&self.peer, req)).await
            });
        }
    }

    /// The offer; one too big for a request header fails for good (it never fits).
    fn offer(&self, files: &[DropFile]) -> Result<Request> {
        let offer = Request::DropOffer {
            id: self.id.clone(),
            files: files.iter().map(|f| (f.rel.clone(), f.size)).collect(),
        };
        ensure!(
            crate::wire::encode(&offer).is_ok(),
            permanent("too many files (or too long names) for one drop: send fewer at a time")
        );
        Ok(offer)
    }

    /// Offers the drop, then polls (`DropStatus`) while the device's user decides.
    fn offered(&self, ctx: &JobCtx, node: &Node, rt: &Handle, offer: Request) -> Result<()> {
        let asked = Instant::now();
        let mut answer = rt.block_on(node.request(&self.peer, offer))?;
        let mut told = false;
        loop {
            match answer {
                Response::Ok => return Ok(()),
                Response::Pending => {}
                Response::Denied(why) if why == "declined" => {
                    return Err(permanent("the device declined the drop"))
                }
                Response::Denied(why) => {
                    return Err(permanent(format!("the device refused the drop: {why}")))
                }
                // The device forgot the offer (it restarted): offer again.
                Response::Error(e) => bail!("the device lost the offer: {e}"),
                _ => return Err(permanent("the device could not take the drop")),
            }
            if !told {
                ctx.log("waiting for the device to accept")?;
                told = true;
            }
            ensure!(
                asked.elapsed() < GIVE_UP,
                permanent("the device did not answer the drop")
            );
            let until = Instant::now() + Duration::from_millis(250);
            while Instant::now() < until {
                if ctx.stopping() {
                    return Err(Cancelled.into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let status = Request::DropStatus {
                id: self.id.clone(),
            };
            answer = rt.block_on(node.request(&self.peer, status))?;
        }
    }

    fn attempt(&mut self, ctx: &JobCtx, router: &Router) -> Result<()> {
        let (node, rt) =
            node_for(&self.from).ok_or_else(|| anyhow!("the device link is closed"))?;
        let files = self.files.clone().expect("expanded");
        let offer = self.offer(&files)?;
        self.offered(ctx, &node, &rt, offer)?;
        while self.next < files.len() {
            self.send_file(ctx, router, &node, &rt, &files[self.next])?;
            self.next += 1;
            let progress = self.done_before() as f32 / self.total() as f32;
            ctx.cursor(json!({ "next": self.next }), progress)?;
        }
        Ok(())
    }

    fn send_file(
        &mut self,
        ctx: &JobCtx,
        router: &Router,
        node: &Node,
        rt: &Handle,
        f: &DropFile,
    ) -> Result<()> {
        let source = format!("{SOURCE}{}", self.id);
        let status = Request::StatPartial {
            source: source.clone(),
            path: f.rel.clone(),
        };
        let (len, complete) = match rt.block_on(node.request(&self.peer, status))? {
            Response::Partial { len, complete } => (len, complete),
            _ => bail!("the device lost the drop"),
        };
        if complete {
            // Delivered before (its reply was lost): logged here.
            let payload = json!({"peer": self.peer.0.to_string(), "drop": self.id,
                "path": f.rel, "from": f.src.display(), "size": f.size, "blake3": null,
                "resumed": true});
            ctx.log_op("net.drop-sent", &payload, "ok", true)?;
            return Ok(());
        }
        let offset = if len <= f.size { len } else { 0 };
        if offset > 0 {
            ctx.log(&format!("{}: resuming at {offset} bytes", f.rel))?;
        }
        let provider = router
            .provider_for(&f.src)
            .with_context(|| format!("no provider for {}", f.src.display()))?;
        let mut reader = provider.read(&f.src)?;
        let changed = || permanent(format!("{} changed while sending", f.rel));
        let mut hasher = blake3::Hasher::new();
        let skipped = std::io::copy(&mut (&mut reader).take(offset), &mut hasher)?;
        ensure!(skipped == offset, changed());
        let mut pos = offset;
        loop {
            if ctx.stopping() {
                return Err(Cancelled.into());
            }
            let n = CHUNK.min(f.size - pos);
            let mut buf = vec![0; n as usize];
            reader.read_exact(&mut buf).map_err(|_| changed())?;
            hasher.update(&buf);
            let final_ = pos + n == f.size;
            if final_ {
                ensure!(reader.read(&mut [0u8])? == 0, changed());
            }
            let at = WriteAt {
                offset: pos,
                size: n,
                final_,
                expect: final_.then(|| *hasher.finalize().as_bytes()),
            };
            let body = Box::new(std::io::Cursor::new(buf));
            match rt.block_on(node.write_stream(&self.peer, &source, &f.rel, body, at))? {
                Response::Ok => self.errors = (0, 0),
                Response::Error(e) => {
                    let n = if self.errors.0 == self.next {
                        self.errors.1 + 1
                    } else {
                        1
                    };
                    self.errors = (self.next, n);
                    ensure!(
                        n < 4,
                        permanent(format!("{}: the device keeps failing: {e}", f.rel))
                    );
                    bail!("the device reported: {e}");
                }
                _ => bail!("the device refused a piece"),
            }
            pos += n;
            self.sent += n;
            let done = self.done_before() + pos;
            ctx.progress(done as f32 / self.total() as f32)?;
            if final_ {
                let payload = json!({"peer": self.peer.0.to_string(), "drop": self.id,
                    "path": f.rel, "from": f.src.display(), "size": f.size,
                    "blake3": at.expect.map(|h| data_encoding::HEXLOWER.encode(&h))});
                ctx.log_op("net.drop-sent", &payload, "ok", true)?;
                return Ok(());
            }
        }
    }
}

impl Job for DropJob {
    fn kind(&self) -> &'static str {
        KIND
    }
    fn run(&mut self, ctx: &JobCtx) -> Result<()> {
        let router = ctx.router();
        if self.files.is_none() {
            self.files = Some(expand(&router, &self.paths)?);
            ctx.checkpoint(self.checkpoint(), 0.0)?;
        }
        let mut backoff = Duration::from_millis(500);
        let mut moved = Instant::now();
        loop {
            let sent = self.sent;
            let err = match self.attempt(ctx, &router) {
                Ok(()) => {
                    let files = self.files.as_ref().map_or(0, Vec::len);
                    ctx.set_result(json!({ "files": files, "bytes": self.total() }))?;
                    return Ok(());
                }
                Err(e) => e,
            };
            if err.is::<Cancelled>() {
                // Closing (not a cancel): the job resumes on the next open.
                if !ctx.closing() {
                    self.cancel_remote();
                }
                return Err(err);
            }
            if err.is::<Permanent>() {
                self.cancel_remote();
                return Err(err);
            }
            if self.sent > sent {
                moved = Instant::now();
                backoff = Duration::from_millis(500);
            }
            if moved.elapsed() > GIVE_UP {
                self.cancel_remote();
                return Err(err.context("no progress, giving up"));
            }
            ctx.log(&format!("link problem, retrying: {err:#}"))?;
            let until = Instant::now() + backoff;
            while Instant::now() < until {
                if ctx.stopping() {
                    if !ctx.closing() {
                        self.cancel_remote();
                    }
                    return Err(Cancelled.into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    }
    fn checkpoint(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
    fn restore(v: serde_json::Value) -> Result<Box<dyn Job>> {
        Ok(Box::new(serde_json::from_value::<DropJob>(v)?))
    }
}
