//! Folder sync (Backlog 8): a read-only preview of what a one-way copy or mirror from one
//! local folder to another, or a two-way sync between them, would do; [`apply`], which runs a copy-mode preview (new and
//! changed files only, never a delete); and [`apply_with`], which also runs a mirror
//! preview's deletes through a caller-given remove (the app passes the Trash); and
//! [`apply_archive`], which runs a copy and then hands each source file whose copy matches
//! to the same kind of remove. See docs/folder-sync.md.

use crate::fold::{is_combining, strip_accent};
use anyhow::{anyhow, Context};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, FileType, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// FAT keeps modification times to 2 seconds: closer times count as the same.
const SLACK: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// New and changed files go across; a newer destination file is kept; nothing is deleted.
    Copy,
    /// The destination is made to match the source: newer destination files are replaced
    /// and what the source lacks is deleted.
    Mirror,
    /// New and changed files go both ways; the newer side wins; nothing is deleted; a file
    /// changed on both sides with the same time is a conflict. Run with [`apply_two_way`].
    TwoWay,
    /// Copy mode's steps, then each source file whose destination copy matches is moved out
    /// of the source (the app passes the Trash). Run with [`apply_archive`].
    Archive,
}

/// One thing the sync would do, `rel` relative to both folders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    Copy {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        bytes: u64,
    },
    Update {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        bytes: u64,
        /// The destination's size and modification time at the preview: [`apply`] refuses
        /// to overwrite it if either has changed since.
        #[serde(skip)]
        dst_bytes: u64,
        #[serde(skip)]
        dst_modified: SystemTime,
    },
    MakeFolder {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
    },
    /// A folder is listed once; its contents go with it.
    Delete {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        folder: bool,
    },
    /// The destination file is newer (copy mode never overwrites it).
    KeepNewer {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
    },
    Skip {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        why: String,
    },
    /// Two-way only ("back" is DST to SRC): a file only in DST.
    CopyBack {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        bytes: u64,
    },
    /// Two-way only: the DST file is newer. `dst_*` describe the SRC file it would overwrite.
    UpdateBack {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        bytes: u64,
        #[serde(skip)]
        dst_bytes: u64,
        #[serde(skip)]
        dst_modified: SystemTime,
    },
    /// Two-way only: a folder only in DST.
    MakeFolderBack {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
    },
    /// Archive only: move SRC's `rel` to the Trash after the copy. `bytes` and
    /// `src_modified` are the SRC file at the preview: [`apply_archive`] keeps a file that
    /// changed since.
    Archive {
        #[serde(serialize_with = "crate::du::lossy_path")]
        rel: PathBuf,
        bytes: u64,
        #[serde(skip)]
        src_modified: SystemTime,
    },
}

