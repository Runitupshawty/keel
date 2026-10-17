//! Library search in Everything's language: queries the library parser cannot read
//! (`a|b`, `!x`, `<a b>`, functions such as `dupe:` or `startwith:`) are evaluated with
//! keel-query over each source's records. `in:` and `source:` still name a library source.

use crate::chips::tokens;
use crate::library::RecordRef;
use crate::library::Source;
use crate::search::{KindFilter, LibraryHit, LibraryQuery};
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
/// quotes with `|`, one starting with `!` or `<`, or a `key:` that is not the library's and
/// that keel-query knows as a function or modifier (`Re: x` and `http://a` stay words).
pub fn library_needs_query(text: &str) -> bool {
    tokens(text).iter().any(|tok| {
        let t = unquoted(tok);
        if is_operator(&t) {
            return true;
        }
        let Some((key, _)) = t.split_once(':') else {
            return false;
        };
        let key = key.to_ascii_lowercase();
        !LIBRARY_KEYS.contains(&key.as_str())
            && (keel_query::functions::lookup(&key).is_some()
                || keel_query::modifiers::lookup(&key).is_some())
    })
}

/// A term (quoted parts taken out) with `|` or starting with `!` or `<`.
fn is_operator(t: &str) -> bool {
    t.contains('|') || t.starts_with('!') || t.starts_with('<')
}

/// `in:x` / `source:x`: a library source or (`in:` a full path) a folder, read by the library.
fn is_source_term(tok: &str) -> bool {
    tok.split_once(':').is_some_and(|(k, v)| {
        matches!(k.to_ascii_lowercase().as_str(), "in" | "source") && !v.is_empty()
    })
}

/// The key of `t` (quoted parts taken out) when it is a library filter keel-query does not
/// implement (`tag:`, `camera:`, `modified:`, ...); `ext:`, `size:`, `dm:`, `file:` and the
/// other keys keel-query reads stay keel-query's.
fn library_only_key(t: &str) -> Option<String> {
    let key = t.split_once(':')?.0.to_ascii_lowercase();
    let implemented = !matches!(
        keel_query::functions::lookup(&key),
        None | Some(keel_query::FnKind::Unsupported(_))
    ) || keel_query::modifiers::lookup(&key).is_some();
    (LIBRARY_KEYS.contains(&key.as_str()) && !implemented).then_some(key)
}

/// Whether `tok` goes to [`LibraryQuery`] rather than keel-query.
fn is_library_term(tok: &str) -> bool {
    is_source_term(tok) || library_only_key(&unquoted(tok)).is_some()
}

/// A library record as keel-query sees it.
struct Row {
    /// Index of its source in the sources searched.
    src: usize,
    id: i64,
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

/// Calls `f` with each of `src`'s records that `lq` keeps, until it returns false.
fn rows_of(
    (idx, src): (usize, &Source),
    lq: &LibraryQuery,
    mut f: impl FnMut(Row) -> bool,
) -> Result<()> {
    let Some((filters, args)) = lq.filters_in(src) else {
        return Ok(());
    };
    let c = src.store.get()?;
    let mut stmt = c.prepare_cached(&format!(
        "SELECT r.path, r.name, r.kind, r.size, r.mtime, r.ctime, r.id FROM record r WHERE 1{filters}"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
        let vpath = src.absolute(&r.get::<_, String>(0)?);
        Ok(Row {
            src: idx,
            id: r.get(6)?,
            path: vpath.display(),
            vpath,
            name: r.get(1)?,
            is_dir: r.get::<_, i64>(2)? == crate::fsid::DIR,
            size: r.get::<_, Option<i64>>(3)?.unwrap_or(0) as u64,
            mtime: r.get(4)?,
            ctime: r.get(5)?,
        })
    })?;
    for row in rows {
        if !f(row?) {
            break;
        }
    }
    Ok(())
}

/// The first `max` of `rows` by lowercased path.
fn keep_first(rows: &mut Vec<Row>, max: usize) {
    rows.sort_by_cached_key(|r| r.path.to_lowercase());
    rows.truncate(max);
}

/// The most library records a query with set functions (`dupe:`, ...) holds at once.
const ROW_CAP: usize = 1_000_000;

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
    /// `source:` name a library source (`in:` a full folder path searches that folder); the library's own filters (`tag:`, `camera:`,
    /// `modified:`, ...) narrow the records first. A store that cannot be read is skipped
    /// (logged).
    // shortcut: a full table scan of each wanted source per query (rows are evaluated as
    // read, only the best q.max kept), prefilter through the name FTS index when large
    // libraries are slow.
    pub fn search_everything(&self, q: &keel_search::Query) -> Result<Vec<keel_search::Hit>> {
        Ok(self
            .search_everything_hits(q)?
            .into_iter()
            .map(|h| keel_search::Hit {
                path: h.path,
                is_dir: h.is_dir,
                size: h.size,
                modified: h.modified.map(|s| time_of(s.saturating_mul(1_000_000_000))),
                snippet: None,
            })
            .collect())
    }

