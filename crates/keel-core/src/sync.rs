//! Library sync between paired devices (spec 2.10): tags (name, color, nesting), tag
//! assignments, favorites, folder colors and icons, and what a device knows of its files'
//! content ids.
//!
//! Every local change appends an entry to `sync_log` (library schema 8): its sequence
//! number, its Lamport time and what changed ([`SyncOp`]). A peer pulls the entries after
//! the last sequence number it read ([`Library::sync_page`]) and applies them
//! ([`Library::sync_apply`]); keel-net carries the pages between devices that opted in.
//! Each key (a tag by its stable id, an assignment by tag and target, a content id or a
//! folder style by device, source and path) keeps the change with the highest (Lamport time, device id):
//! last writer wins, the same on every device. A tag made on two devices under one name
//! is one tag: both ids' changes compete for the local tag's key. Deletes are tombstones
//! kept 30 days (pruned at open and daily).
//!
//! Sync is pairwise: a device serves only its own changes, never what it received, so
//! three devices sync when each pair has the switch on. An assignment's target is a
//! content id (BLAKE3) when the file is hashed, else a path in one of the logging
//! device's own sources: a peer's path targets only ever land in this library's sources
//! of that peer (`node://<peer>/<source>/...`), never in a local folder. Folder styles
//! (`SyncOp::Style`) are path targets only. A device from before folder styles cannot
//! read them: keel-net serves them only to a puller that says it can. Collections
//! (`SyncOp::Collection`, by stable id) and their items (`SyncOp::Member`, targets like an
//! assignment's) travel the same way, to pullers that say they read them; item order
//! does not (a received item goes at the end).

use crate::collections::CollectionId;
use crate::library::Source;
use crate::styles::FolderStyle;
use crate::tags::{TagId, FAVORITES};
use crate::{Library, RecordRef};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::{atomic::Ordering, Arc},
};

/// Favorites' stable id, the same in every library.
pub const FAVORITES_UID: &str = "favorites";
/// Most entries one page carries.
pub const SYNC_PAGE: usize = 1_000;
/// Most bytes (as JSON) one page carries, well under keel-net's 1 MiB header limit.
const PAGE_BYTES: usize = 640 * 1024;
/// How often tombstones are looked at past the library's open (seconds).
const PRUNE_SECS: i64 = 24 * 3600;
/// Assignments logged per step when a library from before sync is first opened.
const SEED_CHUNK: usize = 10_000;
/// How long deletes are remembered (seconds).
pub const TOMBSTONE_SECS: i64 = 30 * 24 * 3600;
/// Lamport times above this are refused (no device gets near it; it keeps `+ 1` safe).
pub const MAX_LAMPORT: u64 = 1 << 53;
/// A received Lamport time moves this device's clock at most this far, so a device that
/// sent a huge one cannot push this device's own changes past `MAX_LAMPORT` (where every
/// other device would refuse them).
const LAMPORT_FOLLOW: u64 = MAX_LAMPORT / 2;
const MAX_NAME: usize = 256;
const MAX_COLOR: usize = 64;
const MAX_PATH: usize = 4096;

/// One change, as served to a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEntry {
    /// Its place in the serving device's log.
    pub seq: u64,
    /// Whose change it is. Informational on the wire: the receiver uses the device the
    /// connection proves.
    pub device: String,
    pub lamport: u64,
    pub op: SyncOp,
}

/// What changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncOp {
    /// A tag as it is now (created, renamed, recolored or nested); `parent` by stable id.
    Tag {
        uid: String,
        name: String,
        color: Option<String>,
        parent: Option<String>,
    },
    TagDeleted {
        uid: String,
    },
    /// A tag (Favorites: [`FAVORITES_UID`]) put on (`on`) or taken off a target.
    Assign {
        tag: String,
        target: SyncTarget,
        on: bool,
    },
    /// The logging device's file at `path` in its source `source` has content id `cas`
    /// (hex): its path-keyed assignments also reach copies of that content.
    Content {
        source: String,
        path: String,
        cas: String,
    },
    /// The logging device's folder (or file) at `path` in its source `source` has this
    /// color and icon (`crate::FolderStyle`; both None: its style was cleared).
    Style {
        source: String,
        path: String,
        color: Option<String>,
        icon: Option<String>,
    },
    /// A collection as it is now (created or renamed), by its stable id.
    Collection {
        uid: String,
        name: String,
    },
    CollectionDeleted {
        uid: String,
    },
    /// A file or folder put in (`on`) or taken out of the collection `collection` (its
    /// stable id).
    Member {
        collection: String,
        target: SyncTarget,
        on: bool,
    },
}

/// What an assignment (or a collection item) is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncTarget {
    /// Every file with this content id (64 hex digits).
    Content(String),
    /// A file or folder of the logging device: its source id and the path in it.
    Path { source: String, path: String },
}

/// One page of a device's log (`Library::sync_page`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPage {
    pub entries: Vec<SyncEntry>,
    /// More entries follow: ask again from `upto`.
    pub more: bool,
    /// The sequence number the page reaches (the next pull starts after it).
    pub upto: u64,
    /// The serving device's log: a new one (its library was made again) starts its
    /// sequence numbers over, so a puller that sees it change reads it from the start.
    #[serde(default)]
    pub epoch: String,
}

/// What `Library::sync_apply` did with a page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncApplied {
    /// Entries that won their key and were applied.
    pub applied: usize,
    /// Entries older than what this library has (or already applied).
    pub stale: usize,
    /// Entries refused (malformed or oversized).
    pub rejected: usize,
    /// The device's log is a new one: nothing was applied, pull it again from the start.
    pub restart: bool,
}

/// How far a device's log was read (`Library::sync_peers`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPeer {
    pub device: String,
    pub seq: u64,
    /// The last completed pull (unix seconds).
    pub last_sync: Option<i64>,
    /// Entries applied from it, in all.
    pub received: u64,
}

/// A direction override, embedding or isolate character: text after it can show in
/// another order than it is stored.
fn steering(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// No control or direction-override characters, at most `max` bytes.
pub(crate) fn plain(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(|c| c.is_control() || steering(c))
}

/// `s` (from an untrusted file: audio tags, font names) made fit to show: what [`plain`]
/// refuses dropped (line breaks and tabs become spaces), trimmed, at most `max` characters
/// (`…` marks a cut).
pub fn plain_text(s: &str, max: usize) -> String {
    let kept: String = s
        .chars()
        .filter(|c| !steering(*c))
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let kept = kept.trim();
    match kept.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", kept[..cut].trim_end()),
        None => kept.to_owned(),
    }
}

