//! `keel tag import-obsidian <VAULT> [--dry-run]` (Backlog 10, first slice): tags each note
//! of an Obsidian vault with the tags written in it (`#tag` and frontmatter `tags:`), one
//! `tags.add` per tag (in chunks), previewed and executed the way `keel tag add` is. Notes
//! that are not indexed are skipped and counted. `--dry-run` prints each tag with its note
//! count and needs no library.

use crate::commands::{confirm, connect, Fail, FAILED, OK, PARTIAL, USAGE};
use keel_api::config::HostConfig;
use keel_api::Backend;
use keel_core::obsidian;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// More notes than this and the import stops before tagging anything.
const MAX_NOTES: usize = 100_000;
/// Larger notes are skipped.
const MAX_NOTE_BYTES: u64 = 4 << 20;

/// Paths per `tags.add`, so one common tag stays far below the request size and wait limits.
const CHUNK: usize = 1000;

/// Tag (lowercase) -> (the first spelling seen, the absolute paths of its notes).
type Grouped = BTreeMap<String, (String, Vec<String>)>;

pub fn run(
    vault: &Path,
    dry_run: bool,
    cfg: &HostConfig,
    json: bool,
    out: &mut Box<dyn Write>,
) -> i32 {
    if !vault.is_dir() {
        eprintln!("keel: {} is not a folder", vault.display());
        return USAGE;
    }
    let grouped = match notes(vault).map(|n| group(&n)) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("keel: {e:#}");
            return FAILED;
        }
    };
    if dry_run {
        print_dry_run(&grouped, json, out);
        return OK;
    }
    let mut b = match connect(cfg, keel_api::client::REQUEST_WAIT) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("keel: {e:#}");
            return FAILED;
        }
    };
    import(&mut *b, &grouped, json, out)
}

/// Each tag in name order through `tags.add`; a failed tag is reported and the rest go on.
fn import(b: &mut dyn Backend, grouped: &Grouped, json: bool, out: &mut Box<dyn Write>) -> i32 {
    let mut failed = false;
    let mut done = Vec::new();
    for (tag, paths) in grouped.values() {
        let (mut records, mut skipped, mut error) = (0, 0, None);
        for params in requests(tag, paths) {
            let sent = params["paths"].as_array().map_or(0, Vec::len);
            match confirm(b, "tags.add", params, json, out) {
                Ok(result) => {
                    let n = result["records"].as_u64().unwrap_or(0) as usize;
                    records += n;
                    skipped += sent.saturating_sub(n);
                }
                Err(e) => {
                    error = Some(match e {
                        Fail::Api(e) => e.message,
                        _ => "failed".to_owned(),
                    });
                    break;
                }
            }
        }
        if skipped > 0 && !json {
            let _ = writeln!(out, "{tag}: {skipped} notes not indexed, skipped");
        }
        let mut row = json!({"tag": tag, "notes": paths.len(), "skipped": skipped});
        match error {
            Some(msg) => {
                failed = true;
                eprintln!("keel: {tag}: {msg}");
                row["error"] = json!(msg);
            }
            None => row["result"] = json!({ "records": records }),
        }
        done.push(row);
    }
    if json {
        print_json(&json!({ "tags": done }), out);
    }
    if failed {
        PARTIAL
    } else {
        OK
    }
}

/// One tag's `tags.add` params, at most `CHUNK` paths each; notes that are not indexed are
/// skipped by the API rather than failing the tag.
fn requests(tag: &str, paths: &[String]) -> Vec<Value> {
    paths
        .chunks(CHUNK)
        .map(|chunk| json!({"tag": tag, "paths": chunk, "skip_missing": true}))
        .collect()
}

fn print_dry_run(grouped: &Grouped, json: bool, out: &mut Box<dyn Write>) {
    if json {
        let tags: Vec<Value> = grouped
            .values()
            .map(|(tag, paths)| json!({"tag": tag, "notes": paths.len()}))
            .collect();
        print_json(&json!({ "tags": tags }), out);
        return;
    }
    for (tag, paths) in grouped.values() {
        let s = if paths.len() == 1 { "" } else { "s" };
        let _ = writeln!(out, "{tag}: {} note{s}", paths.len());
    }
}