impl Step {
    pub fn rel(&self) -> &Path {
        match self {
            Step::Copy { rel, .. }
            | Step::Update { rel, .. }
            | Step::MakeFolder { rel }
            | Step::Delete { rel, .. }
            | Step::KeepNewer { rel }
            | Step::Skip { rel, .. }
            | Step::CopyBack { rel, .. }
            | Step::UpdateBack { rel, .. }
            | Step::MakeFolderBack { rel }
            | Step::Archive { rel, .. } => rel,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Preview {
    /// Sorted by `rel`, except archive steps, which come last (in walk order).
    pub steps: Vec<Step>,
    /// Bytes the copies and updates would write.
    pub copy_bytes: u64,
    /// Files already the same on both sides (left alone).
    pub same: u64,
}

/// The folders cannot be synced (missing, not folders, the same, or one inside the other).
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// What a sync from `src` to `dst` would do. Reads both trees; writes nothing. A
/// [`Refused`] error means the folders themselves are unusable.
pub fn preview(src: &Path, dst: &Path, mode: Mode, cancel: &AtomicBool) -> anyhow::Result<Preview> {
    preview_excluding(src, dst, mode, &[], cancel)
}

/// Names compared without case here, as the file system does by default.
const CASE_BLIND: bool = cfg!(any(windows, target_os = "macos"));

/// [`preview`], leaving out every entry whose name (on either side, at any depth) matches
/// one of `exclude` (`*` any run, `?` one character): no step, not walked, and never
/// deleted by a mirror. Empty patterns are ignored; a pattern with a path separator is
/// [`Refused`]. Files count as the same by size and time only; see [`preview_checked`].
pub fn preview_excluding(
    src: &Path,
    dst: &Path,
    mode: Mode,
    exclude: &[String],
    cancel: &AtomicBool,
) -> anyhow::Result<Preview> {
    preview_checked(src, dst, mode, exclude, false, cancel)
}

/// [`preview_excluding`]; with `checksum`, a file whose size and time match on both sides is
/// also read on both sides, and differing bytes make it an update (SRC wins; in two-way it is
/// a [`BOTH_SIDES`] skip, as neither side is newer). A file that cannot be opened or read for
/// the check is skipped, each file read once even in two-way. Cancel during the reads is an
/// error.
pub fn preview_checked(
    src: &Path,
    dst: &Path,
    mode: Mode,
    exclude: &[String],
    checksum: bool,
    cancel: &AtomicBool,
) -> anyhow::Result<Preview> {
    if mode == Mode::TwoWay {
        let none = BTreeSet::new();
        let (a, differ) = walk(src, dst, Mode::Copy, exclude, checksum, &none, cancel)?;
        // The bytes were read once already; the way back only needs to know which differ.
        let (b, _) = walk(dst, src, Mode::Copy, exclude, false, &differ, cancel)?;
        return Ok(two_way(a, b));
    }
    Ok(walk(src, dst, mode, exclude, checksum, &BTreeSet::new(), cancel)?.0)
}

/// [`preview_checked`] for one mode other than two-way. A file in `known_different` whose
/// size and time match is an update without being read. Also returns the files whose only
/// difference was their bytes.
fn walk(
    src: &Path,
    dst: &Path,
    mode: Mode,
    exclude: &[String],
    checksum: bool,
    known_different: &BTreeSet<PathBuf>,
    cancel: &AtomicBool,
) -> anyhow::Result<(Preview, BTreeSet<PathBuf>)> {
    let mut patterns = Vec::new();
    for x in exclude.iter().filter(|x| !x.is_empty()) {
        if x.contains(['/', '\\']) {
            return Err(Refused(format!("--exclude matches names, not paths: {x}")).into());
        }
        let x = if CASE_BLIND { fold(x) } else { x.clone() };
        patterns.push(x.chars().collect());
    }
    let folder = |p: &Path| -> anyhow::Result<PathBuf> {
        let c = fs::canonicalize(p).map_err(|e| Refused(format!("{}: {e}", p.display())))?;
        if !c.is_dir() {
            return Err(Refused(format!("{} is not a folder", p.display())).into());
        }
        Ok(c)
    };
    let (s, d) = (folder(src)?, folder(dst)?);
    if let Some(why) = same_or_inside(&s, &d) {
        return Err(Refused(why.into()).into());
    }
    // An unreadable root is an error, not an empty plan (subfolders are skipped instead).
    for (given, c) in [(src, &s), (dst, &d)] {
        fs::read_dir(c).map_err(|e| anyhow!("{}: {e}", given.display()))?;
    }
    let mut w = Walk {
        mode,
        cancel,
        exclude: patterns,
        checksum,
        known_different,
        differ: BTreeSet::new(),
        out: Preview::default(),
        archive: Vec::new(),
    };
    w.both(&s, &d, Path::new(""))?;
    w.out.steps.sort_by(|a, b| a.rel().cmp(b.rel()));
    w.out.steps.append(&mut w.archive);
    Ok((w.out, w.differ))
}

const BOTH_SIDES: &str = "changed on both sides";

/// Merges copy-mode previews `a` (SRC to DST) and `b` (DST to SRC) into a two-way one. A
/// keep-newer step is dropped (it is the other side's update); an update on both sides
/// (sizes differ, times within [`SLACK`]) becomes one [`BOTH_SIDES`] skip. A conflict both
/// passes report (same rel, or [`OTHER_SPELLING`] under a folded-equal name) is listed
/// once, as `a` (SRC's side) words it.
fn two_way(a: Preview, b: Preview) -> Preview {
    let ups = |p: &Preview| -> BTreeSet<PathBuf> {
        p.steps
            .iter()
            .filter(|s| matches!(s, Step::Update { .. }))
            .map(|s| s.rel().to_owned())
            .collect()
    };
    let both: BTreeSet<PathBuf> = ups(&a).intersection(&ups(&b)).cloned().collect();
    let spelling = |rel: &Path| {
        let name = rel.file_name().unwrap_or_default().to_string_lossy();
        (rel.parent().map(Path::to_owned), fold(&name))
    };
    let mut a_skips = BTreeSet::new();
    let mut a_spellings = BTreeSet::new();
    for s in &a.steps {
        if let Step::Skip { rel, why } = s {
            a_skips.insert(rel.clone());
            if why == OTHER_SPELLING {
                a_spellings.insert(spelling(rel));
            }
        }
    }
    let mut steps = Vec::new();
    for s in a.steps {
        steps.push(match s {
            Step::KeepNewer { .. } => continue,
            Step::Update { rel, .. } if both.contains(&rel) => Step::Skip {
                rel,
                why: BOTH_SIDES.into(),
            },
            s => s,
        });
    }
    for s in b.steps {
        steps.push(match s {
            Step::Copy { rel, bytes } => Step::CopyBack { rel, bytes },
            Step::Update { rel, .. } if both.contains(&rel) => continue,
            Step::Update {
                rel,
                bytes,
                dst_bytes,
                dst_modified,
            } => Step::UpdateBack {
                rel,
                bytes,
                dst_bytes,
                dst_modified,
            },
            Step::MakeFolder { rel } => Step::MakeFolderBack { rel },
            Step::Skip { ref rel, .. } if a_skips.contains(rel) => continue,
            Step::Skip { ref rel, ref why }
                if why == OTHER_SPELLING && a_spellings.contains(&spelling(rel)) =>
            {
                continue
            }
            Step::Skip { .. } => s,
            // Copy mode makes no other steps; a keep-newer is `a`'s update.
            _ => continue,
        });
    }
    steps.sort_by(|x, y| x.rel().cmp(y.rel()));
    let copy_bytes = steps
        .iter()
        .map(|s| match s {
            Step::Copy { bytes, .. }
            | Step::Update { bytes, .. }
            | Step::CopyBack { bytes, .. }
            | Step::UpdateBack { bytes, .. } => *bytes,
            _ => 0,
        })
        .sum();
    Preview {
        steps,
        copy_bytes,
        same: a.same,
    }
}

/// Why `s` and `d` (both canonical) cannot be synced: the same folder, or one inside the
/// other, by path or (on unix) by device and inode, which also catches a folder reached
/// through a firmlink or bind mount.
fn same_or_inside(s: &Path, d: &Path) -> Option<&'static str> {
    const SAME: &str = "the source and destination are the same folder";
    const INSIDE: &str = "one folder is inside the other";
    if s == d {
        return Some(SAME);
    }
    if d.starts_with(s) || s.starts_with(d) {
        return Some(INSIDE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        let (si, di) = (id(s)?, id(d)?);
        if si == di {
            return Some(SAME);
        }
        let under = |p: &Path, top| p.ancestors().skip(1).any(|a| id(a) == Some(top));
        if under(d, si) || under(s, di) {
            return Some(INSIDE);
        }
    }
    // shortcut: on non-unix only the path text is compared; add a file-id check
    // (GetFileInformationByHandle) if junctions or mapped drives need catching.
    None
}

/// Who a destination entry is, to spot it again under another spelling: device and inode.
#[cfg(unix)]
type Ident = (u64, u64);
#[cfg(unix)]
fn ident(m: &Metadata, _name: &OsStr) -> Ident {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}
/// shortcut: std has no stable file id here, so the name lowercased stands in (it misses
/// Unicode normalization); use the file id once it is stable.
#[cfg(not(unix))]
type Ident = String;
#[cfg(not(unix))]
fn ident(_m: &Metadata, name: &OsStr) -> Ident {
    name.to_string_lossy().to_lowercase()
}

/// A name as a case-blind disk compares it: lowercased, accents dropped.
/// shortcut: folds accents away entirely (résumé matches resume) so exclusion over-matches,
/// never under-matches; upgrade to real NFC normalization if a normalization crate is ever allowed.
fn fold(s: &str) -> String {
    s.chars()
        .filter(|c| !is_combining(*c))
        .map(strip_accent)
        .flat_map(char::to_lowercase)
        .collect()
}

/// Not a regular file, folder or link: a FIFO, socket or device.
fn special(t: &FileType) -> bool {
    !t.is_file() && !t.is_dir() && !t.is_symlink()
}

const SPECIAL: &str = "not a regular file";
const OTHER_SPELLING: &str = "the destination has this name in another spelling";
const HARD_LINK: &str = "a hard link to an entry listed under another spelling";

/// A file with more than one name (folders always count their subfolders' `..`).
#[cfg(unix)]
fn hard_linked(m: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    !m.is_dir() && m.nlink() > 1
}
#[cfg(not(unix))]
fn hard_linked(_m: &Metadata) -> bool {
    false
}

struct Walk<'a> {
    mode: Mode,
    cancel: &'a AtomicBool,
    exclude: Vec<Vec<char>>,
    /// Read both copies of a file whose size and time match ([`preview_checked`]).
    checksum: bool,
    /// Files already found to differ by their bytes: an update without being read.
    known_different: &'a BTreeSet<PathBuf>,
    /// Files whose size and time match but whose bytes differ.
    differ: BTreeSet<PathBuf>,
    out: Preview,
    /// Archive mode: the SRC files to move out after the copy, in walk order.
    archive: Vec<Step>,
}

type Listing = BTreeMap<OsString, std::io::Result<FileType>>;

/// A folder's entries by name, links not followed.
fn list(dir: &Path) -> std::io::Result<Listing> {
    fs::read_dir(dir)?
        .map(|e| e.map(|e| (e.file_name(), e.file_type())))
        .collect()
}

impl Walk<'_> {
    fn check(&self) -> anyhow::Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("operation cancelled"));
        }
        Ok(())
    }

    /// Matches an `--exclude` pattern, or is one of keel's own partial files: no step at all.
    fn excluded(&self, name: &OsStr) -> bool {
        if is_partial_name(name) {
            return true;
        }
        if self.exclude.is_empty() {
            return false;
        }
        let name = name.to_string_lossy();
        let name: Vec<char> = if CASE_BLIND {
            fold(&name).chars().collect()
        } else {
            name.chars().collect()
        };
        self.exclude
            .iter()
            .any(|p| crate::du::filter::glob(p, &name))
    }

    fn skip(&mut self, rel: PathBuf, why: impl Into<String>) {
        self.out.steps.push(Step::Skip {
            rel,
            why: why.into(),
        });
    }

    /// A folder on both sides. Names match by exact bytes; a SRC name missing from the DST
    /// listing that the DST disk still finds (it ignores case or Unicode normalization) is
    /// skipped, and mirror mode never deletes that DST entry.
    fn both(&mut self, src: &Path, dst: &Path, rel: &Path) -> anyhow::Result<()> {
        let (s, d) = match (list(src), list(dst)) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(e), _) | (_, Err(e)) => {
                self.skip(rel.to_owned(), e.to_string());
                return Ok(());
            }
        };
        let mut other = BTreeSet::new();
        for (name, st) in &s {
            self.check()?;
            if self.excluded(name) {
                continue;
            }
            let r = rel.join(name);
            let (sp, dp) = (src.join(name), dst.join(name));
            let st = match st {
                Ok(t) => t,
                Err(e) => {
                    self.skip(r, e.to_string());
                    continue;
                }
            };
            let dt = match d.get(name) {
                None => match fs::symlink_metadata(&dp) {
                    Ok(m) => {
                        other.insert(ident(&m, name));
                        self.skip(r, OTHER_SPELLING);
                        continue;
                    }
                    Err(_) => None,
                },
                Some(Ok(t)) => Some(t),
                Some(Err(e)) => {
                    self.skip(r, e.to_string());
                    continue;
                }
            };
            if st.is_symlink() || dt.is_some_and(|t| t.is_symlink()) {
                self.skip(r, "link");
            } else if special(st) || dt.is_some_and(special) {
                self.skip(r, SPECIAL);
            } else if st.is_dir() {
                match dt {
                    None => {
                        self.out.steps.push(Step::MakeFolder { rel: r.clone() });
                        self.only_src(&sp, &r)?;
                    }
                    Some(t) if t.is_dir() => self.both(&sp, &dp, &r)?,
                    Some(_) => self.skip(r, "a file in the destination has this folder's name"),
                }
            } else {
                match dt {
                    None => self.copy(&sp, r),
                    Some(t) if t.is_dir() => {
                        self.skip(r, "a folder in the destination has this file's name")
                    }
                    Some(_) => self.compare(&sp, &dp, r)?,
                }
            }
        }
        if self.mode == Mode::Mirror {
            for (name, dt) in d.iter().filter(|(n, _)| !s.contains_key(*n)) {
                self.check()?;
                if self.excluded(name) {
                    continue;
                }
                let r = rel.join(name);
                // Already listed once, under the source's spelling. A hard link shares that
                // identity under its own name: report it, never delete it, never hide it.
                if !other.is_empty() {
                    if let Some(m) = fs::symlink_metadata(dst.join(name))
                        .ok()
                        .filter(|m| other.contains(&ident(m, name)))
                    {
                        if hard_linked(&m) {
                            self.skip(r, HARD_LINK);
                        }
                        continue;
                    }
                }
                match dt {
                    Err(e) => self.skip(r, e.to_string()),
                    Ok(t) if t.is_symlink() => self.skip(r, "link"),
                    Ok(t) if special(t) => self.skip(r, SPECIAL),
                    // Excluded names may sit inside: walk it so they are kept.
                    Ok(t) if t.is_dir() && !self.exclude.is_empty() => {
                        self.dst_only(&dst.join(name), &r)?;
                    }
                    Ok(t) => self.out.steps.push(Step::Delete {
                        rel: r,
                        folder: t.is_dir(),
                    }),
                }
            }
        }
        Ok(())
    }

    /// A folder only DST has, in mirror mode with excludes: one folder delete when nothing
    /// inside is kept, otherwise deletes for what can go and the folder stays. Returns
    /// whether anything was kept (an excluded name, a link, a special file, an error).
    fn dst_only(&mut self, dir: &Path, rel: &Path) -> anyhow::Result<bool> {
        let start = self.out.steps.len();
        let d = match list(dir) {
            Ok(d) => d,
            Err(e) => {
                self.skip(rel.to_owned(), e.to_string());
                return Ok(true);
            }
        };
        let mut kept = false;
        for (name, dt) in d {
            self.check()?;
            if self.excluded(&name) {
                kept = true;
                continue;
            }
            let r = rel.join(&name);
            match dt {
                Err(e) => self.skip(r, e.to_string()),
                Ok(t) if t.is_symlink() => self.skip(r, "link"),
                Ok(t) if special(&t) => self.skip(r, SPECIAL),
                Ok(t) if t.is_dir() => {
                    kept |= self.dst_only(&dir.join(&name), &r)?;
                    continue;
                }
                Ok(_) => {
                    self.out.steps.push(Step::Delete {
                        rel: r,
                        folder: false,
                    });
                    continue;
                }
            }
            kept = true;
        }
        if !kept {
            self.out.steps.truncate(start);
            self.out.steps.push(Step::Delete {
                rel: rel.to_owned(),
                folder: true,
            });
        }
        Ok(kept)
    }

    /// A folder only in the source: everything in it is new.
    fn only_src(&mut self, src: &Path, rel: &Path) -> anyhow::Result<()> {
        let s = match list(src) {
            Ok(s) => s,
            Err(e) => {
                self.skip(rel.to_owned(), e.to_string());
                return Ok(());
            }
        };
        for (name, st) in s {
            self.check()?;
            if self.excluded(&name) {
                continue;
            }
            let r = rel.join(&name);
            match st {
                Err(e) => self.skip(r, e.to_string()),
                Ok(t) if t.is_symlink() => self.skip(r, "link"),
                Ok(t) if special(&t) => self.skip(r, SPECIAL),
                Ok(t) if t.is_dir() => {
                    self.out.steps.push(Step::MakeFolder { rel: r.clone() });
                    self.only_src(&src.join(&name), &r)?;
                }
                Ok(_) => self.copy(&src.join(&name), r),
            }
        }
        Ok(())
    }

    fn copy(&mut self, src: &Path, rel: PathBuf) {
        match fs::symlink_metadata(src) {
            Ok(m) => {
                self.out.copy_bytes += m.len();
                if let Ok(t) = m.modified() {
                    self.archive(&rel, m.len(), t);
                }
                self.out.steps.push(Step::Copy {
                    rel,
                    bytes: m.len(),
                });
            }
            Err(e) => self.skip(rel, e.to_string()),
        }
    }

    /// In archive mode, notes SRC's `rel` (a regular file that will match DST) to move out.
    fn archive(&mut self, rel: &Path, bytes: u64, src_modified: SystemTime) {
        if self.mode == Mode::Archive {
            self.archive.push(Step::Archive {
                rel: rel.to_owned(),
                bytes,
                src_modified,
            });
        }
    }

    /// A file on both sides.
    fn compare(&mut self, src: &Path, dst: &Path, rel: PathBuf) -> anyhow::Result<()> {
        let times = |p: &Path| -> anyhow::Result<(Metadata, std::time::SystemTime)> {
            let m = fs::symlink_metadata(p)?;
            let t = m.modified().with_context(|| p.display().to_string())?;
            Ok((m, t))
        };
        let ((sm, st), (dm, dt)) = match (times(src), times(dst)) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(e), _) | (_, Err(e)) => {
                self.skip(rel, e.to_string());
                return Ok(());
            }
        };
        // Swapped for a FIFO, device or link since the listing.
        if !sm.is_file() || !dm.is_file() {
            self.skip(rel, SPECIAL);
            return Ok(());
        }
        let dst_newer = dt.duration_since(st).is_ok_and(|d| d > SLACK);
        let src_newer = st.duration_since(dt).is_ok_and(|d| d > SLACK);
        let mut same = sm.len() == dm.len() && !dst_newer && !src_newer;
        if same && self.known_different.contains(&rel) {
            same = false;
        } else if same && self.checksum {
            let (mut a, mut b) = match (open_file(src), open_file(dst)) {
                (Ok(Some(a)), Ok(Some(b))) => (a, b),
                (Err(e), _) | (_, Err(e)) => {
                    self.skip(rel, e.to_string());
                    return Ok(());
                }
                _ => {
                    self.skip(rel, SPECIAL);
                    return Ok(());
                }
            };
            match self.bytes_match(&rel, &mut a, &mut b)? {
                Some(s) => same = s,
                None => return Ok(()),
            }
            if !same {
                self.differ.insert(rel.clone());
            }
        }
        if same {
            self.out.same += 1;
            self.archive(&rel, sm.len(), st);
        } else if dst_newer && matches!(self.mode, Mode::Copy | Mode::Archive) {
            self.out.steps.push(Step::KeepNewer { rel });
        } else {
            self.out.copy_bytes += sm.len();
            self.archive(&rel, sm.len(), st);
            self.out.steps.push(Step::Update {
                rel,
                bytes: sm.len(),
                dst_bytes: dm.len(),
                dst_modified: dt,
            });
        }
        Ok(())
    }

    /// Whether `a` and `b` hold the same bytes; `None` (and a skip for `rel`) when a read
    /// failed, as the files may still be identical.
    fn bytes_match(
        &mut self,
        rel: &Path,
        a: &mut impl Read,
        b: &mut impl Read,
    ) -> anyhow::Result<Option<bool>> {
        match same_bytes(a, b, self.cancel)? {
            Ok(same) => Ok(Some(same)),
            Err(e) => {
                self.skip(rel.to_owned(), e.to_string());
                Ok(None)
            }
        }
    }
}

