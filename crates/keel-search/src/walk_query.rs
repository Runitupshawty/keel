//! The folder walk with Everything's language: [`crate::try_walk`] evaluates a query
//! that needs it (functions, `|`, `!`, `< >`) with keel-query against each walked entry.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use crate::walkindex::{meta_of, query_options, time_of, Meta, NO_TIME};
use crate::{Hit, Query};

/// Past this many matching entries a set function that needs them all (`dupe:`, `unique:`,
/// `distinct:`) gives up; a plain `count:` stops before.
#[cfg(not(test))]
const MAX_SET_ROWS: usize = 250_000;
#[cfg(test)]
const MAX_SET_ROWS: usize = 20;

/// Spotlight and locate read at most this many candidate paths for one lead word.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_CANDIDATES: usize = 200_000;

/// A walked or listed entry as keel-query sees it; the path string and the metadata are
/// read only when the evaluator asks for them.
struct FsRow {
    path: PathBuf,
    name: String,
    path_str: OnceCell<String>,
    meta: OnceCell<Option<Meta>>,
}

impl FsRow {
    fn new(path: PathBuf) -> Self {
        Self {
            name: (path.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
            path_str: OnceCell::new(),
            meta: OnceCell::new(),
        }
    }

    fn meta(&self) -> Option<Meta> {
        *self.meta.get_or_init(|| {
            // Not following links, like ignore's `DirEntry::metadata`; `meta_of` follows.
            let md = std::fs::symlink_metadata(&self.path).ok()?;
            Some(meta_of(&md, &self.path))
        })
    }

    fn hit(&self) -> Option<Hit> {
        let m = self.meta()?;
        Some(Hit {
            path: keel_vfs::VPath::local(&self.path),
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
        self.path_str
            .get_or_init(|| self.path.to_string_lossy().into_owned())
    }
    fn os_path(&self) -> Option<&Path> {
        Some(&self.path)
    }
    fn is_dir(&self) -> bool {
        // A link counts as what it points at.
        self.meta().is_some_and(|m| m.is_dir)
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

fn parse(query: &Query) -> anyhow::Result<keel_query::Query> {
    keel_query::parse(&query.text, &query_options(query)).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Walks `root` (skipping hidden and git-ignored entries, like [`crate::walk`]) and keeps
/// the entries `query` matches with keel-query, in walk order, up to `query.max`.
pub(crate) fn walk_query(root: &Path, query: &Query) -> anyhow::Result<Vec<Hit>> {
    let parsed = parse(query)?;
    let rows = (ignore::WalkBuilder::new(root).build().flatten())
        .filter(|e| e.depth() > 0)
        .map(|e| FsRow::new(e.into_path()));
    eval_rows(rows, &parsed, query)
}

/// Keeps the `paths` that `query` matches with keel-query, in the order given, up to
/// `query.max`; a path that cannot be read (a stale index entry) is skipped.
pub(crate) fn eval_paths(
    paths: impl Iterator<Item = PathBuf>,
    query: &Query,
) -> anyhow::Result<Vec<Hit>> {
    let parsed = parse(query)?;
    let rows = paths.map(FsRow::new).filter(|r| r.meta().is_some());
    eval_rows(rows, &parsed, query)
}

fn eval_rows(
    rows: impl Iterator<Item = FsRow>,
    parsed: &keel_query::Query,
    query: &Query,
) -> anyhow::Result<Vec<Hit>> {
    use keel_query::Props as _;
    let max = query.max as usize;
    if max == 0 {
        return Ok(Vec::new());
    }
    let rows = rows.filter(|r| !query.folders_only || r.is_dir());
    if let Some(mut pass) = parsed.set_pass() {
        let mut all = Vec::new();
        for r in rows.filter(|r| parsed.matches(r)) {
            // A plain `count:` pass says stop before this; a grouped one needs every entry.
            anyhow::ensure!(
                all.len() < MAX_SET_ROWS,
                "this search needs the whole folder at once; index the folder to use it"
            );
            all.push(r);
            let i = all.len() - 1;
            if !pass.push(i as u64, &all[i], None)? {
                break;
            }
        }
        return Ok((pass.finish().into_iter())
            .filter_map(|i| all[i as usize].hit())
            .take(max)
            .collect());
    }
    Ok(rows
        .filter(|r| parsed.matches(r))
        .filter_map(|r| r.hit())
        .take(max)
        .collect())
}

/// The longest wildcard-free run (two characters or more) of a plain name word every match
/// must contain: only terms ANDed at the top level count, never ones under `|` or `!`.
pub(crate) fn lead_word(parsed: &keel_query::Query) -> Option<String> {
    fn runs(e: &keel_query::Expr, out: &mut Vec<String>) {
        match e {
            keel_query::Expr::And(v) => v.iter().for_each(|e| runs(e, out)),
            keel_query::Expr::Term(t)
                if t.function.is_none()
                    && t.modifiers.is_empty()
                    && t.items.len() == 1
                    && t.items[0].op.is_none()
                    && !t.items[0].text.contains(['/', '\\']) =>
            {
                let text = &t.items[0].text;
                if let Some(run) =
                    (text.split(['*', '?', '[', ']', '\\'])).max_by_key(|r| r.chars().count())
                {
                    out.push(run.to_string());
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    runs(&parsed.ast().expr, &mut out);
    (out.into_iter())
        .filter(|r| r.chars().count() >= 2)
        .max_by_key(|r| r.chars().count())
}

/// Spotlight's and locate's search for a query in Everything's language: a walk of the
/// folder in scope (a typed `in:` or the pane's), else the backend's paths for a lead word
/// (from `command`) evaluated with keel-query.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn query_candidates(
    backend: &str,
    query: &Query,
    command: impl FnOnce(&str) -> std::process::Command,
) -> anyhow::Result<Vec<Hit>> {
    let (within, text) = crate::scope(query);
    let query = Query {
        text,
        ..query.clone()
    };
    if let Some(dir) = within {
        return crate::try_walk(&dir, &query);
    }
    // shortcut: mdfind -name and locate match the word as typed, so with Match Diacritics
    // off a lead word `cafe` misses `café`; upgrade by asking both spellings.
    let word = lead_word(&parse(&query)?).ok_or_else(|| {
        anyhow::anyhow!("{backend} needs a plain name word or a folder (in:) for this search")
    })?;
    let paths = crate::command_paths(command(&word), MAX_CANDIDATES)?;
    anyhow::ensure!(
        paths.len() <= MAX_CANDIDATES,
        "too many files match `{word}`; add a longer word or a folder"
    );
    eval_paths(paths.into_iter(), &query)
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
    fn content_query_on_a_walk_still_finds_text() {
        let root = tree("content");
        std::fs::write(root.join("sub").join("n.txt"), b"a needle here").unwrap();
        assert_eq!(names(&root, "content:needle", false), ["n.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn content_reads_a_non_utf8_name_through_its_real_path() {
        use std::os::unix::ffi::OsStrExt;
        let root = tree("nonutf8");
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        std::fs::write(root.join(name), b"a needle here").unwrap();
        assert_eq!(names(&root, "content:needle", false), ["caf\u{FFFD}.txt"]);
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
    fn a_plain_count_stops_before_the_set_cap() {
        let root = tree("count");
        for i in 0..30 {
            std::fs::write(root.join(format!("f{i:02}.txt")), b"x").unwrap();
        }
        assert_eq!(names(&root, "count:3", false).len(), 3);
        assert_eq!(names(&root, "*.txt count:3", false).len(), 3);
        let q = Query {
            text: "dupe:size".into(),
            ..Query::default()
        };
        let err = try_walk(&root, &q).unwrap_err().to_string();
        assert!(err.contains("whole folder"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_root_is_an_error() {
        let root = tree("missing");
        std::fs::remove_dir_all(&root).unwrap();
        for text in ["a", "ext:txt"] {
            let q = Query {
                text: text.into(),
                ..Query::default()
            };
            let err = try_walk(&root, &q).unwrap_err().to_string();
            assert!(err.contains("cannot read"), "{text}: {err}");
            assert!(walk(&root, &q).is_empty(), "{text}");
        }
    }

    #[test]
    fn lead_word_splits_on_glob_brackets() {
        // locate reads `[`, `]` and `\` as glob characters, so they cannot be in the word.
        let parsed = super::parse(&Query {
            text: "report[1] ext:pdf".into(),
            ..Query::default()
        })
        .unwrap();
        assert_eq!(super::lead_word(&parsed).as_deref(), Some("report"));
    }

    #[test]
    fn lead_word_takes_a_required_plain_word() {
        let lead = |text: &str| {
            let parsed = super::parse(&Query {
                text: text.into(),
                ..Query::default()
            })
            .unwrap();
            super::lead_word(&parsed)
        };
        assert_eq!(lead("report ext:pdf").as_deref(), Some("report"));
        assert_eq!(lead("*.pdf size:>1mb").as_deref(), Some(".pdf"));
        for text in [
            "a|b ext:pdf",
            "!draft ext:pdf",
            "<foo bar>|baz ext:x",
            "dir/file ext:x",
            "ext:pdf",
        ] {
            assert_eq!(lead(text), None, "{text}");
        }
    }

    #[test]
    fn eval_paths_matches_functions_over_given_paths() {
        let root = tree("eval");
        let paths = ["a.txt", "b.txt", "c.pdf", "gone.txt"].map(|n| root.join(n));
        let q = Query {
            text: "ext:txt size:>1kb".into(),
            ..Query::default()
        };
        let hits = super::eval_paths(paths.into_iter(), &q).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.display().ends_with("b.txt"));
    }

    #[test]
    fn walk_keeps_folders_only_with_functions() {
        let root = tree("folders");
        assert_eq!(names(&root, "!zzz", true), ["sub"]);
        assert!(names(&root, "ext:txt", true).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
