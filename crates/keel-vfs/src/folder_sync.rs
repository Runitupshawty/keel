//! Folder sync (Backlog 8): a read-only preview of what a one-way copy or mirror from one
//! local folder to another would do, and [`apply`], which runs a copy-mode preview (new and
//! changed files only, never a delete). Running a mirror comes in a later slice. See
//! docs/folder-sync.md.

use anyhow::{anyhow, Context};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, FileType, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// FAT keeps modification times to 2 seconds: closer times count as the same.
const SLACK: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// New and changed files go across; a newer destination file is kept; nothing is deleted.
    Copy,
    /// The destination is made to match the source: newer destination files are replaced
    /// and what the source lacks is deleted.
    Mirror,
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
}

impl Step {
    pub fn rel(&self) -> &Path {
        match self {
            Step::Copy { rel, .. }
            | Step::Update { rel, .. }
            | Step::MakeFolder { rel }
            | Step::Delete { rel, .. }
            | Step::KeepNewer { rel }
            | Step::Skip { rel, .. } => rel,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Preview {
    /// Sorted by `rel`.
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
    let folder = |p: &Path| -> anyhow::Result<PathBuf> {
        let c = fs::canonicalize(p).map_err(|e| Refused(format!("{}: {e}", p.display())))?;
        if !c.is_dir() {
            return Err(Refused(format!("{} is not a folder", p.display())).into());
        }
        Ok(c)
    };
    let (s, d) = (folder(src)?, folder(dst)?);
    if s == d {
        return Err(Refused("the source and destination are the same folder".into()).into());
    }
    if d.starts_with(&s) || s.starts_with(&d) {
        return Err(Refused("one folder is inside the other".into()).into());
    }
    let mut w = Walk {
        mode,
        cancel,
        out: Preview::default(),
    };
    w.both(&s, &d, Path::new(""))?;
    w.out.steps.sort_by(|a, b| a.rel().cmp(b.rel()));
    Ok(w.out)
}

struct Walk<'a> {
    mode: Mode,
    cancel: &'a AtomicBool,
    out: Preview,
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

    fn skip(&mut self, rel: PathBuf, why: impl Into<String>) {
        self.out.steps.push(Step::Skip {
            rel,
            why: why.into(),
        });
    }

    /// A folder on both sides.
    // shortcut: names match by exact bytes, so on a case-blind disk `A.txt` vs `a.txt` shows
    // as copy plus (mirror) delete; fold case per volume when execution lands.
    fn both(&mut self, src: &Path, dst: &Path, rel: &Path) -> anyhow::Result<()> {
        let (s, d) = match (list(src), list(dst)) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(e), _) | (_, Err(e)) => {
                self.skip(rel.to_owned(), e.to_string());
                return Ok(());
            }
        };
        for (name, st) in &s {
            self.check()?;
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
                None => None,
                Some(Ok(t)) => Some(t),
                Some(Err(e)) => {
                    self.skip(r, e.to_string());
                    continue;
                }
            };
            if st.is_symlink() || dt.is_some_and(|t| t.is_symlink()) {
                self.skip(r, "link");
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
                    Some(_) => self.compare(&sp, &dp, r),
                }
            }
        }
        if self.mode == Mode::Mirror {
            for (name, dt) in d.iter().filter(|(n, _)| !s.contains_key(*n)) {
                self.check()?;
                let r = rel.join(name);
                match dt {
                    Err(e) => self.skip(r, e.to_string()),
                    Ok(t) if t.is_symlink() => self.skip(r, "link"),
                    Ok(t) => self.out.steps.push(Step::Delete {
                        rel: r,
                        folder: t.is_dir(),
                    }),
                }
            }
        }
        Ok(())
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
            let r = rel.join(&name);
            match st {
                Err(e) => self.skip(r, e.to_string()),
                Ok(t) if t.is_symlink() => self.skip(r, "link"),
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
                self.out.steps.push(Step::Copy {
                    rel,
                    bytes: m.len(),
                });
            }
            Err(e) => self.skip(rel, e.to_string()),
        }
    }

    /// A file on both sides.
    fn compare(&mut self, src: &Path, dst: &Path, rel: PathBuf) {
        let times = |p: &Path| -> anyhow::Result<(Metadata, std::time::SystemTime)> {
            let m = fs::symlink_metadata(p)?;
            let t = m.modified().with_context(|| p.display().to_string())?;
            Ok((m, t))
        };
        let ((sm, st), (dm, dt)) = match (times(src), times(dst)) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(e), _) | (_, Err(e)) => return self.skip(rel, e.to_string()),
        };
        let dst_newer = dt.duration_since(st).is_ok_and(|d| d > SLACK);
        let src_newer = st.duration_since(dt).is_ok_and(|d| d > SLACK);
        if sm.len() == dm.len() && !dst_newer && !src_newer {
            self.out.same += 1;
        } else if dst_newer && self.mode == Mode::Copy {
            self.out.steps.push(Step::KeepNewer { rel });
        } else {
            self.out.copy_bytes += sm.len();
            self.out.steps.push(Step::Update {
                rel,
                bytes: sm.len(),
            });
        }
    }
}

