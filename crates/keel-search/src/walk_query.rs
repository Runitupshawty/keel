//! The folder walk with Everything's language: [`crate::try_walk`] evaluates a query
//! that needs it (functions, `|`, `!`, `< >`) with keel-query against each walked entry.

use std::cell::OnceCell;
use std::path::Path;

use crate::walkindex::{meta_of, query_options, time_of, Meta, NO_TIME};
use crate::{Hit, Query};

/// Past this many matching entries a set function (`dupe:`, `count:`, ...) gives up.
const MAX_SET_ROWS: usize = 250_000;

/// A walked entry as keel-query sees it; the path and the metadata are read only when
/// the evaluator asks for them.
struct FsRow {
    entry: ignore::DirEntry,
    name: String,
    path: OnceCell<String>,
    meta: OnceCell<Option<Meta>>,
}

impl FsRow {
    fn new(entry: ignore::DirEntry) -> Self {
        Self {
            name: entry.file_name().to_string_lossy().into_owned(),
            entry,
            path: OnceCell::new(),
            meta: OnceCell::new(),
        }
    }

    fn meta(&self) -> Option<Meta> {
        *self.meta.get_or_init(|| {
            let md = self.entry.metadata().ok()?;
            Some(meta_of(&md, self.entry.path()))
        })
    }

    fn hit(&self) -> Option<Hit> {
        let m = self.meta()?;
        Some(Hit {
            path: keel_vfs::VPath::local(self.entry.path()),
            is_dir: m.is_dir,
            size: m.size,
            modified: time_of(m.mtime),
            snippet: None,
        })
    }
}

impl keel_query::Props for FsRow {
    fn name(&self) -> &str {
        &self.name
    }
    fn path(&self) -> &str {
        self.path
            .get_or_init(|| self.entry.path().to_string_lossy().into_owned())
    }
    fn is_dir(&self) -> bool {
        match self.entry.file_type() {
            // A link counts as what it points at.
            Some(t) if !t.is_symlink() => t.is_dir(),
            _ => self.meta().is_some_and(|m| m.is_dir),
        }
    }
    fn size(&self) -> Option<u64> {
        self.meta().filter(|m| !m.is_dir).map(|m| m.size)
    }
    fn allocated(&self) -> Option<u64> {
        None
    }
    fn date(&self, which: keel_query::DateProp) -> Option<keel_query::Timestamp> {
        let m = self.meta()?;
        let t = match which {
            keel_query::DateProp::Modified => m.mtime,
            keel_query::DateProp::Created => m.created,
            _ => NO_TIME,
        };
        (t != NO_TIME).then_some(t)
    }
    fn attributes(&self) -> Option<u32> {
        let m = self.meta()?;
        // Windows reports its own bits; elsewhere a file counts as archive, like file lists.
        #[cfg(not(windows))]
        let file = if m.is_dir {
            0
        } else {
            keel_query::attr::ARCHIVE
        };
        #[cfg(windows)]
        let file = 0;
        Some(m.attrs | file)
    }
}

/// Walks `root` (skipping hidden and git-ignored entries, like [`crate::walk`]) and keeps
/// the entries `query` matches with keel-query, in walk order, up to `query.max`.
pub(crate) fn walk_query(root: &Path, query: &Query) -> anyhow::Result<Vec<Hit>> {
    use keel_query::Props as _;
    let parsed = keel_query::parse(&query.text, &query_options(query))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let max = query.max as usize;
    if max == 0 {
        return Ok(Vec::new());
    }
    let rows = (ignore::WalkBuilder::new(root).build().flatten())
        .filter(|e| e.depth() > 0)
        .map(FsRow::new)
        .filter(|r| !query.folders_only || r.is_dir());
    if parsed.has_set_functions() {
        let mut all = Vec::new();
        for r in rows.filter(|r| parsed.matches(r)) {
            anyhow::ensure!(
                all.len() < MAX_SET_ROWS,
                "this search needs the whole folder at once; index the folder to use it"
            );
            all.push(r);
        }
        return Ok((parsed.select(&all, None)?.into_iter())
            .filter_map(|i| all[i].hit())
            .take(max)
            .collect());
    }
    Ok(rows
        .filter(|r| parsed.matches(r))
        .filter_map(|r| r.hit())
        .take(max)
        .collect())
}

#[cfg(test)]
mod tests {
    use crate::{try_walk, walk, Query};
    use std::path::{Path, PathBuf};

    fn tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("keel-walkq-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"x").unwrap();
        std::fs::write(root.join("b.txt"), vec![0u8; 5000]).unwrap();
        std::fs::write(root.join("c.pdf"), b"x").unwrap();
        root
    }

    fn names(root: &Path, text: &str, folders_only: bool) -> Vec<String> {
        let q = Query {
            text: text.into(),
            folders_only,
            ..Query::default()
        };
        let mut n: Vec<String> = (try_walk(root, &q).unwrap().into_iter())
            .map(|h| {
                h.path
                    .display()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        n.sort();
        n
    }

    #[test]
    fn walk_reads_size_and_extension_functions() {
        let root = tree("size");
        assert_eq!(names(&root, "ext:txt size:>1kb", false), ["b.txt"]);
        assert_eq!(names(&root, "ext:pdf", false), ["c.pdf"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_reads_or_and_not() {
        let root = tree("ornot");
        assert_eq!(names(&root, "a | c", false), ["a.txt", "c.pdf"]);
        assert_eq!(names(&root, "!a ext:txt", false), ["b.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_reads_date_modified() {
        let root = tree("date");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000); // 2001
        let f = std::fs::File::options()
            .write(true)
            .open(root.join("a.txt"))
            .unwrap();
        f.set_modified(old).unwrap();
        drop(f);
        assert_eq!(names(&root, "dm:<2002", false), ["a.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_reports_a_bad_query() {
        let root = tree("bad");
        for text in ["size:>>", "<a b"] {
            let q = Query {
                text: text.into(),
                ..Query::default()
            };
            assert!(try_walk(&root, &q).is_err(), "{text}");
            assert!(walk(&root, &q).is_empty(), "{text}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_keeps_folders_only_with_functions() {
        let root = tree("folders");
        assert_eq!(names(&root, "!zzz", true), ["sub"]);
        assert!(names(&root, "ext:txt", true).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