    /// [`Self::search_everything`] as full library hits (record ids, sources), for the
    /// daemon's `search` op.
    pub fn search_everything_hits(&self, q: &keel_search::Query) -> Result<Vec<LibraryHit>> {
        self.search_everything_hits_capped(q, ROW_CAP)
    }

    /// [`Self::search_everything_hits`], holding at most `cap` records for set functions.
    pub(crate) fn search_everything_hits_capped(
        &self,
        q: &keel_search::Query,
        cap: usize,
    ) -> Result<Vec<LibraryHit>> {
        let (mut lib, mut rest) = (Vec::new(), Vec::new());
        for tok in tokens(&q.text) {
            let t = unquoted(&tok);
            if is_operator(&t) {
                let pieces = t.split(|c: char| c == '|' || c.is_whitespace());
                if let Some(k) = pieces
                    .map(|p| p.trim_start_matches(['!', '<', '>']))
                    .find_map(library_only_key)
                {
                    anyhow::bail!("library filters ({k}:) cannot be combined with | ! < >");
                }
            }
            if !is_operator(&t) && is_library_term(&tok) {
                lib.push(tok);
            } else {
                rest.push(tok);
            }
        }
        let mut lq = LibraryQuery::parse(&lib.join(" "), self.utc_offset())?;
        // Words left over are filters the library could not read (`tag:`, `has:x`, ...).
        if let Some(t) = lq.terms.first() {
            anyhow::bail!("library filter {t} is not understood here");
        }
        // Plain words here match names and paths, never the text inside documents.
        if lq.contents
            && lib
                .iter()
                .any(|t| library_only_key(t).as_deref() == Some("contents"))
        {
            anyhow::bail!(
                "contents:on cannot be used with Everything syntax (| ! < > or a function)"
            );
        }
        if lq.within.is_none() {
            lq.within = q.within.clone();
        }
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
        let set = parsed.has_set_functions();
        // Set functions need every match; otherwise only the best `max` so far are held.
        let mut rows = Vec::new();
        let mut over = false;
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        for (idx, src) in sources.iter().enumerate().filter(|(_, s)| lq.wants(s)) {
            let read = rows_of((idx, src), &lq, |row| {
                if !parsed.matches(&row) {
                    return true;
                }
                rows.push(row);
                if set {
                    over = rows.len() > cap;
                } else if rows.len() >= max.saturating_mul(2) {
                    keep_first(&mut rows, max);
                }
                !over
            });
            if let Err(e) = read {
                tracing::warn!("search in {}: {e:#}", src.def.label);
            }
            if over {
                anyhow::bail!(
                    "this search would read more than {cap} library records; narrow it with in:, source: or a plain word"
                );
            }
        }
        if set {
            let mut keep = vec![false; rows.len()];
            for i in parsed.select(&rows, None)? {
                keep[i] = true;
            }
            let mut keep = keep.into_iter();
            rows.retain(|_| keep.next().unwrap_or(false));
        }
        keep_first(&mut rows, max);
        Ok(rows
            .into_iter()
            .map(|r| {
                let src = &sources[r.src];
                LibraryHit {
                    record: RecordRef {
                        source: src.id.clone(),
                        id: r.id,
                    },
                    source_label: src.def.label.clone(),
                    status: src.status.read().clone(),
                    path: r.vpath,
                    name: r.name,
                    is_dir: r.is_dir,
                    size: r.size,
                    modified: r.mtime.map(|ns| ns.div_euclid(1_000_000_000)),
                    score: 0.0,
                    snippet: None,
                }
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "search_query_tests.rs"]
mod tests;
