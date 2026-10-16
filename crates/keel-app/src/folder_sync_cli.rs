//! `keel folder-sync preview <SRC> <DST> [--mirror]` (Backlog 8): what a one-way copy or
//! mirror between two local folders would do, through `keel_vfs::folder_sync`; nothing is
//! written. `keel folder-sync run <SRC> <DST>` runs the copy (new and changed files, never
//! a delete); with `--mirror` it also replaces newer DST files and moves what SRC lacks to
//! the Trash, never deleting for good. `--two-way` previews or runs a two-way sync (newer
//! side wins, a change on both sides is skipped, nothing deleted). `--archive` previews or
//! runs a copy and then moves each SRC file whose DST copy matches to the Trash (folders
//! stay). `--exclude PATTERN` (repeatable) leaves out matching names on both sides.
//! `--checksum` also reads files whose size and time match and updates those whose bytes
//! differ. Names are shown with control characters escaped.

use crate::cli::FolderSyncCmd;
use crate::commands::{FAILED, OK, USAGE};
use crate::recover_cli::shown;
use humansize::{format_size, DECIMAL};
use keel_vfs::folder_sync::{self, Applied, Mode, Preview, Refused, Step};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub fn run(cmd: FolderSyncCmd, json: bool) -> i32 {
    let no = AtomicBool::new(false);
    let (src, dst, mode, exclude, checksum, apply) = match cmd {
        FolderSyncCmd::Preview {
            src,
            dst,
            mirror,
            two_way,
            archive,
            exclude,
            checksum,
        } => (
            src,
            dst,
            mode(mirror, two_way, archive),
            exclude,
            checksum,
            false,
        ),
        FolderSyncCmd::Run {
            src,
            dst,
            mirror,
            two_way,
            archive,
            exclude,
            checksum,
        } => (
            src,
            dst,
            mode(mirror, two_way, archive),
            exclude,
            checksum,
            true,
        ),
    };
    let done =
        folder_sync::preview_checked(&src, &dst, mode, &exclude, checksum, &no).and_then(|p| {
            let applied = match (apply, mode) {
                (false, _) => None,
                (true, Mode::Copy) => Some(folder_sync::apply(&src, &dst, &p, &no)?),
                (true, Mode::Mirror) => Some(folder_sync::apply_with(&src, &dst, &p, &no, &|p| {
                    keel_vfs::local::trash_local(p).map(|_| ())
                })?),
                (true, Mode::TwoWay) => Some(folder_sync::apply_two_way(&src, &dst, &p, &no)?),
                (true, Mode::Archive) => {
                    Some(folder_sync::apply_archive(&src, &dst, &p, &no, &|p| {
                        keel_vfs::local::trash_local(p).map(|_| ())
                    })?)
                }
            };
            Ok((p, applied))
        });
    let (p, applied) = match done {
        Ok(d) => d,
        Err(e) => {
            eprintln!("keel: {}", shown(&format!("{e:#}")));
            return if e.downcast_ref::<Refused>().is_some() {
                USAGE
            } else {
                FAILED
            };
        }
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    let wrote = if json {
        match &applied {
            Some(a) => serde_json::to_writer_pretty(&mut out, a),
            None => serde_json::to_writer_pretty(&mut out, &p),
        }
        .map_err(io::Error::from)
        .and_then(|()| writeln!(out))
    } else if let Some(a) = &applied {
        written(&mut out, &p, a)
    } else {
        text(&mut out, &p, mode)
    };
    match wrote.and_then(|()| out.flush()) {
        // The reader closed the pipe early (`| head`): stop printing, end as usual.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
        Err(e) => {
            eprintln!("keel: {e}");
            return FAILED;
        }
        Ok(()) => {}
    }
    match applied {
        Some(a) if !a.failed.is_empty() => {
            for f in &a.failed {
                let rel = f.rel.to_string_lossy();
                eprintln!("keel: {}: {}", shown(&rel), shown(&f.error));
            }
            FAILED
        }
        _ => OK,
    }
}

fn mode(mirror: bool, two_way: bool, archive: bool) -> Mode {
    match (mirror, two_way, archive) {
        (true, _, _) => Mode::Mirror,
        (_, true, _) => Mode::TwoWay,
        (_, _, true) => Mode::Archive,
        _ => Mode::Copy,
    }
}

/// One line per step, then the totals.
fn text(out: &mut impl Write, p: &Preview, mode: Mode) -> io::Result<()> {
    let size = |b: u64| format_size(b, DECIMAL);
    let (mut copy, mut update, mut delete) = (0, 0, 0);
    let (mut copy_back, mut update_back, mut archive) = (0, 0, 0);
    for step in &p.steps {
        let rel = step.rel().to_string_lossy();
        let rel = shown(&rel);
        let line = match step {
            Step::Copy { bytes, .. } => {
                copy += 1;
                format!("copy        {rel} ({})", size(*bytes))
            }
            Step::Update { bytes, .. } => {
                update += 1;
                format!("update      {rel} ({})", size(*bytes))
            }
            Step::MakeFolder { .. } => format!("mkdir       {rel}"),
            Step::Delete { folder, .. } => {
                delete += 1;
                format!(
                    "delete      {rel}{}",
                    if *folder { " (folder)" } else { "" }
                )
            }
            Step::KeepNewer { .. } => format!("keep newer  {rel}"),
            Step::Skip { why, .. } => format!("skip        {rel}: {}", shown(why)),
            Step::CopyBack { bytes, .. } => {
                copy_back += 1;
                format!("copy back   {rel} ({})", size(*bytes))
            }
            Step::UpdateBack { bytes, .. } => {
                update_back += 1;
                format!("update back {rel} ({})", size(*bytes))
            }
            Step::MakeFolderBack { .. } => format!("mkdir back  {rel}"),
            Step::Archive { .. } => {
                archive += 1;
                format!("to Trash    {rel}")
            }
        };
        writeln!(out, "{line}")?;
    }
    if mode == Mode::TwoWay {
        return writeln!(
            out,
            "{copy} to copy, {update} to update, {copy_back} to copy back, \
             {update_back} to update back ({} to write), {} the same",
            size(p.copy_bytes),
            p.same
        );
    }
    if mode == Mode::Archive {
        return writeln!(
            out,
            "{copy} to copy, {update} to update ({} to write), {} the same, \
             {archive} source files to the Trash",
            size(p.copy_bytes),
            p.same
        );
    }
    writeln!(
        out,
        "{copy} to copy, {update} to update ({} to write), {delete} to delete, {} the same",
        size(p.copy_bytes),
        p.same
    )
}

/// One line per folder made, file written and entry moved to the Trash, then the totals.
fn written(out: &mut impl Write, p: &Preview, a: &Applied) -> io::Result<()> {
    fn rels(f: &[folder_sync::Failure]) -> BTreeSet<&Path> {
        f.iter().map(|f| f.rel.as_path()).collect()
    }
    let from = a.archive_failures_from.unwrap_or(a.failed.len());
    let (copy_failed, failed) = (rels(&a.failed[..from]), rels(&a.failed));
    for step in &p.steps {
        let rel = step.rel();
        // An archive step under a failed copy was never tried; one that failed itself stays.
        let skip = match step {
            Step::Archive { .. } => {
                failed.contains(rel) || rel.ancestors().any(|r| copy_failed.contains(r))
            }
            _ => copy_failed.contains(rel),
        };
        if skip {
            continue;
        }
        let verb = match step {
            Step::Copy { .. } => "copied ",
            Step::Update { .. } => "updated",
            Step::MakeFolder { .. } => "mkdir  ",
            Step::Delete { .. } => "trashed",
            Step::CopyBack { .. } => "copied back",
            Step::UpdateBack { .. } => "updated back",
            Step::MakeFolderBack { .. } => "mkdir back",
            Step::Archive { .. } => "to Trash",
            _ => continue,
        };
        writeln!(out, "{verb} {}", shown(&step.rel().to_string_lossy()))?;
    }
    if a.deleted > 0 {
        writeln!(out, "moved to Trash: {}", a.deleted)?;
    }
    if a.archived > 0 {
        writeln!(out, "moved {} source files to the Trash", a.archived)?;
    }
    writeln!(
        out,
        "{} copied, {} updated ({} written), {} failed",
        a.copied,
        a.updated,
        format_size(a.bytes, DECIMAL),
        a.failed.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_lists_each_step_and_the_totals() {
        let p = Preview {
            steps: vec![
                Step::Copy {
                    rel: "a.txt".into(),
                    bytes: 3,
                },
                Step::Delete {
                    rel: "old".into(),
                    folder: true,
                },
                Step::Skip {
                    rel: "l".into(),
                    why: "link".into(),
                },
            ],
            copy_bytes: 3,
            same: 2,
        };
        let mut out = Vec::new();
        text(&mut out, &p, Mode::Mirror).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "copy        a.txt (3 B)\ndelete      old (folder)\nskip        l: link\n\
             1 to copy, 0 to update (3 B to write), 1 to delete, 2 the same\n"
        );
    }

    #[test]
    fn a_mirror_run_reports_what_went_to_the_trash() {
        let p = Preview {
            steps: vec![Step::Delete {
                rel: "old".into(),
                folder: true,
            }],
            ..Default::default()
        };
        let a = Applied {
            deleted: 1,
            ..Default::default()
        };
        let mut out = Vec::new();
        written(&mut out, &p, &a).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "trashed old\nmoved to Trash: 1\n0 copied, 0 updated (0 B written), 0 failed\n"
        );
    }

    #[test]
    fn an_archive_preview_and_run_list_the_source_files_for_the_trash() {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("s"), t.path().join("d"));
        std::fs::create_dir_all(s.join("x")).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(s.join("a.txt"), "aa").unwrap();
        std::fs::write(s.join("x/b\nc.txt"), "bbb").unwrap();
        let p = folder_sync::preview(&s, &d, Mode::Archive, &AtomicBool::new(false)).unwrap();
        let mut out = Vec::new();
        text(&mut out, &p, Mode::Archive).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "copy        a.txt (2 B)\nmkdir       x\ncopy        x/b\\u{a}c.txt (3 B)\n\
             to Trash    a.txt\nto Trash    x/b\\u{a}c.txt\n\
             2 to copy, 0 to update (5 B to write), 0 the same, 2 source files to the Trash\n"
        );
        let a = Applied {
            copied: 2,
            folders: 1,
            bytes: 5,
            archived: 2,
            ..Default::default()
        };
        let mut out = Vec::new();
        written(&mut out, &p, &a).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "copied  a.txt\nmkdir   x\ncopied  x/b\\u{a}c.txt\nto Trash a.txt\nto Trash x/b\\u{a}c.txt\n\
             moved 2 source files to the Trash\n2 copied, 0 updated (5 B written), 0 failed\n"
        );
    }

    #[test]
    fn archive_report_keeps_the_copied_line_when_only_the_trash_move_failed() {
        let p = Preview {
            steps: vec![
                Step::Copy {
                    rel: "a".into(),
                    bytes: 1,
                },
                Step::Archive {
                    rel: "a".into(),
                    bytes: 1,
                    src_modified: std::time::SystemTime::UNIX_EPOCH,
                },
            ],
            ..Default::default()
        };
        let a = Applied {
            copied: 1,
            bytes: 1,
            failed: vec![folder_sync::Failure {
                rel: "a".into(),
                error: "the destination copy does not match".into(),
            }],
            archive_failures_from: Some(0),
            ..Default::default()
        };
        let mut out = Vec::new();
        written(&mut out, &p, &a).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("copied  a\n"), "{out}");
        assert!(!out.contains("to Trash a"), "{out}");
    }

    #[test]
    fn a_two_way_preview_lists_both_directions() {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("s"), t.path().join("d"));
        std::fs::create_dir_all(s.join("x")).unwrap();
        std::fs::create_dir_all(d.join("only")).unwrap();
        std::fs::write(s.join("a.txt"), "aa").unwrap();
        std::fs::write(d.join("only/b.txt"), "bbb").unwrap();
        let p = folder_sync::preview(&s, &d, Mode::TwoWay, &AtomicBool::new(false)).unwrap();
        let mut out = Vec::new();
        text(&mut out, &p, Mode::TwoWay).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "copy        a.txt (2 B)\nmkdir back  only\ncopy back   only/b.txt (3 B)\n\
             mkdir       x\n\
             1 to copy, 0 to update, 1 to copy back, 0 to update back (5 B to write), 0 the same\n"
        );
    }

    #[test]
    fn a_two_way_run_syncs_both_folders() {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("s"), t.path().join("d"));
        std::fs::create_dir_all(s.join("x")).unwrap();
        std::fs::create_dir_all(d.join("only")).unwrap();
        std::fs::write(s.join("a.txt"), "aa").unwrap();
        std::fs::write(d.join("only/b.txt"), "bbb").unwrap();
        let no = AtomicBool::new(false);
        let p = folder_sync::preview(&s, &d, Mode::TwoWay, &no).unwrap();
        let a = folder_sync::apply_two_way(&s, &d, &p, &no).unwrap();
        let mut out = Vec::new();
        written(&mut out, &p, &a).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "copied  a.txt\nmkdir back only\ncopied back only/b.txt\nmkdir   x\n\
             2 copied, 0 updated (5 B written), 0 failed\n"
        );
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "aa");
        assert_eq!(
            std::fs::read_to_string(s.join("only/b.txt")).unwrap(),
            "bbb"
        );
        assert!(d.join("x").is_dir());
    }

    #[test]
    fn cli_checksum_flag_lists_the_update() {
        let t = tempfile::tempdir().unwrap();
        let (s, d) = (t.path().join("s"), t.path().join("d"));
        std::fs::create_dir_all(&s).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
        for (dir, body) in [(&s, "aaaa"), (&d, "bbbb")] {
            std::fs::write(dir.join("a.txt"), body).unwrap();
            let f = std::fs::File::options().write(true).open(dir.join("a.txt"));
            f.unwrap().set_modified(when).unwrap();
        }
        let no = AtomicBool::new(false);
        let p = folder_sync::preview_checked(&s, &d, Mode::Copy, &[], true, &no).unwrap();
        let mut out = Vec::new();
        text(&mut out, &p, Mode::Copy).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "update      a.txt (4 B)\n0 to copy, 1 to update (4 B to write), 0 to delete, 0 the same\n"
        );
    }
}