/// What [`apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Applied {
    pub copied: u64,
    pub updated: u64,
    pub folders: u64,
    /// Bytes written by the copies and updates.
    pub bytes: u64,
    pub failed: Vec<Failure>,
}

/// One step that could not be done; the run went on without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Failure {
    #[serde(serialize_with = "crate::du::lossy_path")]
    pub rel: PathBuf,
    pub error: String,
}

/// Runs a copy-mode `preview` of `src` to `dst`: makes its folders and writes its copies
/// and updates, each file through a temporary file renamed into place. Keep-newer and skip
/// steps are left alone. A mirror preview (one with deletes) is refused. A step that fails
/// goes into [`Applied::failed`] and the run goes on; cancelling stops before the next step.
pub fn apply(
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
            "this preview deletes files (mirror mode); only copy mode can be run"
        ));
    }
    let mut out = Applied::default();
    for step in &preview.steps {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("operation cancelled"));
        }
        let rel = step.rel();
        let done = match step {
            Step::MakeFolder { .. } => make_folder(&dst.join(rel)).map(|()| out.folders += 1),
            Step::Copy { .. } | Step::Update { .. } => {
                let update = matches!(step, Step::Update { .. });
                put_file(&src.join(rel), &dst.join(rel), update).map(|n| {
                    out.bytes += n;
                    if update {
                        out.updated += 1;
                    } else {
                        out.copied += 1;
                    }
                })
            }
            _ => continue,
        };
        if let Err(e) = done {
            out.failed.push(Failure {
                rel: rel.to_owned(),
                error: format!("{e:#}"),
            });
        }
    }
    Ok(out)
}

fn make_folder(p: &Path) -> anyhow::Result<()> {
    match fs::create_dir(p) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(p)?.is_dir() {
                Ok(())
            } else {
                Err(anyhow!(
                    "something that is not a folder appeared since the preview"
                ))
            }
        }
        r => Ok(r?),
    }
}

/// Copies `src` over `dst` (which must still be a regular file when `update`, and must still
/// not exist otherwise) with the source's modification time. Returns the bytes written.
fn put_file(src: &Path, dst: &Path, update: bool) -> anyhow::Result<u64> {
    let sm = fs::symlink_metadata(src)?;
    if !sm.is_file() {
        return Err(anyhow!("the source is no longer a regular file"));
    }
    let mtime = sm.modified()?;
    let check_dst = || -> anyhow::Result<()> {
        match fs::symlink_metadata(dst) {
            Ok(m) if update && m.is_file() => Ok(()),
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
    let tmp = partial(dir, name)?;
    let written = (|| -> anyhow::Result<u64> {
        let n = fs::copy(src, &tmp)?;
        fs::File::options()
            .write(true)
            .open(&tmp)?
            .set_modified(mtime)?;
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

/// Creates an empty `.<name>.keel-sync-partial` in `dir` (a counter added when it is taken).
fn partial(dir: &Path, name: &std::ffi::OsStr) -> anyhow::Result<PathBuf> {
    for n in 0u32.. {
        let mut t = OsString::from(".");
        t.push(name);
        t.push(".keel-sync-partial");
        if n > 0 {
            t.push(n.to_string());
        }
        let p = dir.join(t);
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
                    bytes: 6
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
                bytes: 12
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
                bytes: 14,
                failed: vec![]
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
}