/// What [`apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Applied {
    pub copied: u64,
    pub updated: u64,
    pub folders: u64,
    /// Entries handed to the remove of [`apply_with`] (mirror deletes).
    pub deleted: usize,
    /// Source files handed to the remove of [`apply_archive`].
    pub archived: usize,
    /// Bytes written by the copies and updates.
    pub bytes: u64,
    pub failed: Vec<Failure>,
    /// Index in `failed` where the archive phase's failures start; `None` outside
    /// [`apply_archive`].
    pub archive_failures_from: Option<usize>,
}

/// One step that could not be done; the run went on without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Failure {
    #[serde(serialize_with = "crate::du::lossy_path")]
    pub rel: PathBuf,
    pub error: String,
}

/// A two-way preview only runs through [`apply_two_way`], which splits it into two copy runs.
fn refuse_two_way(preview: &Preview) -> anyhow::Result<()> {
    let two_way = preview.steps.iter().any(|s| match s {
        Step::CopyBack { .. } | Step::UpdateBack { .. } | Step::MakeFolderBack { .. } => true,
        Step::Skip { why, .. } => why == BOTH_SIDES,
        _ => false,
    });
    if two_way {
        return Err(anyhow!("a two-way preview runs both ways (apply_two_way)"));
    }
    Ok(())
}

/// Runs a two-way `preview` (or a copy one): its SRC-to-DST steps as a copy run, then its
/// back steps as a copy run from `dst` into `src`, so each pass keeps [`apply`]'s checks.
/// Keep-newer and skip steps (a change on both sides among them) are left alone; nothing is
/// deleted, and a preview with deletes is refused. A back pass failure reads `to SRC: ...`.
pub fn apply_two_way(
    src: &Path,
    dst: &Path,
    preview: &Preview,
    cancel: &AtomicBool,
) -> anyhow::Result<Applied> {
    if preview
        .steps
        .iter()
        .any(|s| matches!(s, Step::Delete { .. }))
    {
        return Err(anyhow!(
            "this preview deletes files (mirror mode); a two-way run never deletes"
        ));
    }
    let (mut forward, mut back) = (Preview::default(), Preview::default());
    for s in &preview.steps {
        match s.clone() {
            s @ (Step::Copy { .. } | Step::Update { .. } | Step::MakeFolder { .. }) => {
                forward.steps.push(s)
            }
            Step::CopyBack { rel, bytes } => back.steps.push(Step::Copy { rel, bytes }),
            Step::UpdateBack {
                rel,
                bytes,
                dst_bytes,
                dst_modified,
            } => back.steps.push(Step::Update {
                rel,
                bytes,
                dst_bytes,
                dst_modified,
            }),
            Step::MakeFolderBack { rel } => back.steps.push(Step::MakeFolder { rel }),
            _ => {}
        }
    }
    let mut out = apply(src, dst, &forward, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow!("operation cancelled"));
    }
    let b = apply(dst, src, &back, cancel)?;
    out.copied += b.copied;
    out.updated += b.updated;
    out.folders += b.folders;
    out.bytes += b.bytes;
    out.failed.extend(b.failed.into_iter().map(|f| Failure {
        error: format!("to SRC: {}", f.error),
        ..f
    }));
    Ok(out)
}

/// Runs a copy-mode `preview` of `src` to `dst`: makes its folders and writes its copies
/// and updates, each file through a temporary file renamed into place. Keep-newer and skip
/// steps are left alone. A mirror preview (one with deletes) is refused, so copy mode can
/// never delete; run one with [`apply_with`]. A step that fails goes into
/// [`Applied::failed`] and the run goes on; cancelling stops before the next step.
pub fn apply(
    src: &Path,
    dst: &Path,
    preview: &Preview,
    cancel: &AtomicBool,
) -> anyhow::Result<Applied> {
    refuse_two_way(preview)?;
    if preview
        .steps
        .iter()
        .any(|s| matches!(s, Step::Delete { .. }))
    {
        return Err(anyhow!(
            "this preview deletes files (mirror mode); only copy mode can be run"
        ));
    }
    apply_with(src, dst, preview, cancel, &|_| {
        Err(anyhow!("copy mode never deletes"))
    })
}

/// Runs any `preview` as [`apply`] does, and also its deletes, in preview order: each DST
/// entry that is still what the preview saw (a folder, or not a folder; a link counts as
/// itself) is handed to `remove`. An entry that changed or is gone, or a `remove` that
/// fails, is a failure and the run goes on.
pub fn apply_with(
    src: &Path,
    dst: &Path,
    preview: &Preview,
    cancel: &AtomicBool,
    remove: &dyn Fn(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<Applied> {
    refuse_two_way(preview)?;
    if preview
        .steps
        .iter()
        .any(|s| matches!(s, Step::Archive { .. }))
    {
        return Err(anyhow!("an archive preview runs through apply_archive"));
    }
    let mut out = Applied::default();
    // Folders that could not be made: nothing under them is written.
    let mut bad: Vec<&Path> = Vec::new();
    for step in &preview.steps {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("operation cancelled"));
        }
        let rel = step.rel();
        let was = match step {
            Step::Update {
                dst_bytes,
                dst_modified,
                ..
            } => Some((*dst_bytes, *dst_modified)),
            Step::Copy { .. } | Step::MakeFolder { .. } | Step::Delete { .. } => None,
            _ => continue,
        };
        let done = if bad.iter().any(|b| rel.starts_with(b)) {
            Err(anyhow!("its folder could not be made"))
        } else if let Step::Delete { folder, .. } = step {
            delete(dst, rel, *folder, remove).map(|()| out.deleted += 1)
        } else if let Err(e) = real_dirs(src, rel).and_then(|()| real_dirs(dst, rel)) {
            Err(e)
        } else if let Step::MakeFolder { .. } = step {
            make_folder(&dst.join(rel)).map(|()| out.folders += 1)
        } else {
            put_file(&src.join(rel), &dst.join(rel), was).map(|n| {
                out.bytes += n;
                if was.is_some() {
                    out.updated += 1;
                } else {
                    out.copied += 1;
                }
            })
        };
        if let Err(e) = done {
            if let Step::MakeFolder { .. } = step {
                bad.push(rel);
            }
            out.failed.push(Failure {
                rel: rel.to_owned(),
                error: format!("{e:#}"),
            });
        }
    }
    Ok(out)
}

/// Runs an archive `preview`: its copy steps as [`apply`] does, then, unless cancelled, each
/// archive step whose copy did not fail hands SRC's file to `remove` when it is still the
/// regular file the preview saw and DST's copy matches it (same size, time within
/// [`SLACK`], same contents byte for byte). Anything else is a failure and the file stays. A preview with deletes or
/// two-way steps is refused.
pub fn apply_archive(
    src: &Path,
    dst: &Path,
    preview: &Preview,
    cancel: &AtomicBool,
    remove: &dyn Fn(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<Applied> {
    refuse_two_way(preview)?;
    if preview
        .steps
        .iter()
        .any(|s| matches!(s, Step::Delete { .. }))
    {
        return Err(anyhow!(
            "this preview deletes files (mirror mode); an archive run never deletes from the destination"
        ));
    }
    let copy = Preview {
        steps: preview
            .steps
            .iter()
            .filter(|s| !matches!(s, Step::Archive { .. }))
            .cloned()
            .collect(),
        ..preview.clone()
    };
    let mut out = apply(src, dst, &copy, cancel)?;
    out.archive_failures_from = Some(out.failed.len());
    let failed: BTreeSet<PathBuf> = out.failed.iter().map(|f| f.rel.clone()).collect();
    for step in &preview.steps {
        let Step::Archive {
            rel,
            bytes,
            src_modified,
        } = step
        else {
            continue;
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("operation cancelled"));
        }
        if rel.ancestors().any(|a| failed.contains(a)) {
            continue;
        }
        match archive_one(src, dst, rel, *bytes, *src_modified, cancel, remove) {
            Ok(()) => out.archived += 1,
            Err(_) if cancel.load(Ordering::Relaxed) => return Err(anyhow!("operation cancelled")),
            Err(e) => out.failed.push(Failure {
                rel: rel.clone(),
                error: format!("{e:#}"),
            }),
        }
    }
    Ok(out)
}

/// Hands SRC's `rel` to `remove` if it is still the preview's regular file (`bytes`,
/// `modified`) and DST's `rel` is a regular file of that size and time with the same
/// contents, compared byte for byte.
fn archive_one(
    src: &Path,
    dst: &Path,
    rel: &Path,
    bytes: u64,
    modified: SystemTime,
    cancel: &AtomicBool,
    remove: &dyn Fn(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    real_dirs(src, rel)?;
    real_dirs(dst, rel)?;
    let sp = src.join(rel);
    match fs::symlink_metadata(&sp) {
        Ok(m) if m.is_file() && m.len() == bytes && m.modified().ok() == Some(modified) => {}
        _ => return Err(anyhow!("the source changed since the preview")),
    }
    let matches = fs::symlink_metadata(dst.join(rel)).is_ok_and(|m| {
        m.is_file()
            && m.len() == bytes
            && m.modified()
                .is_ok_and(|t| t.duration_since(modified).unwrap_or_else(|e| e.duration()) <= SLACK)
    });
    // A read error, like any other doubt, means the copy does not match.
    let same = matches
        && match (open_file(&sp), open_file(&dst.join(rel))) {
            (Ok(Some(mut a)), Ok(Some(mut b))) => {
                matches!(same_bytes(&mut a, &mut b, cancel)?, Ok(true))
            }
            _ => false,
        };
    if !same {
        return Err(anyhow!("the destination copy does not match"));
    }
    // shortcut: empty SRC folders are kept; remove them in a later slice.
    remove(&sp)
}

/// Opens `p` for reading if it is a regular file (`None` if not), never following a link and
/// never waiting on a FIFO or device.
fn open_file(p: &Path) -> std::io::Result<Option<fs::File>> {
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = o.open(p)?;
    Ok(f.metadata()?.is_file().then_some(f))
}

#[cfg(test)]
thread_local! {
    /// How many times [`same_bytes`] ran on this thread.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `a` and `b` hold the same bytes; the inner `Err` is a read error (a short `b` is a
/// difference, not an error). The outer `Err` is cancel.
fn same_bytes(
    a: &mut (impl Read + ?Sized),
    b: &mut (impl Read + ?Sized),
    cancel: &AtomicBool,
) -> anyhow::Result<std::io::Result<bool>> {
    use std::io::ErrorKind;
    #[cfg(test)]
    READS.with(|r| r.set(r.get() + 1));
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("operation cancelled"));
        }
        let n = match a.read(&mut x) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Ok(Err(e)),
        };
        // b must give exactly the same n bytes (or end with a too when n == 0).
        match b.read_exact(&mut y[..n]) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(Ok(false)),
            Err(e) => return Ok(Err(e)),
        }
        if x[..n] != y[..n] {
            return Ok(Ok(false));
        }
        if n == 0 {
            return Ok(b.read(&mut y[..1]).map(|m| m == 0));
        }
    }
}

