//! `keel folder-sync preview <SRC> <DST> [--mirror]` (Backlog 8, first slice): what a
//! one-way copy or mirror between two local folders would do, through
//! `keel_vfs::folder_sync`. Nothing is written. Names are shown with control characters
//! escaped.

use crate::cli::FolderSyncCmd;
use crate::commands::{FAILED, OK, USAGE};
use crate::recover_cli::shown;
use humansize::{format_size, DECIMAL};
use keel_vfs::folder_sync::{self, Mode, Preview, Refused, Step};
use std::sync::atomic::AtomicBool;

pub fn run(cmd: FolderSyncCmd, json: bool) -> i32 {
    let FolderSyncCmd::Preview { src, dst, mirror } = cmd;
    let mode = if mirror { Mode::Mirror } else { Mode::Copy };
    match folder_sync::preview(&src, &dst, mode, &AtomicBool::new(false)) {
        Ok(p) if json => match serde_json::to_string_pretty(&p) {
            Ok(doc) => {
                println!("{doc}");
                OK
            }
            Err(e) => {
                eprintln!("keel: {e}");
                FAILED
            }
        },
        Ok(p) => {
            print!("{}", text(&p));
            OK
        }
        Err(e) => {
            eprintln!("keel: {}", shown(&format!("{e:#}")));
            if e.downcast_ref::<Refused>().is_some() {
                USAGE
            } else {
                FAILED
            }
        }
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
