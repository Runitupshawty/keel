//! Library search in Everything's language: queries the library parser cannot read
//! (`a|b`, `!x`, `<a b>`, functions such as `dupe:` or `startwith:`) are evaluated with
//! keel-query over each source's records. `in:` and `source:` still name a library source.

use crate::chips::tokens;
use crate::library::Source;
use crate::search::{KindFilter, LibraryQuery};
use crate::Library;
use anyhow::Result;
use keel_vfs::VPath;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Keys [`LibraryQuery::parse`] reads; any other `key:` is Everything's.
const LIBRARY_KEYS: &[&str] = &[
    "ext",
    "size",
    "dm",
    "datemodified",
    "modified",
    "camera",
    "taken",
    "w",
    "width",
    "h",
    "height",
    "duration",
    "length",
    "has",
    "kind",
    "type",
    "file",
    "folder",
    "tag",
    "content",
    "-content",
    "name",
    "contents",
    "in",
    "source",
];

/// A token with its double-quoted parts taken out.
fn unquoted(tok: &str) -> String {
    let mut quoted = false;
    tok.chars()
        .filter(|&c| {
            if c == '"' {
                quoted = !quoted;
            }
            !quoted && c != '"'
        })
        .collect()
}

/// Whether `text` uses Everything syntax the library parser does not read: a term outside
/// quotes with `|`, one starting with `!` or `<`, or an unknown `key:` (not a drive letter).
pub(crate) fn library_needs_query(text: &str) -> bool {
    tokens(text).iter().any(|tok| {
        let t = unquoted(tok);
        if t.contains('|') || t.starts_with('!') || t.starts_with('<') {
            return true;
        }
        let Some((key, _)) = t.split_once(':') else {
            return false;
        };
        key.len() > 1
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !LIBRARY_KEYS.contains(&key.to_ascii_lowercase().as_str())
    })
}

/// `in:x` / `source:x`: a library source, not Everything's `in:`.
fn is_source_term(tok: &str) -> bool {
    tok.split_once(':').is_some_and(|(k, v)| {
        matches!(k.to_ascii_lowercase().as_str(), "in" | "source") && !v.is_empty()
    })
}

/// A library record as keel-query sees it.
struct Row {
    vpath: VPath,
    path: String,
    name: String,
    is_dir: bool,
    size: u64,
    /// Unix nanoseconds, as the store keeps them.
    mtime: Option<i64>,
    ctime: Option<i64>,
}

impl keel_query::Props for Row {
    fn name(&self) -> &str {
        &self.name
    }
    fn path(&self) -> &str {
        &self.path
    }
    fn is_dir(&self) -> bool {
        self.is_dir
    }
    fn size(&self) -> Option<u64> {
        (!self.is_dir).then_some(self.size)
    }
    fn allocated(&self) -> Option<u64> {
        None
    }
    fn date(&self, which: keel_query::DateProp) -> Option<keel_query::Timestamp> {
        // The store's ctime is the change time (inode change / ChangeTime), not creation.
        let ns = match which {
            keel_query::DateProp::Modified => self.mtime,
            keel_query::DateProp::Changed => self.ctime,
            _ => None,
        };
        ns.map(|n| n.div_euclid(1_000_000))
    }
    fn attributes(&self) -> Option<u32> {
        None
    }
}

fn rows_of(src: &Source, lq: &LibraryQuery) -> Result<Vec<Row>> {
    let Some((filters, args)) = lq.filters_in(src) else {
        return Ok(Vec::new());
    };
    let c = src.store.get()?;
    let mut stmt = c.prepare_cached(&format!(
        "SELECT r.path, r.name, r.kind, r.size, r.mtime, r.ctime FROM record r WHERE 1{filters}"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
        let vpath = src.absolute(&r.get::<_, String>(0)?);
        Ok(Row {
            path: vpath.display(),
            vpath,
            name: r.get(1)?,
            is_dir: r.get::<_, i64>(2)? == crate::fsid::DIR,
            size: r.get::<_, Option<i64>>(3)?.unwrap_or(0) as u64,
            mtime: r.get(4)?,
            ctime: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn time_of(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        UNIX_EPOCH + d
    } else {
        UNIX_EPOCH - d
    }
}

impl Library {
    /// Evaluates `q` with Everything's full language over every wanted source's records
    /// (offline ones from their last generation), at most `q.max` hits by path. `in:` and
    /// `source:` name a library source. A store that cannot be read is skipped (logged).
    // shortcut: reads every record of each wanted source into memory and evaluates them all
    // (like search_frozen), prefilter through the name FTS index when large libraries are slow.
    pub fn search_everything(&self, q: &keel_search::Query) -> Result<Vec<keel_search::Hit>> {
        let (lib, rest): (Vec<String>, Vec<String>) =
            tokens(&q.text).into_iter().partition(|t| is_source_term(t));
        let mut lq = LibraryQuery::parse(&lib.join(" "), self.utc_offset())?;
        lq.within = q.within.clone();
        if q.folders_only {
            lq.kind = Some(KindFilter::Folder);
        }
        let opts = keel_query::Options {
            match_case: q.match_case,
            match_diacritics: q.match_diacritics,
            match_whole_words: q.whole_word,
            match_path: q.match_path,
            whole_filename_wildcards: q.whole_filename_wildcards,
            ..keel_query::Options::default()
        };
        let parsed =
            keel_query::parse(&rest.join(" "), &opts).map_err(|e| anyhow::anyhow!("{e}"))?;
        let max = q.max as usize;
        if max == 0 {
            return Ok(Vec::new());
        }
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        let mut rows = Vec::new();
        for src in sources.iter().filter(|s| lq.wants(s)) {
            match rows_of(src, &lq) {
                Ok(r) => rows.extend(r),
                Err(e) => tracing::warn!("search in {}: {e:#}", src.def.label),
            }
        }
        let mut found: Vec<(String, usize)> = (parsed.select(&rows, None)?.into_iter())
            .map(|i| (rows[i].path.to_lowercase(), i))
            .collect();
        if found.len() > max {
            found.select_nth_unstable(max - 1);
            found.truncate(max);
        }
        found.sort_unstable();
        Ok(found
            .into_iter()
            .map(|(_, i)| {
                let r = &rows[i];
                keel_search::Hit {
                    path: r.vpath.clone(),
                    is_dir: r.is_dir,
                    size: r.size,
                    modified: r.mtime.map(time_of),
                    snippet: None,
                }
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "search_query_tests.rs"]
mod tests;