/// Hands DST's `rel` to `remove` if it is still what the preview saw: a folder when
/// `folder`, otherwise anything but a folder (a link is removed as itself, never followed).
fn delete(
    dst: &Path,
    rel: &Path,
    folder: bool,
    remove: &dyn Fn(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    real_dirs(dst, rel)?;
    let p = dst.join(rel);
    match fs::symlink_metadata(&p) {
        Ok(m) if m.is_dir() == folder => remove(&p),
        _ => Err(anyhow!("the destination changed since the preview")),
    }
}

/// Every folder between `root` and `rel` (both excluded) is still a real folder, not a link.
/// shortcut: a swap between this check and the write still goes through; open each folder
/// with O_NOFOLLOW (openat) if that race ever matters.
fn real_dirs(root: &Path, rel: &Path) -> anyhow::Result<()> {
    for a in rel
        .ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
    {
        if !fs::symlink_metadata(root.join(a)).is_ok_and(|m| m.is_dir()) {
            return Err(anyhow!(
                "a folder on the way was replaced since the preview"
            ));
        }
    }
    Ok(())
}

/// Makes a folder the preview found missing. Something already there, even a folder, is a
/// failure: on a case-blind DST it may be `A/` just made for SRC's `a/`, and writing `a/...`
/// into it would merge two folders.
fn make_folder(p: &Path) -> anyhow::Result<()> {
    match fs::create_dir(p) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(anyhow!("something appeared at this name since the preview"))
        }
        r => Ok(r?),
    }
}