fn valid_uid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn valid_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Device and source ids: ASCII letters, digits, `-` and `_`, at most 128.
pub fn valid_device(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A relative slash-separated path ("" = the source's root) with no `.`, `..` or empty
/// component.
fn valid_path(p: &str) -> bool {
    p.is_empty()
        || (p.len() <= MAX_PATH
            && p.split('/').all(|c| {
                !c.is_empty() && c != "." && c != ".." && !c.contains('\\') && plain(c, MAX_PATH)
            }))
}

/// Whether `name` can be a tag name received from a device: trimmed, not empty, at most
/// 256 bytes, no control or direction-override characters.
pub fn valid_tag_name(name: &str) -> bool {
    !name.trim().is_empty() && name.trim() == name && plain(name, MAX_NAME)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

impl SyncTarget {
    fn valid(&self) -> bool {
        match self {
            SyncTarget::Content(h) => valid_hex(h),
            SyncTarget::Path { source, path } => valid_device(source) && valid_path(path),
        }
    }

    /// The end of its key: `c:<hash>` or `p:<device>:<source>:<path>`.
    fn key(&self, device: &str) -> String {
        match self {
            SyncTarget::Content(h) => format!("c:{h}"),
            SyncTarget::Path { source, path } => format!("p:{device}:{source}:{path}"),
        }
    }
}

impl SyncOp {
    fn check(&self) -> Result<()> {
        use SyncOp::*;
        let ok = match self {
            Collection { uid, name } => valid_uid(uid) && valid_tag_name(name),
            CollectionDeleted { uid } => valid_uid(uid),
            Member {
                collection, target, ..
            } => valid_uid(collection) && target.valid(),
            Tag {
                uid,
                name,
                color,
                parent,
            } => {
                valid_uid(uid)
                    && uid != FAVORITES_UID
                    && valid_tag_name(name)
                    && color.as_deref().is_none_or(|c| plain(c, MAX_COLOR))
                    && parent
                        .as_deref()
                        .is_none_or(|p| valid_uid(p) && p != FAVORITES_UID && p != uid)
            }
            TagDeleted { uid } => valid_uid(uid) && uid != FAVORITES_UID,
            Assign { tag, target, .. } => valid_uid(tag) && target.valid(),
            Content { source, path, cas } => {
                valid_device(source) && valid_path(path) && valid_hex(cas)
            }
            Style {
                source,
                path,
                color,
                icon,
            } => {
                let style = FolderStyle {
                    color: color.clone(),
                    icon: icon.clone(),
                };
                valid_device(source) && valid_path(path) && style.check().is_ok()
            }
        };
        ensure!(ok, "invalid sync entry");
        Ok(())
    }

    /// The key it competes for. `device` is whose namespace a path is in ("" = this
    /// device).
    fn key(&self, device: &str) -> String {
        self.key_as(device, None)
    }

    /// The tag it is about, if any.
    fn tag_ref(&self) -> Option<&str> {
        match self {
            SyncOp::Tag { uid, .. } | SyncOp::TagDeleted { uid } => Some(uid),
            SyncOp::Assign { tag, .. } => Some(tag),
            SyncOp::Content { .. }
            | SyncOp::Style { .. }
            | SyncOp::Collection { .. }
            | SyncOp::CollectionDeleted { .. }
            | SyncOp::Member { .. } => None,
        }
    }

    /// `key`, with the tag named by `tag` (the local stable id of a merged tag, so every
    /// device's change of one tag competes for one key) when given.
    fn key_as(&self, device: &str, tag: Option<&str>) -> String {
        match self {
            SyncOp::Tag { uid, .. } | SyncOp::TagDeleted { uid } => {
                format!("tag:{}", tag.unwrap_or(uid))
            }
            SyncOp::Assign { tag: t, target, .. } => {
                format!("as:{}:{}", tag.unwrap_or(t), target.key(device))
            }
            SyncOp::Collection { uid, .. } | SyncOp::CollectionDeleted { uid } => {
                format!("co:{uid}")
            }
            SyncOp::Member {
                collection, target, ..
            } => format!("cm:{collection}:{}", target.key(device)),
            SyncOp::Content { source, path, .. } => format!("ct:{device}:{source}:{path}"),
            SyncOp::Style { source, path, .. } => format!("st:{device}:{source}:{path}"),
        }
    }

    /// False for tombstones (a deleted tag, an assignment taken off).
    fn live(&self) -> bool {
        match self {
            SyncOp::TagDeleted { .. } | SyncOp::CollectionDeleted { .. } => false,
            SyncOp::Assign { on, .. } | SyncOp::Member { on, .. } => *on,
            SyncOp::Tag { .. } | SyncOp::Content { .. } | SyncOp::Collection { .. } => true,
            SyncOp::Style { color, icon, .. } => color.is_some() || icon.is_some(),
        }
    }
}

/// A local change to log: its key, what changed, and whether peers are served it (a
/// change to another device's file without a content id stays here).
pub(crate) struct Change {
    key: String,
    op: SyncOp,
    serve: bool,
}

impl Change {
    fn local(op: SyncOp) -> Change {
        Change {
            key: op.key(""),
            op,
            serve: true,
        }
    }
}

/// What a page changed that received assignments may now reach.
#[derive(Default)]
struct Touched {
    /// Tags (local stable ids) that arrived or changed.
    tags: HashSet<String>,
    /// Files whose content id arrived: the end of their path keys.
    paths: HashSet<String>,
    /// Collections (stable ids) that arrived or changed.
    collections: HashSet<String>,
}

/// A `node://<device>/<source>/<sub>` root: (device, source, sub).
fn node_root(src: &Source) -> Option<(String, String, String)> {
    let root = &src.def.root;
    if root.scheme != "node" {
        return None;
    }
    let rest = root.path.trim_matches('/');
    let (source, sub) = rest.split_once('/').unwrap_or((rest, ""));
    (!source.is_empty()).then(|| (root.authority.clone(), source.to_owned(), sub.to_owned()))
}

/// Where `device`'s file at `path` in its source `source` is in `src` (a source of that
/// device's folder), relative to `src`'s root; None when `src` does not hold it.
fn rel_on_device(src: &Source, device: &str, source: &str, path: &str) -> Option<String> {
    let (d, s, sub) = node_root(src)?;
    if d != device || s != source {
        return None;
    }
    if sub.is_empty() {
        Some(path.to_owned())
    } else if path == sub {
        Some(String::new())
    } else {
        path.strip_prefix(&sub)?
            .strip_prefix('/')
            .map(str::to_owned)
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}/{b}"),
    }
}

impl Library {
    /// This device's id (the keel-net node's), which breaks ties between devices' changes.
    pub fn set_sync_device(&self, id: &str) -> Result<()> {
        if self.shared.db.meta("sync_device")?.as_deref() != Some(id) {
            self.shared.db.set_meta("sync_device", id)?;
        }
        Ok(())
    }

    fn sync_device(&self) -> Result<String> {
        Ok(self.shared.db.meta("sync_device")?.unwrap_or_default())
    }

    pub(crate) fn tag_uid(&self, id: TagId) -> Result<String> {
        self.shared
            .db
            .get()?
            .query_row("SELECT uid FROM tag WHERE id = ?1", [id], |r| r.get(0))
            .with_context(|| format!("no tag {id}"))
    }

    /// The tag as it is now, as a change to log.
    pub(crate) fn tag_change(&self, id: TagId) -> Result<Change> {
        let c = self.shared.db.get()?;
        let op = c.query_row(
            "SELECT t.uid, t.name, t.color, p.uid FROM tag t LEFT JOIN tag p ON p.id = t.parent
             WHERE t.id = ?1",
            [id],
            |r| {
                Ok(SyncOp::Tag {
                    uid: r.get(0)?,
                    name: r.get(1)?,
                    color: r.get(2)?,
                    parent: r.get(3)?,
                })
            },
        )?;
        Ok(Change::local(op))
    }

    pub(crate) fn tag_deleted(&self, uid: String) -> Change {
        Change::local(SyncOp::TagDeleted { uid })
    }

    /// The assignment changes for records of `src` whose tag `uid` was put on or taken
    /// off: by content id when the file is hashed, else by path. A file of another
    /// device's source without a content id is kept by that device's path and never
    /// served (a device only sends paths in its own sources). Taking a tag off a hashed
    /// file also takes off its path entry while that is on (it was put on before the file
    /// was hashed), so neither device puts it back through the path.
    pub(crate) fn assign_changes(
        &self,
        uid: &str,
        src: &Source,
        records: &[i64],
        on: bool,
    ) -> Result<Vec<Change>> {
        self.target_changes(src, records, on, |target| SyncOp::Assign {
            tag: uid.to_owned(),
            target,
            on,
        })
    }

    /// `assign_changes` for any change about a target (`op` makes it): the targets of
    /// records of `src`, put on (`on`) or taken off.
    pub(crate) fn target_changes(
        &self,
        src: &Source,
        records: &[i64],
        on: bool,
        op: impl Fn(SyncTarget) -> SyncOp,
    ) -> Result<Vec<Change>> {
        let node = if src.is_device() {
            node_root(src)
        } else {
            None
        };
        let c = src.store.get()?;
        let mut stmt =
            c.prepare_cached("SELECT path, cas_id, remote_cas FROM record WHERE id = ?1")?;
        let db = self.shared.db.get()?;
        let mut path_on =
            db.prepare_cached("SELECT EXISTS(SELECT 1 FROM sync_key WHERE key = ?1 AND live = 1)")?;
        let mut out = Vec::new();
        for id in records {
            type Row = (String, Option<Vec<u8>>, Option<Vec<u8>>);
            let row: Option<Row> = stmt
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((path, cas, remote_cas)) = row else {
                continue;
            };
            // A device source's content ids are that device's word (`remote_cas`).
            let cas = if src.is_device() { remote_cas } else { cas };
            let by_path = match &node {
                Some((device, source, sub)) => Some((
                    SyncTarget::Path {
                        source: source.clone(),
                        path: join(sub, &path),
                    },
                    device.clone(),
                    false,
                )),
                None if src.is_device() => None,
                None => Some((
                    SyncTarget::Path {
                        source: src.id.0.clone(),
                        path,
                    },
                    String::new(),
                    true,
                )),
            };
            let mut push = |target, device: &str, serve| {
                let op = op(target);
                out.push(Change {
                    key: op.key(device),
                    op,
                    serve,
                });
            };
            match (cas, by_path) {
                (Some(h), by_path) if h.len() == 32 => {
                    push(SyncTarget::Content(hex(&h)), "", true);
                    if let Some((target, device, serve)) = by_path.filter(|_| !on) {
                        let key = op(target.clone()).key(&device);
                        if path_on.query_row([key], |r| r.get::<_, bool>(0))? {
                            push(target, &device, serve);
                        }
                    }
                }
                (_, Some((target, device, serve))) => push(target, &device, serve),
                _ => {}
            }
        }
        Ok(out)
    }

    /// Appends local changes to the log (one Lamport tick each) and makes them their keys'
    /// winners. ponytail: the edit and its log entry are two transactions; a crash between
    /// them leaves that one edit unsynced until it is made again.
    pub(crate) fn log_sync(&self, changes: Vec<Change>) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut c = self.shared.db.get()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut lamport: u64 = tx
            .query_row("SELECT value FROM meta WHERE key = 'lamport'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let ts = crate::now();
        {
            let mut log = tx.prepare_cached(
                "INSERT INTO sync_log(lamport, key, op, live, ts) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut win = tx.prepare_cached(
                "INSERT OR REPLACE INTO sync_key(key, lamport, device, op, live, ts)
                 VALUES (?1, ?2, '', ?3, ?4, ?5)",
            )?;
            for ch in changes {
                lamport += 1;
                let op = serde_json::to_string(&ch.op)?;
                let live = ch.op.live();
                if ch.serve {
                    log.execute(params![lamport as i64, ch.key, op, live, ts])?;
                }
                win.execute(params![ch.key, lamport as i64, op, live, ts])?;
            }
        }
        crate::db::set_meta(&tx, "lamport", &lamport.to_string())?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets this device's assignments of a tag it deleted (its tombstone stands for
    /// them). Received ones stay: they apply again if a later change of another device
    /// brings the tag back.
    pub(crate) fn forget_assignments(&self, uid: &str) -> Result<()> {
        self.forget_under(&format!("as:{uid}"))
    }

    /// Forgets this device's entries whose key is under `prefix` (`as:<tag>`,
    /// `cm:<collection>`).
    fn forget_under(&self, prefix: &str) -> Result<()> {
        // ';' sorts right after ':'.
        let (from, to) = (format!("{prefix}:"), format!("{prefix};"));
        let c = self.shared.db.get()?;
        c.execute(
            "DELETE FROM sync_key WHERE key >= ?1 AND key < ?2 AND device = ''",
            [&from, &to],
        )?;
        c.execute(
            "DELETE FROM sync_log WHERE key >= ?1 AND key < ?2",
            [&from, &to],
        )?;
        Ok(())
    }

    /// Stand-ins for the other devices' stable ids merged into tag `id`, which is going:
    /// tombstones kept here (never served), so their older changes stay deleted.
    pub(crate) fn alias_tombstones(&self, id: TagId) -> Result<Vec<Change>> {
        let c = self.shared.db.get()?;
        let mut stmt = c.prepare("SELECT uid FROM tag_alias WHERE tag = ?1")?;
        let uids = stmt.query_map([id], |r| r.get::<_, String>(0))?;
        uids.map(|uid| {
            let op = SyncOp::TagDeleted { uid: uid? };
            Ok(Change {
                key: op.key(""),
                op,
                serve: false,
            })
        })
        .collect()
    }

    /// The local stable id of the tag `uid` names (itself when it names none).
    fn canon_uid(&self, uid: &str) -> Result<String> {
        let found: Option<String> = self
            .shared
            .db
            .get()?
            .query_row(
                "SELECT uid FROM tag WHERE uid = ?1
                 UNION ALL SELECT t.uid FROM tag_alias a JOIN tag t ON t.id = a.tag WHERE a.uid = ?1
                 LIMIT 1",
                [uid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.unwrap_or_else(|| uid.to_owned()))
    }

    /// The tag here a received tag `name` under `parent` is the same as (made on both
    /// devices): one of the same name among the same parent's children.
    fn same_tag(&self, name: &str, parent: Option<TagId>) -> Result<Option<TagId>> {
        Ok(self
            .shared
            .db
            .get()?
            .query_row(
                "SELECT id FROM tag WHERE coalesce(parent, 0) = coalesce(?1, 0)
                     AND name = ?2 COLLATE NOCASE AND id <> ?3",
                params![parent, name, FAVORITES],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// A received tag never seen before that has the name of a tag here becomes that tag
    /// (an alias) before it competes, so both devices' later changes of it compete for one
    /// key. Assignments that came before it move to that key (the later one stays). True
    /// when it merged.
    fn merge_received(&self, op: &SyncOp) -> Result<bool> {
        let SyncOp::Tag {
            uid, name, parent, ..
        } = op
        else {
            return Ok(false);
        };
        if self.resolve_uid(uid)?.is_some() {
            return Ok(false);
        }
        let seen: bool = self.shared.db.get()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_key WHERE key = ?1)",
            [format!("tag:{uid}")],
            |r| r.get(0),
        )?;
        if seen {
            return Ok(false);
        }
        let parent = match parent {
            Some(p) => match self.resolve_uid(p)? {
                Some(p) => Some(p).filter(|p| *p != FAVORITES),
                // Its parent has not arrived: its siblings are not known yet.
                None => return Ok(false),
            },
            None => None,
        };
        let Some(id) = self.same_tag(name, parent)? else {
            return Ok(false);
        };
        let to = self.tag_uid(id)?;
        let me = self.sync_device()?;
        let mut c = self.shared.db.get()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR REPLACE INTO tag_alias(uid, tag) VALUES (?1, ?2)",
            params![uid, id],
        )?;
        type Row = (String, i64, String, String, bool, i64);
        let rows: Vec<Row> = {
            let mut stmt = tx.prepare(
                "SELECT key, lamport, device, op, live, ts FROM sync_key WHERE key >= ?1 AND key < ?2",
            )?;
            let rows = stmt.query_map([format!("as:{uid}:"), format!("as:{uid};")], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (key, lamport, device, op, live, ts) in rows {
            let moved = format!("as:{to}:{}", &key[4 + uid.len()..]);
            let held: Option<(i64, String)> = tx
                .query_row(
                    "SELECT lamport, device FROM sync_key WHERE key = ?1",
                    [&moved],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let who = |d: &str| {
                if d.is_empty() {
                    me.clone()
                } else {
                    d.to_owned()
                }
            };
            if held.is_none_or(|(l, d)| (lamport, who(&device)) > (l, who(&d))) {
                tx.execute(
                    "INSERT OR REPLACE INTO sync_key(key, lamport, device, op, live, ts)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![moved, lamport, device, op, live, ts],
                )?;
            }
            tx.execute("DELETE FROM sync_key WHERE key = ?1", [&key])?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Once per library, in the first Keel that reads folder styles: every device's log is
    /// read again from its start. An older Keel pulled it without the folder styles (the
    /// serving device leaves them out for a puller that cannot read them) and its position
    /// moved past them; applying an entry twice changes nothing.
    pub(crate) fn sync_reread_for_styles(&self) -> Result<()> {
        self.sync_reread_once("sync_styles_read")
    }

    /// `sync_reread_for_styles` for collections (an older Keel pulled without them).
    pub(crate) fn sync_reread_for_collections(&self) -> Result<()> {
        self.sync_reread_once("sync_collections_read")
    }

    fn sync_reread_once(&self, flag: &str) -> Result<()> {
        if self.shared.db.meta(flag)?.is_some() {
            return Ok(());
        }
        (self.shared.db.get()?).execute("UPDATE sync_peer SET seq = 0", [])?;
        self.shared.db.set_meta(flag, "1")
    }

    /// The collection `id` as it is now, as a change to log.
    pub(crate) fn collection_change(&self, id: CollectionId) -> Result<Change> {
        let (uid, name) = self
            .shared
            .db
            .get()?
            .query_row(
                "SELECT uid, name FROM collection WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .with_context(|| format!("no collection {id}"))?;
        Ok(Change::local(SyncOp::Collection { uid, name }))
    }

    /// The item changes for `records` put in (`on`) or taken out of the collection `uid`,
    /// with targets as `assign_changes` makes them.
    pub(crate) fn member_changes(
        &self,
        uid: &str,
        records: &[RecordRef],
        on: bool,
    ) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        for group in records.chunk_by(|a, b| a.source == b.source) {
            let Some(src) = self.source(&group[0].source) else {
                continue;
            };
            let ids: Vec<i64> = group.iter().map(|r| r.id).collect();
            out.extend(
                self.target_changes(&src, &ids, on, |target| SyncOp::Member {
                    collection: uid.to_owned(),
                    target,
                    on,
                })?,
            );
        }
        Ok(out)
    }

    /// Logs the collection `uid` deleted here: its items' entries go (the tombstone
    /// stands for them).
    pub(crate) fn log_collection_deleted(&self, uid: &str) -> Result<()> {
        let uid = uid.to_owned();
        self.log_sync(vec![Change::local(SyncOp::CollectionDeleted {
            uid: uid.clone(),
        })])?;
        self.forget_under(&format!("cm:{uid}"))
    }

    /// Once per library: logs the collections and items that existed before collections
    /// synced.
    pub(crate) fn sync_seed_collections(&self) -> Result<()> {
        if self.shared.db.meta("sync_collections_seeded")?.is_some() {
            return Ok(());
        }
        for c in self.collections()? {
            let uid = self.collection_uid(c.id)?;
            let mut changes = vec![self.collection_change(c.id)?];
            changes.extend(self.member_changes(&uid, &self.item_refs(c.id)?, true)?);
            self.log_sync(changes)?;
        }
        self.shared.db.set_meta("sync_collections_seeded", "1")
    }

    /// Once per library: logs the tags and assignments that existed before sync, so a
    /// device that syncs later gets them too.
    pub(crate) fn sync_seed(&self) -> Result<()> {
        self.sync_seed_in(SEED_CHUNK)
    }

    /// `sync_seed`, logging the assignments `chunk` links at a time (a library with a
    /// million of them is not held in memory at once). Interrupted, it starts over at the
    /// next open; what it logged twice is one key.
    pub(crate) fn sync_seed_in(&self, chunk: usize) -> Result<()> {
        if self.shared.db.meta("sync_seeded")?.is_some() {
            return Ok(());
        }
        let mut changes = Vec::new();
        // Parents before their children.
        let mut tags = self.tags()?;
        let mut done: HashSet<TagId> = HashSet::new();
        while !tags.is_empty() {
            let i = tags
                .iter()
                .position(|t| t.parent.is_none_or(|p| done.contains(&p)))
                .unwrap_or(0);
            let t = tags.remove(i);
            done.insert(t.id);
            changes.push(self.tag_change(t.id)?);
        }
        self.log_sync(changes)?;
        let uids: std::collections::HashMap<TagId, String> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare("SELECT id, uid FROM tag")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        for src in &sources {
            let mut after = (i64::MIN, i64::MIN);
            loop {
                let mut links: Vec<(i64, TagId)> = {
                    let c = src.store.get()?;
                    let mut stmt = c.prepare_cached(
                        "SELECT record, tag FROM record_tag WHERE (record, tag) > (?1, ?2)
                         ORDER BY record, tag LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![after.0, after.1, chunk as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                let Some(&last) = links.last() else { break };
                after = last;
                links.sort_by_key(|l| l.1);
                let mut changes = Vec::new();
                for group in links.chunk_by(|a, b| a.1 == b.1) {
                    let Some(uid) = uids.get(&group[0].1) else {
                        continue;
                    };
                    let ids: Vec<i64> = group.iter().map(|l| l.0).collect();
                    changes.extend(self.assign_changes(uid, src, &ids, true)?);
                }
                self.log_sync(changes)?;
            }
        }
        self.shared.db.set_meta("sync_seeded", "1")
    }

    /// Drops log entries a later local entry of the same key replaced, and tombstones (in
    /// the log and as winners) older than `TOMBSTONE_SECS`.
    pub(crate) fn sync_prune(&self) -> Result<()> {
        let now = crate::now();
        self.sync_prune_before(now - TOMBSTONE_SECS)?;
        self.shared.db.set_meta("sync_pruned", &now.to_string())
    }

    /// `sync_prune` once a day, as pages are served and applied (a device that runs for
    /// weeks still lets its tombstones go).
    fn sync_prune_due(&self) -> Result<()> {
        let last: i64 = self
            .shared
            .db
            .meta("sync_pruned")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if crate::now() - last >= PRUNE_SECS {
            self.sync_prune()?;
        }
        Ok(())
    }

    /// This device's log's id (`SyncPage::epoch`), made with its first page.
    fn sync_epoch(&self) -> Result<String> {
        if let Some(epoch) = self.shared.db.meta("sync_epoch")? {
            return Ok(epoch);
        }
        let c = self.shared.db.get()?;
        c.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('sync_epoch', lower(hex(randomblob(16))))",
            [],
        )?;
        Ok(
            c.query_row("SELECT value FROM meta WHERE key = 'sync_epoch'", [], |r| {
                r.get(0)
            })?,
        )
    }

    pub(crate) fn sync_prune_before(&self, cutoff: i64) -> Result<()> {
        let mut c = self.shared.db.get()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM sync_log WHERE seq NOT IN (SELECT max(seq) FROM sync_log GROUP BY key)",
            [],
        )?;
        tx.execute("DELETE FROM sync_log WHERE live = 0 AND ts < ?1", [cutoff])?;
        tx.execute("DELETE FROM sync_key WHERE live = 0 AND ts < ?1", [cutoff])?;
        tx.commit()?;
        Ok(())
    }

    /// This device's log after `since`: at most `limit` entries (and `SYNC_PAGE`), fewer
    /// when they would not fit a page. Their `device` is "" (the caller names this
    /// device).
    pub fn sync_page(&self, since: u64, limit: usize) -> Result<SyncPage> {
        self.sync_prune_due()?;
        self.note_content()?;
        self.note_styles()?;
        let epoch = self.sync_epoch()?;
        let limit = limit.clamp(1, SYNC_PAGE);
        let c = self.shared.db.get()?;
        let mut stmt = c.prepare_cached(
            "SELECT seq, lamport, op FROM sync_log WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        let since_row = i64::try_from(since).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![since_row, limit as i64 + 1], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut page = SyncPage {
            upto: since,
            epoch,
            ..SyncPage::default()
        };
        let mut bytes = 0;
        for row in rows {
            let (seq, lamport, op) = row?;
            bytes += op.len() + 64;
            if page.entries.len() == limit || (bytes > PAGE_BYTES && !page.entries.is_empty()) {
                page.more = true;
                break;
            }
            // An entry this version cannot read is skipped (a newer version's kind).
            if let Ok(op) = serde_json::from_str(&op) {
                page.entries.push(SyncEntry {
                    seq: seq as u64,
                    device: String::new(),
                    lamport: lamport as u64,
                    op,
                });
            }
            page.upto = seq as u64;
        }
        Ok(page)
    }

    /// Where the next pull from `device` starts (its last sequence number read).
    pub fn sync_since(&self, device: &str) -> Result<u64> {
        let seq: Option<i64> = self
            .shared
            .db
            .get()?
            .query_row(
                "SELECT seq FROM sync_peer WHERE device = ?1",
                [device],
                |r| r.get(0),
            )
            .optional()?;
        Ok(seq.unwrap_or(0).max(0) as u64)
    }

    /// Every device whose log this library read.
    pub fn sync_peers(&self) -> Result<Vec<SyncPeer>> {
        let c = self.shared.db.get()?;
        let mut stmt =
            c.prepare("SELECT device, seq, last_sync, received FROM sync_peer ORDER BY device")?;
        let rows = stmt.query_map([], |r| {
            Ok(SyncPeer {
                device: r.get(0)?,
                seq: r.get::<_, i64>(1)? as u64,
                last_sync: r.get(2)?,
                received: r.get::<_, i64>(3)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Applies a page pulled from `device` (its id as the connection proved it): each
    /// entry that wins its key goes through the same code as a local edit (without being
    /// logged again), then `device`'s position moves to `page.upto`. A page from a new
    /// log of `device` (`SyncPage::epoch` changed) applies nothing and moves the position
    /// back to the start (`SyncApplied::restart`).
    pub fn sync_apply(&self, device: &str, page: &SyncPage) -> Result<SyncApplied> {
        ensure!(valid_device(device), "invalid device id");
        let me = self.sync_device()?;
        ensure!(device != me, "a device does not sync with itself");
        ensure!(
            page.entries.len() <= SYNC_PAGE,
            "too many entries in one page"
        );
        ensure!(
            page.epoch.is_empty() || valid_uid(&page.epoch),
            "invalid sync log id"
        );
        let mut done = SyncApplied::default();
        if !page.epoch.is_empty() {
            let known_key = format!("sync_epoch:{device}");
            let known = self.shared.db.meta(&known_key)?;
            if known.as_deref() != Some(page.epoch.as_str()) {
                // The position goes back before the new log is saved: a failure between
                // them never leaves the new log read on from the old position.
                if known.is_some() {
                    self.shared
                        .db
                        .get()?
                        .execute("UPDATE sync_peer SET seq = 0 WHERE device = ?1", [device])?;
                    done.restart = true;
                }
                self.shared.db.set_meta(&known_key, &page.epoch)?;
                if done.restart {
                    return Ok(done);
                }
            }
        }
        let mut tags_changed = false;
        let mut touched = Touched::default();
        for e in &page.entries {
            if e.lamport > MAX_LAMPORT || e.op.check().is_err() {
                done.rejected += 1;
                continue;
            }
            let merged = self.merge_received(&e.op)?;
            let canon = match e.op.tag_ref() {
                Some(uid) => Some(self.canon_uid(uid)?),
                None => None,
            };
            if merged {
                touched.tags.extend(canon.clone());
            }
            let key = e.op.key_as(device, canon.as_deref());
            let c = self.shared.db.get()?;
            c.execute(
                "INSERT INTO meta(key, value) VALUES ('lamport', ?1) ON CONFLICT(key) DO
                 UPDATE SET value = max(CAST(value AS INTEGER), CAST(excluded.value AS INTEGER))",
                [e.lamport.min(LAMPORT_FOLLOW).to_string()],
            )?;
            let winner: Option<(i64, String)> = c
                .query_row(
                    "SELECT lamport, device FROM sync_key WHERE key = ?1",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            // An assignment of a deleted tag (an item of a deleted collection) stays deleted.
            let owner = match (&e.op, &canon) {
                (SyncOp::Assign { .. }, Some(tag)) => Some(format!("tag:{tag}")),
                (SyncOp::Member { collection, .. }, _) => Some(format!("co:{collection}")),
                _ => None,
            };
            let dead_owner = match owner {
                Some(owner) => {
                    c.query_row("SELECT live FROM sync_key WHERE key = ?1", [owner], |r| {
                        r.get::<_, bool>(0)
                    })
                    .optional()?
                        == Some(false)
                }
                None => false,
            };
            let wins = !dead_owner
                && winner.clone().is_none_or(|(lamport, d)| {
                    let d = if d.is_empty() {
                        me.as_str()
                    } else {
                        d.as_str()
                    };
                    (e.lamport, device) > (lamport as u64, d)
                });
            if !wins {
                done.stale += 1;
                continue;
            }
            drop(c);
            // Applied before it is stored as the winner: a failed apply is retried on the
            // next pull instead of counting as stale.
            tags_changed |= self.apply_op(device, &e.op, e.lamport)?;
            // A row the apply wrote itself (a tombstone this device logs) stays.
            let (held_lamport, held_device) = winner.unzip();
            self.shared.db.get()?.execute(
                "INSERT INTO sync_key(key, lamport, device, op, live, ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET lamport = excluded.lamport,
                     device = excluded.device, op = excluded.op, live = excluded.live,
                     ts = excluded.ts
                 WHERE sync_key.lamport IS ?7 AND sync_key.device IS ?8",
                params![
                    key,
                    e.lamport as i64,
                    device,
                    serde_json::to_string(&e.op)?,
                    e.op.live(),
                    crate::now(),
                    held_lamport,
                    held_device
                ],
            )?;
            match &e.op {
                SyncOp::Tag { uid, .. } => {
                    touched.tags.insert(self.canon_uid(uid)?);
                }
                SyncOp::Content { source, path, .. } => {
                    touched.paths.insert(format!(":p:{device}:{source}:{path}"));
                }
                SyncOp::Collection { uid, .. } => {
                    touched.collections.insert(uid.clone());
                }
                _ => {}
            }
            done.applied += 1;
        }
        if tags_changed {
            self.fix_parents()?;
            self.mirror_all()?;
        }
        let revision = self.protection_revision();
        let recounted = self.shared.sync_reapplied.swap(revision, Ordering::SeqCst) != revision;
        if recounted {
            self.sync_reapply()?;
        } else {
            self.reapply_touched(device, &touched)?;
        }
        self.sync_prune_due()?;
        self.shared.db.get()?.execute(
            "INSERT INTO sync_peer(device, seq, last_sync, received) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(device) DO UPDATE SET seq = max(seq, excluded.seq),
                 last_sync = excluded.last_sync, received = received + excluded.received",
            params![
                device,
                i64::try_from(page.upto).unwrap_or(i64::MAX),
                crate::now(),
                done.applied as i64
            ],
        )?;
        Ok(done)
    }

    /// The local tag a stable id names (its own, or the one it was merged into).
    fn resolve_uid(&self, uid: &str) -> Result<Option<TagId>> {
        Ok(self
            .shared
            .db
            .get()?
            .query_row(
                "SELECT id FROM tag WHERE uid = ?1
                 UNION ALL SELECT tag FROM tag_alias WHERE uid = ?1 AND tag IN (SELECT id FROM tag)
                 LIMIT 1",
                [uid],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// `name`, or `name (2)`, `name (3)`… when a sibling under `parent` other than
    /// `except` has it.
    fn free_name(
        &self,
        name: &str,
        parent: Option<TagId>,
        except: Option<TagId>,
    ) -> Result<String> {
        let c = self.shared.db.get()?;
        free_name_by(name, |n| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tag WHERE coalesce(parent, 0) = coalesce(?1, 0)
                     AND name = ?2 COLLATE NOCASE AND id <> coalesce(?3, 0))",
                params![parent, n, except],
                |r| r.get(0),
            )?)
        })
    }

    /// The collection `uid` names here.
    pub(crate) fn collection_by_uid(&self, uid: &str) -> Result<Option<CollectionId>> {
        Ok(self
            .shared
            .db
            .get()?
            .query_row("SELECT id FROM collection WHERE uid = ?1", [uid], |r| {
                r.get(0)
            })
            .optional()?)
    }
}

/// `name`, or `name (2)`, `name (3)`… while `taken` says it is, cut (on a character) to
/// stay within the name limit.
fn free_name_by(name: &str, taken: impl Fn(&str) -> Result<bool>) -> Result<String> {
    let mut candidate = name.to_owned();
    let mut n = 2;
    while taken(&candidate)? {
        // The name is cut (on a character) so it stays within the name limit.
        let suffix = format!(" ({n})");
        let mut end = name.len().min(MAX_NAME.saturating_sub(suffix.len()));
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        candidate = format!("{}{suffix}", &name[..end]);
        n += 1;
    }
    Ok(candidate)
}

impl Library {
    /// One winning remote change (at Lamport time `lamport`). True when the tag
    /// definitions changed.
    fn apply_op(&self, device: &str, op: &SyncOp, lamport: u64) -> Result<bool> {
        match op {
            SyncOp::Collection { uid, name } => {
                // shortcut: a collection made on two devices under one name stays two (the
                // received one gets a free name), when people want them merged, merge by
                // name as tags do (`merge_received`).
                let c = self.shared.db.get()?;
                let name = free_name_by(name, |n| {
                    Ok(c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM collection
                             WHERE name = ?1 COLLATE NOCASE AND uid IS NOT ?2)",
                        params![n, uid],
                        |r| r.get(0),
                    )?)
                })?;
                c.execute(
                    "INSERT INTO collection(name, uid) VALUES (?1, ?2)
                     ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
                    params![name, uid],
                )?;
                Ok(false)
            }
            SyncOp::CollectionDeleted { uid } => {
                if let Some(id) = self.collection_by_uid(uid)? {
                    self.delete_collection_rows(id)?;
                }
                // Its items go with it, received ones too.
                let c = self.shared.db.get()?;
                c.execute(
                    "DELETE FROM sync_key WHERE key >= ?1 AND key < ?2",
                    [format!("cm:{uid}:"), format!("cm:{uid};")],
                )?;
                // What this device served of it goes too, with a tombstone of its own (as
                // a deleted tag's), so a device pairing later does not get it back. Items
                // count: a device that only served items of it must say it is gone too.
                let served: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sync_log WHERE key = ?1
                         OR (key >= ?2 AND key < ?3))",
                    [
                        format!("co:{uid}"),
                        format!("cm:{uid}:"),
                        format!("cm:{uid};"),
                    ],
                    |r| r.get(0),
                )?;
                drop(c);
                self.forget_under(&format!("cm:{uid}"))?;
                if served {
                    self.log_sync(vec![Change::local(op.clone())])?;
                }
                Ok(false)
            }
            SyncOp::Member {
                collection,
                target,
                on,
            } => {
                // A collection not known yet: applied once it arrives (`sync_reapply`).
                if let Some(id) = self.collection_by_uid(collection)? {
                    let key = format!("cm:{collection}");
                    let records = self.records_for(device, target, &key, lamport)?;
                    match on {
                        true => self.add_items(id, &records)?,
                        false => self.remove_items(id, &records)?,
                    };
                }
                Ok(false)
            }
            SyncOp::Tag {
                uid,
                name,
                color,
                parent,
            } => {
                // `waiting`: the parent has not arrived; `fix_parents` nests it later.
                let (parent, waiting) = match parent {
                    Some(p) => match self.resolve_uid(p)? {
                        Some(p) => (Some(p).filter(|p| *p != FAVORITES), false),
                        None => (None, true),
                    },
                    None => (None, false),
                };
                match self.resolve_uid(uid)? {
                    Some(FAVORITES) => Ok(false),
                    Some(id) => {
                        let parent = match waiting {
                            true => self.shared.db.get()?.query_row(
                                "SELECT parent FROM tag WHERE id = ?1",
                                [id],
                                |r| r.get(0),
                            )?,
                            false => parent,
                        };
                        let parent = match parent {
                            Some(p) if self.tag_tree(id)?.contains(&p) => None,
                            p => p,
                        };
                        let name = self.free_name(name, parent, Some(id))?;
                        self.shared.db.get()?.execute(
                            "UPDATE tag SET name = ?2, color = ?3, parent = ?4 WHERE id = ?1",
                            params![id, name, color, parent],
                        )?;
                        Ok(true)
                    }
                    None => {
                        let same = match waiting {
                            true => None,
                            false => self.same_tag(name, parent)?,
                        };
                        let name = self.free_name(name, parent, None)?;
                        let c = self.shared.db.get()?;
                        match same {
                            // The same tag made on both devices: one tag here.
                            Some(id) => c.execute(
                                "INSERT OR REPLACE INTO tag_alias(uid, tag) VALUES (?1, ?2)",
                                params![uid, id],
                            )?,
                            None => c.execute(
                                "INSERT INTO tag(name, color, parent, uid) VALUES (?1, ?2, ?3, ?4)",
                                params![name, color, parent, uid],
                            )?,
                        };
                        Ok(true)
                    }
                }
            }
            SyncOp::TagDeleted { uid } => {
                let id = self.resolve_uid(uid)?;
                let local = match id {
                    Some(id) => self.tag_uid(id)?,
                    None => uid.clone(),
                };
                // The other ids merged into it stay deleted here too.
                let mut gone = vec![];
                if let Some(id) = id.filter(|id| *id != FAVORITES) {
                    gone = self.alias_tombstones(id)?;
                    gone.retain(|ch| ch.op.tag_ref() != Some(uid.as_str()));
                }
                self.shared
                    .db
                    .get()?
                    .execute("DELETE FROM tag_alias WHERE uid = ?1", [uid])?;
                // Its assignments go with it (';' sorts right after ':').
                let c = self.shared.db.get()?;
                for u in [uid, &local] {
                    c.execute(
                        "DELETE FROM sync_key WHERE key >= ?1 AND key < ?2",
                        [format!("as:{u}:"), format!("as:{u};")],
                    )?;
                }
                // What this device served of the tag (entries under its own id) goes too,
                // with a tombstone of its own, so a device pairing later does not get it.
                let served: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sync_log WHERE key = ?1
                         OR (key >= ?2 AND key < ?3))",
                    [
                        format!("tag:{local}"),
                        format!("as:{local}:"),
                        format!("as:{local};"),
                    ],
                    |r| r.get(0),
                )?;
                drop(c);
                match id {
                    Some(id) if id != FAVORITES => {
                        if let Err(e) = self.delete_tag_rows(id) {
                            tracing::warn!("sync: deleting tag {id}: {e:#}");
                            return Ok(true);
                        }
                        if served {
                            gone.push(self.tag_deleted(local.clone()));
                        }
                        self.log_sync(gone)?;
                        self.forget_assignments(&local)?;
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            }
            SyncOp::Assign { tag, target, on } => {
                // A tag not known yet: applied once it arrives (`sync_reapply`).
                if let Some(id) = self.resolve_uid(tag)? {
                    let canon = self.canon_uid(tag)?;
                    let key = format!("as:{canon}");
                    let records = self.records_for(device, target, &key, lamport)?;
                    self.set_tag_rows(id, &records, *on)?;
                }
                Ok(false)
            }
            SyncOp::Content { .. } => Ok(false),
            SyncOp::Style {
                source,
                path,
                color,
                icon,
            } => {
                // A folder not indexed yet: styled once it is (`sync_reapply`).
                let style = FolderStyle {
                    color: color.clone(),
                    icon: icon.clone(),
                };
                let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
                for src in sources.iter().filter(|s| s.is_device()) {
                    let Some(rel) = rel_on_device(src, device, source, path) else {
                        continue;
                    };
                    let found = crate::index::resolve(&*src.store.get()?, &rel, false)?;
                    if let Some((id, _)) = found {
                        if let Err(e) = self.set_style_row(src, id, &style) {
                            tracing::debug!("sync: folder style of {rel}: {e:#}");
                        }
                    }
                }
                Ok(false)
            }
        }
    }

    /// The folder style change to log for the folder at `path` in `src`: by this device's
    /// path, or (a folder of another device's source) by that device's path, kept here
    /// and never served.
    pub(crate) fn style_change(
        &self,
        src: &Source,
        path: &str,
        style: &FolderStyle,
    ) -> Option<Change> {
        let (source, path, device, serve) = match src.is_device() {
            true => {
                let (device, source, sub) = node_root(src)?;
                (source, join(&sub, path), device, false)
            }
            false => (src.id.0.clone(), path.to_owned(), String::new(), true),
        };
        let op = SyncOp::Style {
            source,
            path,
            color: style.color.clone(),
            icon: style.icon.clone(),
        };
        Some(Change {
            key: op.key(&device),
            op,
            serve,
        })
    }

    /// The records here that a target of `device` names: copies of the content, or the
    /// file in this library's sources of that device (and copies of its content when the
    /// device said what it is). A record reached through a path whose content has a
    /// change under `key` (`as:<tag>`, the tag's local stable id, or `cm:<collection>`)
    /// later than this one (`lamport`) is left to that one: the tag was put on or taken
    /// off that content since (or it went into or out of the collection).
    fn records_for(
        &self,
        device: &str,
        target: &SyncTarget,
        key: &str,
        lamport: u64,
    ) -> Result<Vec<RecordRef>> {
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        let me = self.sync_device()?;
        let later = |cas: &[u8]| -> Result<bool> {
            let held: Option<(i64, String)> = self
                .shared
                .db
                .get()?
                .query_row(
                    "SELECT lamport, device FROM sync_key WHERE key = ?1",
                    [format!("{key}:c:{}", hex(cas))],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(held.is_some_and(|(l, d)| {
                let d = if d.is_empty() {
                    me.as_str()
                } else {
                    d.as_str()
                };
                (l as u64, d) > (lamport, device)
            }))
        };
        let by_content = |cas: &str, out: &mut Vec<RecordRef>| -> Result<()> {
            let blob = unhex(cas);
            for src in &sources {
                let c = src.store.get()?;
                let mut stmt = c.prepare_cached(if src.is_device() {
                    "SELECT id FROM record WHERE remote_cas = ?1"
                } else {
                    "SELECT id FROM record WHERE cas_id = ?1"
                })?;
                let ids = stmt.query_map([&blob], |r| r.get::<_, i64>(0))?;
                for id in ids {
                    out.push(RecordRef {
                        source: src.id.clone(),
                        id: id?,
                    });
                }
            }
            Ok(())
        };
        let mut out = Vec::new();
        match target {
            SyncTarget::Content(cas) => by_content(cas, &mut out)?,
            SyncTarget::Path { source, path } => {
                for src in sources.iter().filter(|s| s.is_device()) {
                    let Some(rel) = rel_on_device(src, device, source, path) else {
                        continue;
                    };
                    let c = src.store.get()?;
                    if let Some((id, _)) = crate::index::resolve(&c, &rel, false)? {
                        let cas: Option<Vec<u8>> = c.query_row(
                            "SELECT remote_cas FROM record WHERE id = ?1",
                            [id],
                            |r| r.get(0),
                        )?;
                        if let Some(h) = cas.filter(|h| h.len() == 32) {
                            if later(&h)? {
                                continue;
                            }
                        }
                        out.push(RecordRef {
                            source: src.id.clone(),
                            id,
                        });
                    }
                }
                let known: Option<String> = self
                    .shared
                    .db
                    .get()?
                    .query_row(
                        "SELECT op FROM sync_key WHERE key = ?1 AND live = 1",
                        [format!("ct:{device}:{source}:{path}")],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(SyncOp::Content { cas, .. }) =
                    known.and_then(|op| serde_json::from_str(&op).ok())
                {
                    if !later(&unhex(&cas))? {
                        by_content(&cas, &mut out)?;
                    }
                }
            }
        }
        Ok(out)
    }

    /// Received tags whose parent arrived after them are nested now.
    fn fix_parents(&self) -> Result<()> {
        let rows: Vec<String> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare(
                "SELECT op FROM sync_key WHERE key LIKE 'tag:%' AND live = 1 AND device <> ''",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for op in rows {
            let Ok(SyncOp::Tag {
                uid,
                name,
                parent: Some(parent),
                ..
            }) = serde_json::from_str(&op)
            else {
                continue;
            };
            let (Some(id), Some(p)) = (self.resolve_uid(&uid)?, self.resolve_uid(&parent)?) else {
                continue;
            };
            // The received name: it may have been made free at the top meanwhile.
            let current: Option<TagId> = self.shared.db.get()?.query_row(
                "SELECT parent FROM tag WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            if current != Some(p) && p != FAVORITES && !self.tag_tree(id)?.contains(&p) {
                let name = self.free_name(&name, Some(p), Some(id))?;
                self.shared.db.get()?.execute(
                    "UPDATE tag SET parent = ?2, name = ?3 WHERE id = ?1",
                    params![id, p, name],
                )?;
            }
        }
        Ok(())
    }

    /// Puts every received assignment (and collection item) that is on onto the records
    /// it names now (a tag, a collection or a copy that arrived, was indexed or was hashed
    /// after it). Returns how many tags were put on records (items added). ponytail: goes over every received assignment; runs only
    /// after the library recounted (a walk or hashing ended); a page reapplies only what
    /// it touched (`reapply_touched`).
    pub fn sync_reapply(&self) -> Result<usize> {
        let rows: Vec<(String, i64, String)> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare(
                "SELECT device, lamport, op FROM sync_key
                 WHERE (key LIKE 'as:%' OR key LIKE 'cm:%') AND live = 1 AND device <> ''",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        // Received folder styles too (a folder indexed after its style arrived).
        let styles: Vec<(String, i64, String)> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare(
                "SELECT device, lamport, op FROM sync_key
                 WHERE key LIKE 'st:%' AND live = 1 AND device <> ''",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (device, lamport, op) in styles {
            if let Ok(op @ SyncOp::Style { .. }) = serde_json::from_str(&op) {
                self.apply_op(&device, &op, lamport as u64)?;
            }
        }
        self.reapply_rows(rows)
    }

    /// `sync_reapply` for the received assignments a page may have made reachable: those
    /// of the tags (the items of the collections) it brought or changed, and the path ones
    /// (tags and collection items) of `device`'s files whose content id it brought.
    fn reapply_touched(&self, device: &str, touched: &Touched) -> Result<usize> {
        let mut rows: Vec<(String, i64, String)> = Vec::new();
        let c = self.shared.db.get()?;
        let row = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
        let mut by_tag = c.prepare_cached(
            "SELECT device, lamport, op FROM sync_key
             WHERE key >= ?1 AND key < ?2 AND live = 1 AND device <> ''",
        )?;
        let prefixes = (touched.tags.iter().map(|uid| format!("as:{uid}")))
            .chain(touched.collections.iter().map(|uid| format!("cm:{uid}")));
        for p in prefixes {
            let found = by_tag.query_map([format!("{p}:"), format!("{p};")], row)?;
            rows.extend(found.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let mut by_path = c.prepare_cached(
            "SELECT device, lamport, op FROM sync_key
             WHERE (key LIKE 'as:%:p:%' OR key LIKE 'cm:%:p:%') AND live = 1 AND device = ?1
                 AND substr(key, -length(?2)) = ?2",
        )?;
        for end in &touched.paths {
            let found = by_path.query_map([device, end.as_str()], row)?;
            rows.extend(found.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        drop((by_tag, by_path));
        drop(c);
        self.reapply_rows(rows)
    }

    fn reapply_rows(&self, rows: Vec<(String, i64, String)>) -> Result<usize> {
        let mut added = 0;
        for (device, lamport, op) in rows {
            let (tag, target) = match serde_json::from_str(&op) {
                Ok(SyncOp::Assign { tag, target, .. }) => (tag, target),
                Ok(SyncOp::Member {
                    collection, target, ..
                }) => {
                    let Some(id) = self.collection_by_uid(&collection)? else {
                        continue;
                    };
                    let key = format!("cm:{collection}");
                    let records = self.records_for(&device, &target, &key, lamport as u64)?;
                    added += self.add_items(id, &records)?.len();
                    continue;
                }
                _ => continue,
            };
            let Some(id) = self.resolve_uid(&tag)? else {
                continue;
            };
            let canon = self.canon_uid(&tag)?;
            let key = format!("as:{canon}");
            let records = self.records_for(&device, &target, &key, lamport as u64)?;
            added += self
                .set_tag_rows(id, &records, true)?
                .iter()
                .map(|(_, ids)| ids.len())
                .sum::<usize>();
        }
        Ok(added)
    }

    /// Brings the folder styles this device serves in line with its folders: a styled
    /// folder renamed, moved or deleted since leaves a cleared style at its old path (else
    /// the other devices keep the old style there, for whatever folder comes to that path)
    /// and its style at the new one. ponytail: reads every styled folder per page served;
    /// a styled-folder count is small.
    fn note_styles(&self) -> Result<()> {
        let logged: Vec<String> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare(
                "SELECT op FROM sync_key WHERE key LIKE 'st::%' AND live = 1 AND device = ''",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut now: std::collections::HashMap<(String, String), FolderStyle> =
            std::collections::HashMap::new();
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        for src in sources.iter().filter(|s| !s.is_device()) {
            let c = src.store.get()?;
            let mut stmt = c.prepare(
                "SELECT r.path, s.color, s.icon FROM folder_style s
                 JOIN record r ON r.id = s.record",
            )?;
            let rows = stmt.query_map([], |r| {
                let style = FolderStyle {
                    color: r.get(1)?,
                    icon: r.get(2)?,
                };
                Ok(((src.id.0.clone(), r.get::<_, String>(0)?), style))
            })?;
            now.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let change = |(source, path): (String, String), style: FolderStyle| {
            Change::local(SyncOp::Style {
                source,
                path,
                color: style.color,
                icon: style.icon,
            })
        };
        let mut changes = Vec::new();
        for op in logged {
            let Ok(SyncOp::Style {
                source,
                path,
                color,
                icon,
            }) = serde_json::from_str(&op)
            else {
                continue;
            };
            let at = (source, path);
            match now.remove(&at) {
                Some(style) if style == FolderStyle { color, icon } => {}
                Some(style) => changes.push(change(at, style)),
                None => changes.push(change(at, FolderStyle::default())),
            }
        }
        changes.extend(now.into_iter().map(|(at, style)| change(at, style)));
        self.log_sync(changes)
    }

    /// Logs the content id of local files whose tags (or collection items) are kept by
    /// path, once they are hashed (looked at when the library recounted since the last look).
    fn note_content(&self) -> Result<()> {
        let revision = self.protection_revision();
        if self.shared.sync_noted.swap(revision, Ordering::SeqCst) == revision {
            return Ok(());
        }
        let rows: Vec<String> = {
            let c = self.shared.db.get()?;
            let mut stmt = c.prepare(
                "SELECT op FROM sync_key WHERE (key LIKE 'as:%:p::%' OR key LIKE 'cm:%:p::%')
                     AND live = 1 AND device = ''",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        for op in rows {
            let (Ok(SyncOp::Assign {
                target: SyncTarget::Path { source, path },
                ..
            })
            | Ok(SyncOp::Member {
                target: SyncTarget::Path { source, path },
                ..
            })) = serde_json::from_str(&op)
            else {
                continue;
            };
            if !seen.insert((source.clone(), path.clone())) {
                continue;
            }
            let Some(src) = self
                .source(&crate::SourceId(source.clone()))
                .filter(|s| !s.is_device())
            else {
                continue;
            };
            let cas: Option<Vec<u8>> = {
                let c = src.store.get()?;
                match crate::index::resolve(&c, &path, src.nocase())? {
                    Some((id, _)) => {
                        c.query_row("SELECT cas_id FROM record WHERE id = ?1", [id], |r| {
                            r.get(0)
                        })?
                    }
                    None => None,
                }
            };
            let Some(cas) = cas.filter(|h| h.len() == 32).map(|h| hex(&h)) else {
                continue;
            };
            let op = SyncOp::Content { source, path, cas };
            let key = op.key("");
            let known: Option<String> = self
                .shared
                .db
                .get()?
                .query_row("SELECT op FROM sync_key WHERE key = ?1", [&key], |r| {
                    r.get(0)
                })
                .optional()?;
            if known != Some(serde_json::to_string(&op)?) {
                changes.push(Change {
                    key,
                    op,
                    serve: true,
                });
            }
        }
        self.log_sync(changes)
    }
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;