fn print_json(v: &Value, out: &mut Box<dyn Write>) {
    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_default()
    );
}

/// The notes under `vault` (absolute), without following symlinks or entering hidden
/// folders (`.obsidian`, `.trash`, any name starting with `.`).
fn notes(vault: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut dirs = vec![std::path::absolute(vault)?];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("keel: skipped {}: {e}", dir.display());
                continue;
            }
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            // `DirEntry::file_type` does not follow symlinks: a link is neither.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && obsidian::is_note(&path) {
                found.push(path);
                anyhow::ensure!(
                    found.len() <= MAX_NOTES,
                    "{} has more than {MAX_NOTES} notes; import a smaller folder of it",
                    vault.display()
                );
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Note paths grouped by tag. shortcut: nested tags (`project/alpha`) stay one flat Keel tag
/// name, until Keel tag nesting is mapped to Obsidian's.
fn group(notes: &[PathBuf]) -> Grouped {
    let mut grouped = Grouped::new();
    for note in notes {
        let text = match std::fs::metadata(note) {
            Ok(m) if m.len() > MAX_NOTE_BYTES => {
                eprintln!("keel: skipped {}: larger than 4 MiB", note.display());
                continue;
            }
            Ok(_) => match std::fs::read(note) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => {
                    eprintln!("keel: skipped {}: {e}", note.display());
                    continue;
                }
            },
            Err(e) => {
                eprintln!("keel: skipped {}: {e}", note.display());
                continue;
            }
        };
        for tag in obsidian::note_tags(&text) {
            let (_, paths) = grouped
                .entry(tag.to_lowercase())
                .or_insert_with(|| (tag, Vec::new()));
            paths.push(note.display().to_string());
        }
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn vault() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for d in [".obsidian", ".hidden", "sub"] {
            std::fs::create_dir(p.join(d)).unwrap();
        }
        std::fs::write(p.join("a.md"), "---\ntags: [Work]\n---\n#project/alpha").unwrap();
        std::fs::write(p.join("sub/b.MD"), "#work and #idea").unwrap();
        std::fs::write(p.join("sub/c.txt"), "#notanote").unwrap();
        std::fs::write(p.join(".obsidian/x.md"), "#hidden").unwrap();
        std::fs::write(p.join(".hidden/y.md"), "#hidden").unwrap();
        std::fs::write(p.join(".dot.md"), "#hidden").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(p.join("sub"), p.join("linked")).unwrap();
        dir
    }

    #[test]
    fn walk_finds_notes_and_skips_hidden_and_obsidian_folders() {
        let dir = vault();
        let found = notes(dir.path()).unwrap();
        let root = std::path::absolute(dir.path()).unwrap();
        assert_eq!(found, [root.join("a.md"), root.join("sub/b.MD")]);
    }

    #[test]
    fn obsidian_import_sends_chunks_with_skip_missing() {
        let paths: Vec<String> = (0..2500).map(|i| format!("/v/{i}.md")).collect();
        let sent = requests("Work", &paths);
        let sizes: Vec<usize> = sent
            .iter()
            .map(|p| p["paths"].as_array().unwrap().len())
            .collect();
        assert_eq!(sizes, [1000, 1000, 500]);
        assert!(sent
            .iter()
            .all(|p| p["skip_missing"] == true && p["tag"] == "Work"));
        assert_eq!(sent[2]["paths"][0], "/v/2000.md");
    }

    #[test]
    fn dry_run_lists_tags_with_counts() {
        let dir = vault();
        let grouped = group(&notes(dir.path()).unwrap());
        let text = Arc::new(Mutex::new(Vec::new()));
        let mut out: Box<dyn Write> = Box::new(Buf(text.clone()));
        print_dry_run(&grouped, false, &mut out);
        let printed = String::from_utf8(text.lock().unwrap().clone()).unwrap();
        assert_eq!(
            printed,
            "idea: 1 note\nproject/alpha: 1 note\nWork: 2 notes\n"
        );

        text.lock().unwrap().clear();
        print_dry_run(&grouped, true, &mut out);
        let v: Value = serde_json::from_slice(&text.lock().unwrap()).unwrap();
        assert_eq!(v["tags"][2], json!({"tag": "Work", "notes": 2}));
    }
}