/// Copies `src` over `dst` with the source's modification time. With `was` (an update),
/// `dst` must still be a regular file of that size and modification time; without it, `dst`
/// must still not exist. Returns the bytes written.
fn put_file(src: &Path, dst: &Path, was: Option<(u64, SystemTime)>) -> anyhow::Result<u64> {
    let update = was.is_some();
    let sm = fs::symlink_metadata(src)?;
    if !sm.is_file() {
        return Err(anyhow!("the source is no longer a regular file"));
    }
    let mtime = sm.modified()?;
    let check_dst = || -> anyhow::Result<()> {
        match fs::symlink_metadata(dst) {
            Ok(m) if update && m.is_file() => match (was, m.modified()) {
                (Some((len, t)), Ok(mt))
                    if m.len() == len
                        && t.duration_since(mt).unwrap_or_else(|e| e.duration()) <= SLACK =>
                {
                    Ok(())
                }
                _ => Err(anyhow!("the destination changed since the preview")),
            },
            Ok(_) if update => Err(anyhow!("the destination is no longer a regular file")),
            Ok(_) => Err(anyhow!("the destination appeared since the preview")),
            Err(e) if !update && e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    };
    check_dst()?;
    let (dir, name) = match (dst.parent(), dst.file_name()) {
        (Some(d), Some(n)) => (d, n),
        _ => return Err(anyhow!("no file name")),
    };
    // fs::copy gives the source's mode, and exFAT, FAT and SMB report 0777 for every file:
    // an update keeps the replaced file's mode; a new file loses group and other write.
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        if update {
            fs::symlink_metadata(dst)?.permissions().mode() & 0o7777
        } else {
            match sm.permissions().mode() & 0o777 {
                0o777 => 0o644,
                m => m & !0o022,
            }
        }
    };
    let tmp = partial(dir, name)?;
    let written = (|| -> anyhow::Result<u64> {
        let n = fs::copy(src, &tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        }
        // The copy has the source's mode (maybe read-only), so set the time without write
        // access: futimens needs ownership; Windows needs FILE_WRITE_ATTRIBUTES.
        #[cfg(not(windows))]
        let f = fs::File::open(&tmp)?;
        #[cfg(windows)]
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::File::options().access_mode(0x0100).open(&tmp)?
        };
        f.set_modified(mtime)?;
        // shortcut: a file made in the gap between this check and the rename is replaced;
        // use a no-replace rename (renamex_np / renameat2) if that race ever matters.
        check_dst()?;
        fs::rename(&tmp, dst)?;
        Ok(n)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

const PARTIAL: &str = ".keel-sync-partial";

/// A name [`partial`] makes: `.`, a (maybe shortened) name, [`PARTIAL`], then any digits.
fn is_partial_name(name: &OsStr) -> bool {
    let b = name.as_encoded_bytes();
    let end = b.len() - b.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    b.starts_with(b".") && end > PARTIAL.len() && b[..end].ends_with(PARTIAL.as_bytes())
}

/// Creates an empty `.<name>.keel-sync-partial` in `dir` (a counter added when it is taken),
/// `name` shortened so the whole name fits in 255 bytes. Partial files a killed run left for
/// the same name are removed first.
fn partial(dir: &Path, name: &OsStr) -> anyhow::Result<PathBuf> {
    // 255 less the dot, the suffix and up to 4 counter digits.
    const MAX: usize = 255 - 1 - PARTIAL.len() - 4;
    let mut stem = name.to_os_string();
    if stem.len() > MAX {
        let s = name.to_string_lossy();
        let mut end = MAX;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        stem = s[..end].into();
    }
    let at = |n: u32| {
        let mut t = OsString::from(".");
        t.push(&stem);
        t.push(PARTIAL);
        if n > 0 {
            t.push(n.to_string());
        }
        dir.join(t)
    };
    // shortcut: two runs into one DST at once could remove each other's partial, and a gap
    // in the numbers stops the sweep; upgrade to a SIGINT handler that sets the cancel flag
    // (so no partial is left behind) if that matters.
    for n in 0..=1000 {
        match fs::symlink_metadata(at(n)) {
            Ok(m) if m.is_file() => {
                let _ = fs::remove_file(at(n));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    for n in 0u32.. {
        let p = at(n);
        match fs::File::options().write(true).create_new(true).open(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => {}
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn put(root: &Path, rel: &str, body: &str, age_secs: u64) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn run(src: &Path, dst: &Path, mode: Mode) -> Preview {
        preview(src, dst, mode, &AtomicBool::new(false)).unwrap()
    }

    fn pair() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("src"), t.path().join("dst"));
        fs::create_dir(&s).unwrap();
        fs::create_dir(&d).unwrap();
        (t, s, d)
    }

    fn mtime(p: &Path) -> SystemTime {
        fs::symlink_metadata(p).unwrap().modified().unwrap()
    }

    fn p(s: &str) -> PathBuf {
        s.split('/').collect()
    }

    /// src: new.txt, sub/inner.txt (new folder), changed.txt (newer), same.txt;
    /// dst: changed.txt (older), same.txt, extra.txt, gone/old.txt.
    fn fixture(s: &Path, d: &Path) {
        put(s, "new.txt", "new", 100);
        put(s, "sub/inner.txt", "inner", 100);
        put(s, "changed.txt", "fresh!", 100);
        put(d, "changed.txt", "old", 1000);
        put(s, "same.txt", "same", 500);
        put(d, "same.txt", "same", 500);
        put(d, "extra.txt", "extra", 100);
        put(d, "gone/old.txt", "old", 100);
    }

    #[test]
    fn copy_mode_lists_new_and_changed_files_and_never_deletes() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let got = run(&s, &d, Mode::Copy);
        assert_eq!(
            got.steps,
            vec![
                Step::Update {
                    rel: p("changed.txt"),
                    bytes: 6,
                    dst_bytes: 3,
                    dst_modified: mtime(&d.join("changed.txt")),
                },
                Step::Copy {
                    rel: p("new.txt"),
                    bytes: 3
                },
                Step::MakeFolder { rel: p("sub") },
                Step::Copy {
                    rel: p("sub/inner.txt"),
                    bytes: 5
                },
            ]
        );
        assert_eq!((got.copy_bytes, got.same), (14, 1));
        assert!(d.join("gone/old.txt").exists() && !d.join("new.txt").exists());
    }

    #[test]
    fn mirror_mode_also_deletes_what_src_lacks() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let got = run(&s, &d, Mode::Mirror);
        let deletes: Vec<_> = got
            .steps
            .iter()
            .filter(|s| matches!(s, Step::Delete { .. }))
            .cloned()
            .collect();
        assert_eq!(
            deletes,
            vec![
                Step::Delete {
                    rel: p("extra.txt"),
                    folder: false
                },
                Step::Delete {
                    rel: p("gone"),
                    folder: true
                },
            ]
        );
        assert_eq!(got.steps.len(), 6);
        assert!(d.join("extra.txt").exists());
    }

    #[test]
    fn newer_destination_is_kept_in_copy_mode() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "older source", 1000);
        put(&d, "a.txt", "newer", 100);
        assert_eq!(
            run(&s, &d, Mode::Copy).steps,
            vec![Step::KeepNewer { rel: p("a.txt") }]
        );
        assert_eq!(
            run(&s, &d, Mode::Mirror).steps,
            vec![Step::Update {
                rel: p("a.txt"),
                bytes: 12,
                dst_bytes: 5,
                dst_modified: mtime(&d.join("a.txt")),
            }]
        );
    }

    #[test]
    fn same_size_and_time_is_left_alone() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "abc", 500);
        // One second apart: inside FAT's 2-second precision.
        put(&d, "a.txt", "xyz", 501);
        let got = run(&s, &d, Mode::Mirror);
        assert_eq!((got.steps.len(), got.same, got.copy_bytes), (0, 1, 0));
        // Same size, source clearly newer: an update.
        put(&d, "a.txt", "xyz", 600);
        assert_eq!(run(&s, &d, Mode::Copy).steps.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_skipped_not_followed() {
        let (t, s, d) = pair();
        let outside = t.path().join("outside");
        put(&outside, "secret.txt", "x", 10);
        std::os::unix::fs::symlink(&outside, s.join("linked")).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("dlink")).unwrap();
        let got = run(&s, &d, Mode::Mirror);
        assert_eq!(
            got.steps,
            vec![
                Step::Skip {
                    rel: p("dlink"),
                    why: "link".into()
                },
                Step::Skip {
                    rel: p("linked"),
                    why: "link".into()
                },
            ]
        );
    }

    #[test]
    fn nested_folders_are_refused() {
        let (_t, s, d) = pair();
        let inner = s.join("inner");
        fs::create_dir(&inner).unwrap();
        let no = AtomicBool::new(false);
        for (a, b) in [(&s, &inner), (&inner, &s), (&s, &s)] {
            let e = preview(a, b, Mode::Copy, &no).unwrap_err();
            assert!(e.downcast_ref::<Refused>().is_some(), "{e}");
        }
        let e = preview(&s, &s.join("missing"), Mode::Copy, &no).unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_some(), "{e}");
        put(&s, "a.txt", "a", 10);
        let e = preview(&s, &d, Mode::Copy, &AtomicBool::new(true)).unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_skipped_not_copied() {
        let (_t, s, d) = pair();
        let fifo = |p: &Path| {
            let ok = std::process::Command::new("mkfifo")
                .arg(p)
                .status()
                .unwrap();
            assert!(ok.success());
        };
        fifo(&s.join("pipe"));
        put(&s, "faced.txt", "x", 100);
        fifo(&d.join("faced.txt"));
        fifo(&d.join("dpipe"));
        let skip = |r: &str| Step::Skip {
            rel: p(r),
            why: "not a regular file".into(),
        };
        assert_eq!(
            run(&s, &d, Mode::Copy).steps,
            vec![skip("faced.txt"), skip("pipe")]
        );
        assert_eq!(
            run(&s, &d, Mode::Mirror).steps,
            vec![skip("dpipe"), skip("faced.txt"), skip("pipe")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_destination_root_is_an_error_not_an_empty_plan() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&d).is_ok();
        let got = preview(&s, &d, Mode::Mirror, &AtomicBool::new(false));
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return; // running as root: the folder is still readable
        }
        let e = got.unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_none(), "{e}");
        assert!(e.to_string().starts_with(&d.display().to_string()), "{e}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_folder_reached_through_a_firmlink_is_still_refused() {
        let t = tempfile::tempdir().unwrap();
        let t = fs::canonicalize(t.path()).unwrap();
        let src = t.join("a");
        fs::create_dir(&src).unwrap();
        let data = Path::new("/System/Volumes/Data").join(src.strip_prefix("/").unwrap());
        if !data.exists() {
            return;
        }
        let dst = data.join("b");
        fs::create_dir(&dst).unwrap();
        let no = AtomicBool::new(false);
        for (a, b) in [(&src, &dst), (&dst, &src), (&src, &data)] {
            let e = preview(a, b, Mode::Copy, &no).unwrap_err();
            assert!(e.downcast_ref::<Refused>().is_some(), "{e}");
        }
    }

    /// SRC has `a`, DST has `b`, and the disk takes them as one name: no copy, no delete.
    fn other_spelling(a: &str, b: &str) {
        let (t, s, d) = pair();
        fs::write(t.path().join(a), "probe").unwrap();
        if !t.path().join(b).exists() {
            return; // this volume tells the two spellings apart
        }
        put(&s, a, "src", 100);
        put(&d, b, "dst", 100);
        for mode in [Mode::Copy, Mode::Mirror] {
            assert_eq!(
                run(&s, &d, mode).steps,
                vec![Step::Skip {
                    rel: p(a),
                    why: "the destination has this name in another spelling".into()
                }],
                "{mode:?}"
            );
        }
        assert_eq!(fs::read_to_string(d.join(b)).unwrap(), "dst");
    }

    #[test]
    fn mirror_never_deletes_a_name_the_source_has_in_another_spelling() {
        other_spelling("Read.txt", "read.txt");
    }

    #[test]
    fn mirror_never_deletes_a_name_the_source_has_in_another_normalization() {
        other_spelling("caf\u{e9}.txt", "cafe\u{301}.txt");
    }

    #[test]
    fn make_folder_fails_when_the_folder_appeared_since_the_preview() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        fs::create_dir(&a).unwrap();
        let e = make_folder(&a).unwrap_err();
        assert!(e.to_string().contains("appeared"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn mirror_reports_a_hard_link_the_source_lacks() {
        let (t, s, d) = pair();
        fs::write(t.path().join("a"), "").unwrap();
        if !t.path().join("A").exists() {
            // The temp volume tells case apart: no other spelling to find.
            return;
        }
        put(&s, "Y.txt", "src", 100);
        put(&d, "y.txt", "dst", 100);
        fs::hard_link(d.join("y.txt"), d.join("z.txt")).unwrap();
        let steps = run(&s, &d, Mode::Mirror).steps;
        assert!(
            steps.contains(&Step::Skip {
                rel: p("z.txt"),
                why: HARD_LINK.into()
            }),
            "{steps:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, Step::Delete { rel, .. } if rel == &p("z.txt"))),
            "{steps:?}"
        );
    }

    fn names(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = walkdir(root);
        v.sort();
        v
    }

    fn walkdir(root: &Path) -> Vec<String> {
        let mut v = Vec::new();
        for e in fs::read_dir(root).unwrap() {
            let e = e.unwrap();
            v.push(e.file_name().to_string_lossy().into_owned());
            if e.file_type().unwrap().is_dir() {
                v.extend(walkdir(&e.path()));
            }
        }
        v
    }

    #[test]
    fn apply_copies_new_and_changed_files_and_keeps_newer_ones() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        put(&s, "kept.txt", "older source", 1000);
        put(&d, "kept.txt", "newer", 100);
        let no = AtomicBool::new(false);
        let plan = run(&s, &d, Mode::Copy);
        let got = apply(&s, &d, &plan, &no).unwrap();
        assert_eq!(
            got,
            Applied {
                copied: 2,
                updated: 1,
                folders: 1,
                deleted: 0,
                archived: 0,
                bytes: 14,
                failed: vec![],
                archive_failures_from: None,
            }
        );
        let again = run(&s, &d, Mode::Copy);
        assert!(
            !again
                .steps
                .iter()
                .any(|s| matches!(s, Step::Copy { .. } | Step::Update { .. })),
            "{again:?}"
        );
        assert_eq!(fs::read_to_string(d.join("kept.txt")).unwrap(), "newer");
        assert_eq!(fs::read_to_string(d.join("changed.txt")).unwrap(), "fresh!");
        assert_eq!(
            fs::read_to_string(d.join("sub/inner.txt")).unwrap(),
            "inner"
        );
        for f in ["new.txt", "changed.txt", "sub/inner.txt"] {
            let mt = |r: &Path| fs::metadata(r.join(f)).unwrap().modified().unwrap();
            assert_eq!(mt(&s), mt(&d), "{f}");
        }
        // Nothing deleted, no partial files left.
        assert!(d.join("extra.txt").exists() && d.join("gone/old.txt").exists());
        assert!(!names(&d).iter().any(|n| n.contains("keel-sync-partial")));
    }

    #[test]
    fn apply_refuses_a_mirror_preview() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let plan = run(&s, &d, Mode::Mirror);
        assert!(apply(&s, &d, &plan, &AtomicBool::new(false)).is_err());
        assert!(!d.join("new.txt").exists() && d.join("extra.txt").exists());
    }

    #[test]
    fn apply_never_overwrites_a_file_that_appeared_after_the_preview() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "from src", 100);
        put(&s, "b.txt", "b", 100);
        let plan = run(&s, &d, Mode::Copy);
        fs::write(d.join("a.txt"), "mine").unwrap();
        let got = apply(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        assert_eq!(got.copied, 1);
        assert_eq!(got.failed.len(), 1);
        assert_eq!(got.failed[0].rel, p("a.txt"));
        assert!(got.failed[0].error.contains("appeared"), "{got:?}");
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "b");
        assert_eq!(names(&d), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn apply_leaves_no_partial_files_when_cancelled() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let before = names(&d);
        let plan = run(&s, &d, Mode::Copy);
        let e = apply(&s, &d, &plan, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(e.to_string(), "operation cancelled");
        assert_eq!(names(&d), before);
    }

    fn errors(a: &Applied) -> Vec<(String, String)> {
        let f = |f: &Failure| (f.rel.to_string_lossy().into_owned(), f.error.clone());
        a.failed.iter().map(f).collect()
    }

    #[cfg(unix)]
    #[test]
    fn apply_copies_a_read_only_source_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, s, d) = pair();
        put(&s, "ro.txt", "locked", 100);
        fs::set_permissions(s.join("ro.txt"), fs::Permissions::from_mode(0o444)).unwrap();
        let got = apply(&s, &d, &run(&s, &d, Mode::Copy), &AtomicBool::new(false)).unwrap();
        assert_eq!((got.copied, got.failed.clone()), (1, vec![]), "{got:?}");
        assert_eq!(fs::read_to_string(d.join("ro.txt")).unwrap(), "locked");
        assert_eq!(mtime(&s.join("ro.txt")), mtime(&d.join("ro.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn steps_under_a_failed_folder_are_skipped() {
        let (_t, s, d) = pair();
        put(&s, "sub/x.txt", "x", 100);
        put(&s, "sub/deeper/y.txt", "y", 100);
        let plan = run(&s, &d, Mode::Copy);
        fs::write(d.join("sub"), "in the way").unwrap();
        let got = apply(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        let gone = "its folder could not be made".to_string();
        let e = errors(&got);
        assert_eq!(e.len(), 4, "{e:?}");
        assert_eq!(e[0].0, "sub");
        for (rel, why) in &e[1..] {
            assert_eq!(why, &gone, "{rel}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_never_writes_through_a_folder_swapped_for_a_link() {
        let (t, s, d) = pair();
        let other = t.path().join("other");
        fs::create_dir(&other).unwrap();
        put(&s, "sub/x.txt", "x", 100);
        put(&s, "both/y.txt", "y", 100);
        fs::create_dir(d.join("both")).unwrap();
        let plan = run(&s, &d, Mode::Copy);
        // Made since the preview (sub) and swapped since it (both).
        std::os::unix::fs::symlink(&other, d.join("sub")).unwrap();
        fs::remove_dir(d.join("both")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("both")).unwrap();
        let got = apply(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        assert!(names(&other).is_empty(), "{:?}", names(&other));
        let e = errors(&got);
        let rels: Vec<_> = e.iter().map(|(r, _)| r.as_str()).collect();
        assert_eq!(rels, ["both/y.txt", "sub", "sub/x.txt"], "{e:?}");
        assert_eq!(e[0].1, "a folder on the way was replaced since the preview");
    }

    #[test]
    fn apply_never_overwrites_a_destination_changed_since_the_preview() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "from src", 100);
        put(&d, "a.txt", "old", 1000);
        let plan = run(&s, &d, Mode::Copy);
        fs::write(d.join("a.txt"), "mine").unwrap();
        let got = apply(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        assert_eq!(got.updated, 0);
        assert_eq!(
            errors(&got),
            [(
                "a.txt".into(),
                "the destination changed since the preview".into()
            )]
        );
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "mine");
        assert_eq!(names(&d), vec!["a.txt"]);
    }

    #[test]
    fn apply_copies_a_file_with_a_250_byte_name() {
        let (_t, s, d) = pair();
        let long = "n".repeat(250);
        put(&s, &long, "long", 100);
        let got = apply(&s, &d, &run(&s, &d, Mode::Copy), &AtomicBool::new(false)).unwrap();
        assert_eq!((got.copied, got.failed.clone()), (1, vec![]), "{got:?}");
        assert_eq!(names(&d), vec![long]);
    }

    #[test]
    fn a_partial_left_by_a_killed_run_is_removed_by_the_next() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        fs::write(d.join(".a.txt.keel-sync-partial"), "half").unwrap();
        fs::write(d.join(".a.txt.keel-sync-partial1"), "half").unwrap();
        // Not a regular file: left alone.
        fs::create_dir(d.join(".a.txt.keel-sync-partial2")).unwrap();
        let got = apply(&s, &d, &run(&s, &d, Mode::Copy), &AtomicBool::new(false)).unwrap();
        assert_eq!(got.copied, 1, "{got:?}");
        assert_eq!(names(&d), vec![".a.txt.keel-sync-partial2", "a.txt"]);
    }

    #[test]
    fn is_partial_name_matches_only_keel_temp_names() {
        let long = format!(".{}{PARTIAL}12", "x".repeat(232));
        for n in [
            ".a.txt.keel-sync-partial",
            ".a.txt.keel-sync-partial3",
            &long,
        ] {
            assert!(is_partial_name(OsStr::new(n)), "{n}");
        }
        for n in [
            "x.keel-sync-partial.txt",
            "keel-sync-partial",
            "a.keel-sync-partial",
            ".keel-sync-partial",
            ".a.keel-sync-partial-1",
            "a.txt",
        ] {
            assert!(!is_partial_name(OsStr::new(n)), "{n}");
        }
    }

    #[test]
    fn a_two_way_preview_ignores_partial_files() {
        let (_t, s, d) = pair();
        put(&s, "x.txt", "x", 100);
        put(&d, ".a.txt.keel-sync-partial", "half", 100);
        put(&s, ".b.txt.keel-sync-partial3", "half", 100);
        let plan = run(&s, &d, Mode::TwoWay);
        assert_eq!(plan.steps.len(), 1, "{plan:?}");
        assert!(!plan
            .steps
            .iter()
            .any(|s| s.rel().to_string_lossy().contains("keel-sync-partial")));
    }

    #[test]
    fn a_mirror_never_deletes_partial_files() {
        let (_t, s, d) = pair();
        put(&d, ".a.txt.keel-sync-partial", "half", 100);
        put(&d, "sub/.b.txt.keel-sync-partial1", "half", 100);
        put(&s, "sub/b.txt", "b", 100);
        let plan = run(&s, &d, Mode::Mirror);
        assert!(
            !plan.steps.iter().any(|s| matches!(s, Step::Delete { .. })),
            "{plan:?}"
        );
    }

    #[cfg(unix)]
    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    fn chmod(p: &Path, m: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_copied_back_is_not_world_writable() {
        let (_t, s, d) = pair();
        put(&d, "b.txt", "b", 100);
        chmod(&d.join("b.txt"), 0o777);
        let got = two_way_run(&s, &d);
        assert_eq!((got.copied, got.failed.clone()), (1, vec![]), "{got:?}");
        assert_eq!(mode_of(&s.join("b.txt")), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn an_update_keeps_the_replaced_files_mode() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "old", 1000);
        put(&d, "a.txt", "dst newer", 100);
        chmod(&s.join("a.txt"), 0o600);
        chmod(&d.join("a.txt"), 0o777);
        let got = two_way_run(&s, &d);
        assert_eq!((got.updated, got.failed.clone()), (1, vec![]), "{got:?}");
        assert_eq!(fs::read_to_string(s.join("a.txt")).unwrap(), "dst newer");
        assert_eq!(mode_of(&s.join("a.txt")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_drops_group_and_other_write() {
        let (_t, s, d) = pair();
        put(&s, "a.sh", "a", 100);
        chmod(&s.join("a.sh"), 0o775);
        let got = apply(&s, &d, &run(&s, &d, Mode::Copy), &AtomicBool::new(false)).unwrap();
        assert_eq!((got.copied, got.failed.clone()), (1, vec![]), "{got:?}");
        assert_eq!(mode_of(&d.join("a.sh")), 0o755);
    }

    /// A remove that records each path and moves it into `bin` (a stand-in for the Trash).
    fn binned<'a>(
        bin: &'a Path,
        got: &'a std::cell::RefCell<Vec<PathBuf>>,
    ) -> impl Fn(&Path) -> anyhow::Result<()> + 'a {
        move |p| {
            got.borrow_mut().push(p.to_owned());
            fs::create_dir_all(bin)?;
            Ok(fs::rename(p, bin.join(p.file_name().unwrap()))?)
        }
    }

    fn mirror_run(
        s: &Path,
        d: &Path,
        plan: &Preview,
        remove: &dyn Fn(&Path) -> anyhow::Result<()>,
    ) -> Applied {
        apply_with(s, d, plan, &AtomicBool::new(false), remove).unwrap()
    }

    const CHANGED: &str = "the destination changed since the preview";

    #[test]
    fn a_mirror_run_removes_what_the_source_lacks() {
        let (t, s, d) = pair();
        fixture(&s, &d);
        let bin = t.path().join("bin");
        let got = Default::default();
        let plan = run(&s, &d, Mode::Mirror);
        let a = mirror_run(&s, &d, &plan, &binned(&bin, &got));
        assert_eq!(
            (a.copied, a.updated, a.folders, a.deleted, a.failed.clone()),
            (2, 1, 1, 2, vec![]),
            "{a:?}"
        );
        assert_eq!(got.into_inner(), [d.join("extra.txt"), d.join("gone")]);
        assert_eq!(names(&bin), ["extra.txt", "gone", "old.txt"]);
        assert_eq!(names(&d), names(&s));
        assert!(run(&s, &d, Mode::Mirror).steps.is_empty());
    }

    #[test]
    fn a_mirror_run_replaces_a_newer_destination_file() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "src", 1000);
        put(&d, "a.txt", "newer dst", 100);
        let plan = run(&s, &d, Mode::Mirror);
        let a = mirror_run(&s, &d, &plan, &|_| unreachable!());
        assert_eq!((a.updated, a.failed.clone()), (1, vec![]), "{a:?}");
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "src");
        assert_eq!(mtime(&s.join("a.txt")), mtime(&d.join("a.txt")));
    }

    #[test]
    fn a_delete_is_skipped_when_the_destination_changed_since_the_preview() {
        let (t, s, d) = pair();
        for f in ["f.txt", "g.txt", "ok.txt"] {
            put(&d, f, "dst", 100);
        }
        let plan = run(&s, &d, Mode::Mirror);
        fs::remove_file(d.join("f.txt")).unwrap();
        fs::create_dir(d.join("f.txt")).unwrap();
        fs::remove_file(d.join("g.txt")).unwrap();
        let got = Default::default();
        let a = mirror_run(&s, &d, &plan, &binned(&t.path().join("bin"), &got));
        assert_eq!(
            errors(&a),
            [
                ("f.txt".into(), CHANGED.into()),
                ("g.txt".into(), CHANGED.into())
            ]
        );
        assert_eq!((a.deleted, got.into_inner()), (1, vec![d.join("ok.txt")]));
        assert!(d.join("f.txt").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_delete_never_follows_a_link() {
        let (t, s, d) = pair();
        let other = t.path().join("other");
        put(&other, "keep.txt", "keep", 100);
        put(&d, "ln", "a file at the preview", 100);
        fs::create_dir(d.join("dir")).unwrap();
        let plan = run(&s, &d, Mode::Mirror);
        // Both swapped for links to a folder outside DST since the preview.
        fs::remove_file(d.join("ln")).unwrap();
        fs::remove_dir(d.join("dir")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("ln")).unwrap();
        std::os::unix::fs::symlink(&other, d.join("dir")).unwrap();
        let bin = t.path().join("bin");
        let got = Default::default();
        let a = mirror_run(&s, &d, &plan, &binned(&bin, &got));
        assert_eq!(errors(&a), [("dir".into(), CHANGED.into())]);
        assert_eq!(got.into_inner(), [d.join("ln")]);
        assert!(fs::symlink_metadata(bin.join("ln")).unwrap().is_symlink());
        assert_eq!(names(&other), ["keep.txt"]);
    }

    #[test]
    fn a_failed_remove_is_a_failure_and_the_run_goes_on() {
        let (_t, s, d) = pair();
        put(&d, "a.txt", "a", 100);
        put(&d, "b.txt", "b", 100);
        put(&s, "z.txt", "z", 100);
        let plan = run(&s, &d, Mode::Mirror);
        let a = mirror_run(&s, &d, &plan, &|p| {
            if p.ends_with("a.txt") {
                Err(anyhow!("no Trash here"))
            } else {
                Ok(fs::remove_file(p)?)
            }
        });
        assert_eq!(errors(&a), [("a.txt".into(), "no Trash here".into())]);
        assert_eq!((a.deleted, a.copied), (1, 1));
        assert_eq!(names(&d), ["a.txt", "z.txt"]);
    }

    fn run_excluding(src: &Path, dst: &Path, mode: Mode, x: &[&str]) -> anyhow::Result<Preview> {
        let x: Vec<String> = x.iter().map(|x| x.to_string()).collect();
        preview_excluding(src, dst, mode, &x, &AtomicBool::new(false))
    }

    #[test]
    fn excluded_names_are_not_copied_or_walked() {
        let (_t, s, d) = pair();
        put(&s, "keep.txt", "k", 100);
        put(&s, "skip.tmp", "s", 100);
        put(&s, "node_modules/x.js", "x", 100);
        put(&s, "sub/deep.tmp", "d", 100);
        let plan = run_excluding(&s, &d, Mode::Copy, &["*.tmp", "", "node_modules"]).unwrap();
        let rels: Vec<_> = plan.steps.iter().map(|s| s.rel().to_owned()).collect();
        assert_eq!(rels, [p("keep.txt"), p("sub")]);
        let a = apply(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        assert_eq!(a.copied, 1);
        assert!(d.join("keep.txt").exists());
        assert!(!d.join("skip.tmp").exists() && !d.join("node_modules").exists());
    }

    #[test]
    fn mirror_never_deletes_excluded_names() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        put(&d, "a.txt", "a", 100);
        put(&d, "extra.log", "e", 100);
        put(&d, "cache.tmp", "c", 100);
        put(&d, "sub/old.tmp", "o", 100);
        put(&s, "sub/new.txt", "n", 100);
        let plan = run_excluding(&s, &d, Mode::Mirror, &["*.tmp"]).unwrap();
        let deletes: Vec<_> = plan
            .steps
            .iter()
            .filter(|s| matches!(s, Step::Delete { .. }))
            .map(|s| s.rel().to_owned())
            .collect();
        assert_eq!(deletes, [p("extra.log")]);
    }

    fn deletes(plan: &Preview) -> Vec<(PathBuf, bool)> {
        plan.steps
            .iter()
            .filter_map(|s| match s {
                Step::Delete { rel, folder } => Some((rel.clone(), *folder)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn mirror_keeps_excluded_names_inside_a_folder_only_dst_has() {
        let (t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        put(&d, "old/keep.tmp", "k", 100);
        put(&d, "old/drop.txt", "d", 100);
        put(&d, "old/sub/x.txt", "x", 100);
        let plan = run_excluding(&s, &d, Mode::Mirror, &["*.tmp"]).unwrap();
        assert_eq!(
            deletes(&plan),
            [(p("old/drop.txt"), false), (p("old/sub"), true)]
        );
        let got = Default::default();
        let a = mirror_run(&s, &d, &plan, &binned(&t.path().join("bin"), &got));
        assert_eq!((a.deleted, a.failed.clone()), (2, vec![]), "{a:?}");
        assert_eq!(names(&d.join("old")), ["keep.tmp"]);
    }

    #[test]
    fn mirror_still_deletes_a_dst_only_folder_in_one_step_without_excluded_names() {
        let (_t, s, d) = pair();
        put(&d, "old/a.txt", "a", 100);
        put(&d, "old/sub/b.txt", "b", 100);
        let plan = run_excluding(&s, &d, Mode::Mirror, &["*.tmp"]).unwrap();
        assert_eq!(plan.steps.len(), 1, "{plan:?}");
        assert_eq!(deletes(&plan), [(p("old"), true)]);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn exclude_ignores_case_on_case_blind_platforms() {
        let (_t, s, d) = pair();
        put(&s, "a.tmp", "a", 100);
        put(&s, "b.txt", "b", 100);
        let plan = run_excluding(&s, &d, Mode::Copy, &["*.TMP"]).unwrap();
        let rels: Vec<_> = plan.steps.iter().map(|s| s.rel().to_owned()).collect();
        assert_eq!(rels, [p("b.txt")]);
    }

    #[test]
    fn exclude_with_a_path_is_refused() {
        let (_t, s, d) = pair();
        for x in ["a/b", "a\\b"] {
            let e = run_excluding(&s, &d, Mode::Copy, &[x]).unwrap_err();
            assert!(e.downcast_ref::<Refused>().is_some(), "{e}");
            assert_eq!(
                e.to_string(),
                format!("--exclude matches names, not paths: {x}")
            );
        }
    }

    #[test]
    fn two_way_copies_each_sides_new_files() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "aa", 100);
        put(&d, "b.txt", "bbb", 100);
        put(&d, "only/c.txt", "c", 100);
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![
                Step::Copy {
                    rel: p("a.txt"),
                    bytes: 2
                },
                Step::CopyBack {
                    rel: p("b.txt"),
                    bytes: 3
                },
                Step::MakeFolderBack { rel: p("only") },
                Step::CopyBack {
                    rel: p("only/c.txt"),
                    bytes: 1
                },
            ]
        );
        assert_eq!((got.copy_bytes, got.same), (6, 0));
    }

    #[test]
    fn two_way_newer_side_wins() {
        let (_t, s, d) = pair();
        put(&s, "s.txt", "src newer", 100);
        put(&d, "s.txt", "old", 1000);
        put(&s, "d.txt", "old", 1000);
        put(&d, "d.txt", "dst newer", 100);
        put(&s, "same.txt", "x", 500);
        put(&d, "same.txt", "x", 500);
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![
                Step::UpdateBack {
                    rel: p("d.txt"),
                    bytes: 9,
                    dst_bytes: 3,
                    dst_modified: mtime(&s.join("d.txt")),
                },
                Step::Update {
                    rel: p("s.txt"),
                    bytes: 9,
                    dst_bytes: 3,
                    dst_modified: mtime(&d.join("s.txt")),
                },
            ]
        );
        assert_eq!((got.copy_bytes, got.same), (18, 1));
    }

    /// SRC and DST `a.txt` with the given bodies and the same modification time.
    fn same_time_pair(src_body: &str, dst_body: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (t, s, d) = pair();
        let when = SystemTime::now() - Duration::from_secs(100);
        for (dir, body) in [(&s, src_body), (&d, dst_body)] {
            fs::write(dir.join("a.txt"), body).unwrap();
            let f = fs::File::options().write(true).open(dir.join("a.txt"));
            f.unwrap().set_modified(when).unwrap();
        }
        (t, s, d)
    }

    fn checked(s: &Path, d: &Path, mode: Mode, checksum: bool) -> anyhow::Result<Preview> {
        preview_checked(s, d, mode, &[], checksum, &AtomicBool::new(false))
    }

    #[test]
    fn checksum_finds_a_same_size_same_time_file_that_differs() {
        let (_t, s, d) = same_time_pair("aaaa", "bbbb");
        let plain = checked(&s, &d, Mode::Copy, false).unwrap();
        assert_eq!((plain.same, plain.steps.len()), (1, 0));
        let p = checked(&s, &d, Mode::Copy, true).unwrap();
        assert_eq!(p.same, 0);
        assert!(
            matches!(&p.steps[..], [Step::Update { rel, bytes: 4, .. }] if rel == Path::new("a.txt")),
            "{:?}",
            p.steps
        );
        assert_eq!(p.copy_bytes, 4);
        let a = apply(&s, &d, &p, &AtomicBool::new(false)).unwrap();
        assert!(a.failed.is_empty(), "{:?}", a.failed);
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "aaaa");
    }

    #[test]
    fn checksum_keeps_identical_files_same() {
        let (_t, s, d) = same_time_pair("aaaa", "aaaa");
        for mode in [Mode::Copy, Mode::Mirror, Mode::TwoWay] {
            let p = checked(&s, &d, mode, true).unwrap();
            assert!(p.steps.is_empty(), "{mode:?}: {:?}", p.steps);
        }
        assert_eq!(checked(&s, &d, Mode::Copy, true).unwrap().same, 1);
    }

    #[test]
    fn checksum_two_way_difference_is_a_both_sides_skip() {
        let (_t, s, d) = same_time_pair("aaaa", "bbbb");
        let two = checked(&s, &d, Mode::TwoWay, true).unwrap();
        assert_eq!(
            two.steps,
            vec![Step::Skip {
                rel: p("a.txt"),
                why: BOTH_SIDES.into()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn checksum_skips_a_file_it_cannot_open() {
        use std::os::unix::fs::PermissionsExt;
        let (_t, s, d) = same_time_pair("aaaa", "bbbb");
        fs::set_permissions(d.join("a.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(d.join("a.txt")).is_ok() {
            return; // root reads anything
        }
        let p = checked(&s, &d, Mode::Copy, true).unwrap();
        assert!(
            matches!(&p.steps[..], [Step::Skip { rel, .. }] if rel == Path::new("a.txt")),
            "{:?}",
            p.steps
        );
    }

    #[test]
    fn checksum_cancel_stops_the_preview() {
        let (_t, s, d) = same_time_pair("aaaa", "aaaa");
        let r = preview_checked(&s, &d, Mode::Copy, &[], true, &AtomicBool::new(true));
        assert!(r.is_err());
    }

    /// Gives `left` bytes of `a`, then fails.
    struct Failing(usize);

    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("disk gone"));
            }
            let n = self.0.min(buf.len());
            buf[..n].fill(b'a');
            self.0 -= n;
            Ok(n)
        }
    }

    fn walker<'a>(cancel: &'a AtomicBool, none: &'a BTreeSet<PathBuf>) -> Walk<'a> {
        Walk {
            mode: Mode::Copy,
            cancel,
            exclude: Vec::new(),
            checksum: true,
            known_different: none,
            differ: BTreeSet::new(),
            out: Preview::default(),
            archive: Vec::new(),
        }
    }

    #[test]
    fn checksum_read_error_is_a_skip_not_an_update() {
        let no = AtomicBool::new(false);
        let r = |a: &mut dyn Read, b: &mut dyn Read| same_bytes(a, b, &no).unwrap();
        assert!(r(&mut Failing(2), &mut &b"aaaa"[..]).is_err());
        assert!(r(&mut &b"aaaa"[..], &mut Failing(2)).is_err());
        // A short file is a difference, not an error.
        assert!(!r(&mut &b"aaaa"[..], &mut &b"aa"[..]).unwrap());
        assert!(!r(&mut &b"aa"[..], &mut &b"aaaa"[..]).unwrap());
        assert!(r(&mut &b"aaaa"[..], &mut &b"aaaa"[..]).unwrap());
        let none = BTreeSet::new();
        let mut w = walker(&no, &none);
        let got = w.bytes_match(Path::new("a.txt"), &mut Failing(2), &mut &b"aaaa"[..]);
        assert_eq!(got.unwrap(), None);
        assert_eq!(
            w.out.steps,
            vec![Step::Skip {
                rel: p("a.txt"),
                why: "disk gone".into()
            }]
        );
        assert_eq!(w.out.copy_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn checksum_skips_an_entry_that_is_not_a_regular_file() {
        let (_t, s, d) = same_time_pair("aaaa", "aaaa");
        let fifo = d.join("pipe");
        let ok = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(ok.unwrap().success());
        let (no, none) = (AtomicBool::new(false), BTreeSet::new());
        let mut w = walker(&no, &none);
        w.compare(&s.join("a.txt"), &fifo, p("a.txt")).unwrap();
        assert_eq!(
            w.out.steps,
            vec![Step::Skip {
                rel: p("a.txt"),
                why: SPECIAL.into()
            }]
        );
        // Opening a FIFO with no writer must not block, and a link is never followed.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(open_file(&fifo).map(|f| f.is_some())).unwrap());
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("open blocked");
        assert!(!got.unwrap());
        let link = d.join("link");
        std::os::unix::fs::symlink(d.join("a.txt"), &link).unwrap();
        assert!(open_file(&link).is_err());
        assert!(open_file(&d.join("a.txt")).unwrap().is_some());
    }

    #[test]
    fn checksum_two_way_reads_each_file_once() {
        let (_t, s, d) = same_time_pair("aaaa", "aaaa");
        let when = mtime(&s.join("a.txt"));
        for dir in [&s, &d] {
            fs::write(dir.join("b.txt"), "bbbb").unwrap();
            let f = fs::File::options().write(true).open(dir.join("b.txt"));
            f.unwrap().set_modified(when).unwrap();
        }
        READS.with(|r| r.set(0));
        let two = checked(&s, &d, Mode::TwoWay, true).unwrap();
        assert!(two.steps.is_empty(), "{:?}", two.steps);
        assert_eq!(READS.with(|r| r.get()), 2);
        let (_t, s, d) = same_time_pair("aaaa", "bbbb");
        READS.with(|r| r.set(0));
        let two = checked(&s, &d, Mode::TwoWay, true).unwrap();
        assert_eq!(READS.with(|r| r.get()), 1);
        assert!(matches!(&two.steps[..], [Step::Skip { why, .. }] if why == BOTH_SIDES));
    }

    #[test]
    fn two_way_conflict_on_both_sides_is_skipped() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "one", 100);
        put(&d, "a.txt", "other", 100);
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![Step::Skip {
                rel: p("a.txt"),
                why: BOTH_SIDES.into()
            }]
        );
        assert_eq!(got.copy_bytes, 0);
    }

    #[test]
    fn two_way_never_deletes() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let got = run(&s, &d, Mode::TwoWay);
        assert!(!got.steps.iter().any(|s| matches!(s, Step::Delete { .. })));
        let rels: Vec<_> = got.steps.iter().map(|s| s.rel().to_owned()).collect();
        assert!(rels.contains(&p("extra.txt")) && rels.contains(&p("gone/old.txt")));
        assert!(rels.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn two_way_lists_a_folder_file_conflict_once() {
        let (_t, s, d) = pair();
        fs::create_dir(s.join("x")).unwrap();
        put(&d, "x", "file", 100);
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![Step::Skip {
                rel: p("x"),
                why: "a file in the destination has this folder's name".into()
            }]
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn two_way_lists_another_spelling_once() {
        let (_t, s, d) = pair();
        put(&s, "Foo.txt", "a", 100);
        put(&d, "foo.txt", "b", 100);
        if !d.join("FOO.txt").exists() {
            return; // a case-sensitive temp volume makes no other-spelling skip
        }
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![Step::Skip {
                rel: p("Foo.txt"),
                why: OTHER_SPELLING.into()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn two_way_keeps_a_link_skip_once() {
        let (_t, s, d) = pair();
        std::os::unix::fs::symlink("nowhere", s.join("l")).unwrap();
        std::os::unix::fs::symlink("nowhere", d.join("l")).unwrap();
        let got = run(&s, &d, Mode::TwoWay);
        assert_eq!(
            got.steps,
            vec![Step::Skip {
                rel: p("l"),
                why: "link".into()
            }]
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn exclude_matches_nfd_names_with_an_nfc_pattern() {
        let (_t, s, d) = pair();
        put(&d, "Re\u{301}sume\u{301}.pdf", "cv", 100);
        let x = ["R\u{e9}sum\u{e9}*"];
        let plan = run_excluding(&s, &d, Mode::Mirror, &x).unwrap();
        assert!(!plan.steps.iter().any(|s| matches!(s, Step::Delete { .. })));
        let plan = run_excluding(&s, &d, Mode::TwoWay, &x).unwrap();
        assert!(!plan
            .steps
            .iter()
            .any(|s| matches!(s, Step::CopyBack { .. })));
    }

    #[test]
    fn two_way_excludes_names_on_both_sides() {
        let (_t, s, d) = pair();
        put(&s, "a.tmp", "a", 100);
        put(&d, "b.tmp", "b", 100);
        put(&d, "c.txt", "c", 100);
        let plan = run_excluding(&s, &d, Mode::TwoWay, &["*.tmp"]).unwrap();
        assert_eq!(
            plan.steps,
            vec![Step::CopyBack {
                rel: p("c.txt"),
                bytes: 1
            }]
        );
    }

    #[test]
    fn apply_refuses_a_two_way_preview() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        put(&d, "b.txt", "b", 100);
        let plan = run(&s, &d, Mode::TwoWay);
        let no = AtomicBool::new(false);
        let e = apply(&s, &d, &plan, &no).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a two-way preview runs both ways (apply_two_way)"
        );
        assert!(apply_with(&s, &d, &plan, &no, &|_| unreachable!()).is_err());
        assert!(!d.join("a.txt").exists() && !s.join("b.txt").exists());
        // The both-sides skip alone is refused too.
        put(&d, "a.txt", "other", 100);
        fs::remove_file(d.join("b.txt")).unwrap();
        let plan = run(&s, &d, Mode::TwoWay);
        assert_eq!(plan.steps.len(), 1);
        assert!(apply(&s, &d, &plan, &no).is_err());
    }

    fn two_way_run(s: &Path, d: &Path) -> Applied {
        let plan = run(s, d, Mode::TwoWay);
        apply_two_way(s, d, &plan, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn two_way_run_copies_both_ways() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "aa", 100);
        put(&d, "b.txt", "bbb", 200);
        put(&d, "only/c.txt", "c", 300);
        let got = two_way_run(&s, &d);
        assert_eq!(
            (got.copied, got.updated, got.folders, got.bytes),
            (3, 0, 1, 6)
        );
        assert!(got.failed.is_empty(), "{got:?}");
        for f in ["a.txt", "b.txt", "only/c.txt"] {
            assert_eq!(
                fs::read(s.join(f)).unwrap(),
                fs::read(d.join(f)).unwrap(),
                "{f}"
            );
            assert_eq!(mtime(&s.join(f)), mtime(&d.join(f)), "{f}");
        }
        assert!(!run(&s, &d, Mode::TwoWay)
            .steps
            .iter()
            .any(|s| !matches!(s, Step::Skip { .. })));
    }

    #[test]
    fn two_way_run_newer_side_wins() {
        let (_t, s, d) = pair();
        put(&s, "d.txt", "old", 110);
        put(&d, "d.txt", "dst newer", 100);
        put(&s, "s.txt", "src newer", 100);
        put(&d, "s.txt", "old", 110);
        let got = two_way_run(&s, &d);
        assert_eq!((got.copied, got.updated), (0, 2));
        assert!(got.failed.is_empty(), "{got:?}");
        for (f, body) in [("d.txt", "dst newer"), ("s.txt", "src newer")] {
            assert_eq!(fs::read_to_string(s.join(f)).unwrap(), body);
            assert_eq!(fs::read_to_string(d.join(f)).unwrap(), body);
        }
    }

    #[test]
    fn two_way_run_leaves_conflicts_alone() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "one", 100);
        put(&d, "a.txt", "other", 100);
        let got = two_way_run(&s, &d);
        assert_eq!(got, Applied::default());
        assert_eq!(fs::read_to_string(s.join("a.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "other");
    }

    #[test]
    fn two_way_run_refuses_a_mirror_preview() {
        let (_t, s, d) = pair();
        fixture(&s, &d);
        let plan = run(&s, &d, Mode::Mirror);
        assert!(apply_two_way(&s, &d, &plan, &AtomicBool::new(false)).is_err());
        assert!(!d.join("new.txt").exists() && d.join("extra.txt").exists());
        assert!(!s.join("extra.txt").exists());
    }

    #[test]
    fn two_way_run_refuses_a_src_file_changed_since_the_preview() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "old", 1000);
        put(&d, "a.txt", "dst newer", 100);
        put(&d, "b.txt", "b", 100);
        let plan = run(&s, &d, Mode::TwoWay);
        fs::write(s.join("a.txt"), "my edit").unwrap();
        let got = apply_two_way(&s, &d, &plan, &AtomicBool::new(false)).unwrap();
        assert_eq!((got.copied, got.updated), (1, 0));
        assert_eq!(
            errors(&got),
            [(
                "a.txt".into(),
                "to SRC: the destination changed since the preview".into()
            )]
        );
        assert_eq!(fs::read_to_string(s.join("a.txt")).unwrap(), "my edit");
        assert_eq!(fs::read_to_string(s.join("b.txt")).unwrap(), "b");
    }

    #[test]
    fn two_way_run_stops_when_cancelled() {
        let (_t, s, d) = pair();
        put(&d, "b.txt", "b", 100);
        let plan = run(&s, &d, Mode::TwoWay);
        let e = apply_two_way(&s, &d, &plan, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(e.to_string(), "operation cancelled");
        assert!(!s.join("b.txt").exists());
    }

    fn archive_steps(p: &Preview) -> Vec<PathBuf> {
        p.steps
            .iter()
            .filter(|s| matches!(s, Step::Archive { .. }))
            .map(|s| s.rel().to_owned())
            .collect()
    }

    #[test]
    fn archive_preview_lists_copies_then_source_files() {
        let (_t, s, d) = pair();
        put(&s, "new.txt", "new", 100);
        put(&s, "changed.txt", "fresh!", 100);
        put(&d, "changed.txt", "old", 1000);
        put(&s, "same.txt", "same", 500);
        put(&d, "same.txt", "same", 500);
        put(&s, "kept.txt", "old", 1000);
        put(&d, "kept.txt", "newer", 100);
        let got = run(&s, &d, Mode::Archive);
        let kinds: Vec<(&str, PathBuf)> = got
            .steps
            .iter()
            .map(|s| {
                let k = match s {
                    Step::Copy { .. } => "copy",
                    Step::Update { .. } => "update",
                    Step::KeepNewer { .. } => "keep",
                    Step::Archive { .. } => "archive",
                    _ => "other",
                };
                (k, s.rel().to_owned())
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("update", p("changed.txt")),
                ("keep", p("kept.txt")),
                ("copy", p("new.txt")),
                ("archive", p("changed.txt")),
                ("archive", p("new.txt")),
                ("archive", p("same.txt")),
            ]
        );
        assert!(got.steps.contains(&Step::Archive {
            rel: p("same.txt"),
            bytes: 4,
            src_modified: mtime(&s.join("same.txt")),
        }));
        // The copy steps are exactly copy mode's.
        let copy = run(&s, &d, Mode::Copy);
        assert_eq!(&got.steps[..3], &copy.steps[..]);
        assert_eq!((got.copy_bytes, got.same), (copy.copy_bytes, copy.same));
    }

    fn archive_run(s: &Path, d: &Path, plan: &Preview, bin: &Path) -> (Applied, Vec<PathBuf>) {
        let got = std::cell::RefCell::new(Vec::new());
        let a = apply_archive(s, d, plan, &AtomicBool::new(false), &binned(bin, &got)).unwrap();
        (a, got.into_inner())
    }

    #[test]
    fn archive_run_trashes_only_files_that_match() {
        let (t, s, d) = pair();
        put(&s, "new.txt", "new", 100);
        put(&s, "sub/inner.txt", "inner", 100);
        put(&s, "changed.txt", "fresh!", 100);
        put(&d, "changed.txt", "old", 1000);
        put(&s, "same.txt", "same", 500);
        put(&d, "same.txt", "same", 500);
        put(&s, "kept.txt", "old", 1000);
        put(&d, "kept.txt", "newer", 100);
        let plan = run(&s, &d, Mode::Archive);
        let bin = t.path().join("bin");
        let (a, trashed) = archive_run(&s, &d, &plan, &bin);
        assert_eq!(a.failed, vec![]);
        assert_eq!((a.copied, a.updated, a.archived), (2, 1, 4), "{a:?}");
        assert_eq!(
            trashed,
            ["changed.txt", "new.txt", "same.txt", "sub/inner.txt"]
                .map(|r| s.join(p(r)))
                .to_vec()
        );
        // Only the file whose DST copy is newer stays; the emptied folder stays too.
        assert_eq!(names(&s), vec!["kept.txt", "sub"]);
        assert_eq!(fs::read_to_string(d.join("changed.txt")).unwrap(), "fresh!");
        assert_eq!(
            fs::read_to_string(d.join("sub/inner.txt")).unwrap(),
            "inner"
        );
        assert_eq!(fs::read_to_string(d.join("kept.txt")).unwrap(), "newer");
        assert_eq!(fs::read_to_string(bin.join("same.txt")).unwrap(), "same");
    }

    #[test]
    fn archive_never_trashes_a_source_changed_since_the_preview() {
        let (t, s, d) = pair();
        put(&s, "a.txt", "aa", 100);
        put(&s, "b.txt", "bb", 100);
        let plan = run(&s, &d, Mode::Archive);
        put(&s, "a.txt", "changed", 50);
        let (a, trashed) = archive_run(&s, &d, &plan, &t.path().join("bin"));
        assert_eq!(trashed, vec![s.join("b.txt")]);
        assert_eq!(a.archived, 1);
        assert_eq!(
            errors(&a),
            vec![(
                "a.txt".to_string(),
                "the source changed since the preview".to_string()
            )]
        );
        assert_eq!(fs::read_to_string(s.join("a.txt")).unwrap(), "changed");
    }

    #[test]
    fn archive_never_trashes_a_file_whose_destination_copy_differs() {
        let (t, s, d) = pair();
        put(&s, "a.txt", "aa", 500);
        put(&d, "a.txt", "aa", 500);
        let plan = run(&s, &d, Mode::Archive);
        put(&d, "a.txt", "other", 500);
        let (a, trashed) = archive_run(&s, &d, &plan, &t.path().join("bin"));
        assert_eq!(trashed, Vec::<PathBuf>::new());
        assert_eq!(
            errors(&a),
            vec![(
                "a.txt".to_string(),
                "the destination copy does not match".to_string()
            )]
        );
        assert!(s.join("a.txt").exists());
    }

    #[test]
    fn archive_never_trashes_a_same_size_file_whose_destination_bytes_differ() {
        let (t, s, d) = pair();
        put(&s, "f", "abc", 500);
        put(&d, "f", "xyz", 500);
        fs::File::options()
            .write(true)
            .open(d.join("f"))
            .unwrap()
            .set_modified(mtime(&s.join("f")))
            .unwrap();
        let plan = run(&s, &d, Mode::Archive);
        assert_eq!((plan.same, archive_steps(&plan)), (1, vec![p("f")]));
        let (a, trashed) = archive_run(&s, &d, &plan, &t.path().join("bin"));
        assert_eq!(trashed, Vec::<PathBuf>::new());
        assert_eq!(
            errors(&a),
            vec![(
                "f".to_string(),
                "the destination copy does not match".to_string()
            )]
        );
        assert_eq!(fs::read_to_string(s.join("f")).unwrap(), "abc");
    }

    #[test]
    fn archive_skips_files_below_a_failed_folder() {
        let (t, s, d) = pair();
        put(&s, "top.txt", "t", 100);
        put(&s, "sub/deep/x.txt", "x", 100);
        put(&s, "sub/y.txt", "y", 100);
        let plan = run(&s, &d, Mode::Archive);
        // Something planted where the folder should be made.
        fs::write(d.join("sub"), "in the way").unwrap();
        let (a, trashed) = archive_run(&s, &d, &plan, &t.path().join("bin"));
        assert_eq!(trashed, vec![s.join("top.txt")]);
        assert_eq!(a.archived, 1);
        // Every failure is from the copy phase: nothing under sub/ was tried.
        assert_eq!(a.archive_failures_from, Some(a.failed.len()));
        assert!(a.failed.iter().any(|f| f.rel == p("sub")), "{a:?}");
        assert!(s.join("sub/deep/x.txt").exists() && s.join("sub/y.txt").exists());
    }

    #[test]
    fn archive_never_trashes_excluded_names() {
        let (t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        put(&s, "x.tmp", "x", 100);
        put(&d, "y.tmp", "y", 500);
        put(&s, "y.tmp", "y", 500);
        let x = vec!["*.tmp".to_string()];
        let plan = preview_excluding(&s, &d, Mode::Archive, &x, &AtomicBool::new(false)).unwrap();
        assert_eq!(archive_steps(&plan), vec![p("a.txt")]);
        let (a, _) = archive_run(&s, &d, &plan, &t.path().join("bin"));
        assert_eq!(a.archived, 1);
        assert_eq!(names(&s), vec!["x.tmp", "y.tmp"]);
    }

    #[cfg(unix)]
    #[test]
    fn archive_never_lists_links_or_skips() {
        let (_t, s, d) = pair();
        put(&s, "target.txt", "t", 100);
        put(&d, "target.txt", "t", 100);
        std::os::unix::fs::symlink(s.join("target.txt"), s.join("l")).unwrap();
        let plan = run(&s, &d, Mode::Archive);
        assert_eq!(archive_steps(&plan), vec![p("target.txt")]);
    }

    #[test]
    fn copy_and_mirror_runs_refuse_an_archive_preview() {
        let (_t, s, d) = pair();
        put(&s, "a.txt", "a", 100);
        let plan = run(&s, &d, Mode::Archive);
        let no = AtomicBool::new(false);
        let e = apply(&s, &d, &plan, &no).unwrap_err();
        assert_eq!(
            e.to_string(),
            "an archive preview runs through apply_archive"
        );
        let e = apply_with(&s, &d, &plan, &no, &|_| Ok(())).unwrap_err();
        assert_eq!(
            e.to_string(),
            "an archive preview runs through apply_archive"
        );
        assert!(!d.join("a.txt").exists());
        assert!(s.join("a.txt").exists());
        // And an archive run refuses a mirror preview.
        put(&d, "extra.txt", "x", 100);
        let mirror = run(&s, &d, Mode::Mirror);
        assert!(apply_archive(&s, &d, &mirror, &no, &|_| Ok(())).is_err());
    }
}
