//! `keel folder-sync preview <SRC> <DST> [--mirror]` (Backlog 8): what a one-way copy or
//! mirror between two local folders would do, through `keel_vfs::folder_sync`; nothing is
//! written. `keel folder-sync run <SRC> <DST>` runs the copy (new and changed files, never
//! a delete); with `--mirror` it also replaces newer DST files and moves what SRC lacks to
//! the Trash, never deleting for good. `--exclude PATTERN` (repeatable) leaves out
//! matching names on both sides. Names are shown with control characters escaped.

use crate::cli::FolderSyncCmd;
use crate::commands::{FAILED, OK, USAGE};
use crate::recover_cli::shown;
use humansize::{format_size, DECIMAL};
use keel_vfs::folder_sync::{self, Applied, Mode, Preview, Refused, Step};
use std::io::{self, Write};
use std::sync::atomic::AtomicBool;

pub fn run(cmd: FolderSyncCmd, json: bool) -> i32 {
    let no = AtomicBool::new(false);
    let (src, dst, mirror, exclude, apply) = match cmd {
        FolderSyncCmd::Preview {
            src,
            dst,
            mirror,
            exclude,
        } => (src, dst, mirror, exclude, false),
        FolderSyncCmd::Run {
            src,
            dst,
            mirror,
            exclude,
        } => (src, dst, mirror, exclude, true),
    };
    let mode = if mirror { Mode::Mirror } else { Mode::Copy };
    let done = folder_sync::preview_excluding(&src, &dst, mode, &exclude, &no).and_then(|p| {
        let applied = match (apply, mode) {
            (false, _) => None,
            (true, Mode::Copy) => Some(folder_sync::apply(&src, &dst, &p, &no)?),
            (true, Mode::Mirror) => Some(folder_sync::apply_with(&src, &dst, &p, &no, &|p| {
                keel_vfs::local::trash(&keel_vfs::VPath::local(p)).map(|_| ())
            })?),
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
        text(&mut out, &p)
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

/// One line per step, then the totals.
fn text(out: &mut impl Write, p: &Preview) -> io::Result<()> {
    let size = |b: u64| format_size(b, DECIMAL);
    let (mut copy, mut update, mut delete) = (0, 0, 0);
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
        };
        writeln!(out, "{line}")?;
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
    for step in &p.steps {
        if a.failed.iter().any(|f| f.rel == step.rel()) {
            continue;
        }
        let verb = match step {
            Step::Copy { .. } => "copied ",
            Step::Update { .. } => "updated",
            Step::MakeFolder { .. } => "mkdir  ",
            Step::Delete { .. } => "trashed",
            _ => continue,
        };
        writeln!(out, "{verb} {}", shown(&step.rel().to_string_lossy()))?;
    }
    if a.deleted > 0 {
        writeln!(out, "moved to Trash: {}", a.deleted)?;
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
        text(&mut out, &p).unwrap();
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
}
