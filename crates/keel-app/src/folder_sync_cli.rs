//! `keel folder-sync preview <SRC> <DST> [--mirror]` (Backlog 8): what a one-way copy or
//! mirror between two local folders would do, through `keel_vfs::folder_sync`; nothing is
//! written. `keel folder-sync run <SRC> <DST>` runs the copy (new and changed files, never
//! a delete). Names are shown with control characters escaped.

use crate::cli::FolderSyncCmd;
use crate::commands::{FAILED, OK, USAGE};
use crate::recover_cli::shown;
use humansize::{format_size, DECIMAL};
use keel_vfs::folder_sync::{self, Applied, Mode, Preview, Refused, Step};
use std::sync::atomic::AtomicBool;

pub fn run(cmd: FolderSyncCmd, json: bool) -> i32 {
    let no = AtomicBool::new(false);
    let (src, dst, mode, apply) = match cmd {
        FolderSyncCmd::Preview { src, dst, mirror } => {
            let mode = if mirror { Mode::Mirror } else { Mode::Copy };
            (src, dst, mode, false)
        }
        FolderSyncCmd::Run { src, dst } => (src, dst, Mode::Copy, true),
    };
    let done = folder_sync::preview(&src, &dst, mode, &no).and_then(|p| {
        let applied = match apply {
            true => Some(folder_sync::apply(&src, &dst, &p, &no)?),
            false => None,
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
    if json {
        let doc = match &applied {
            Some(a) => serde_json::to_string_pretty(a),
            None => serde_json::to_string_pretty(&p),
        };
        match doc {
            Ok(doc) => println!("{doc}"),
            Err(e) => {
                eprintln!("keel: {e}");
                return FAILED;
            }
        }
    } else if let Some(a) = &applied {
        print!("{}", written(&p, a));
    } else {
        print!("{}", text(&p));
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
fn text(p: &Preview) -> String {
    let size = |b: u64| format_size(b, DECIMAL);
    let (mut copy, mut update, mut delete) = (0, 0, 0);
    let mut out = String::new();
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
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!(
        "{copy} to copy, {update} to update ({} to write), {delete} to delete, {} the same\n",
        size(p.copy_bytes),
        p.same
    ));
    out
}

/// One line per folder made and file written, then the totals.
fn written(p: &Preview, a: &Applied) -> String {
    let mut out = String::new();
    for step in &p.steps {
        if a.failed.iter().any(|f| f.rel == step.rel()) {
            continue;
        }
        let verb = match step {
            Step::Copy { .. } => "copied ",
            Step::Update { .. } => "updated",
            Step::MakeFolder { .. } => "mkdir  ",
            _ => continue,
        };
        out.push_str(&format!(
            "{verb} {}\n",
            shown(&step.rel().to_string_lossy())
        ));
    }
    out.push_str(&format!(
        "{} copied, {} updated ({} written), {} failed\n",
        a.copied,
        a.updated,
        format_size(a.bytes, DECIMAL),
        a.failed.len()
    ));
    out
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
        assert_eq!(
            text(&p),
            "copy        a.txt (3 B)\ndelete      old (folder)\nskip        l: link\n\
             1 to copy, 0 to update (3 B to write), 1 to delete, 2 the same\n"
        );
    }
}
