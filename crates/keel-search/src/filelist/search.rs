//! A file list as a search backend: Everything's search language (`keel-query`: wildcards,
//! `regex:`, `size:`, `dm:`, `ext:`, `attrib:`, `!`, `|`, `< >`, `dupe:`, ...), evaluated
//! against the list's own names, paths, sizes, dates and attributes. Nothing on disk is read:
//! content functions (`content:` ...) are refused.

use keel_query::{DateProp, Props, Timestamp};

use crate::walkindex::{eq_case, within_prefix};
use crate::{Hit, Query, Searcher};

use super::time::{system_from_filetime, unix_ms_from_filetime};
use super::{Entry, FileList};

/// A list row as keel-query sees it.
struct Row<'a>(&'a Entry);

impl Props for Row<'_> {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn path(&self) -> &str {
        &self.0.path
    }
    fn is_dir(&self) -> bool {
        self.0.is_dir
    }
    fn size(&self) -> Option<u64> {
        if self.0.is_dir {
            None
        } else {
            self.0.size
        }
    }
    fn allocated(&self) -> Option<u64> {
        None
    }
    fn date(&self, which: DateProp) -> Option<Timestamp> {
        match which {
            DateProp::Modified => self.0.modified.map(unix_ms_from_filetime),
            DateProp::Created => self.0.created.map(unix_ms_from_filetime),
            _ => None,
        }
    }
    fn attributes(&self) -> Option<u32> {
        let dir_or_file = if self.0.is_dir {
            keel_query::attr::DIRECTORY
        } else {
            keel_query::attr::ARCHIVE
        };
        Some(self.0.attributes.unwrap_or(dir_or_file))
    }
}

/// Searches the entries of one file list.
pub struct FileListSearcher {
    label: String,
    list: FileList,
    cap: Option<u32>,
}

impl FileListSearcher {
    /// `label` names the list (its file name) in the status bar.
    pub fn new(label: impl Into<String>, list: FileList) -> Self {
        Self {
            label: label.into(),
            list,
            cap: None,
        }
    }

    /// Answers up to `cap` hits whatever a query's `max` says (a file list tab shows
    /// more than a search tab's first page).
    pub fn with_cap(mut self, cap: u32) -> Self {
        self.cap = Some(cap);
        self
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn list(&self) -> &FileList {
        &self.list
    }

    pub fn len(&self) -> usize {
        self.list.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.entries.is_empty()
    }
}

impl Searcher for FileListSearcher {
    /// Every entry the query matches, ranked like the index (exact name, then name prefix,
    /// then the rest; by path within each); an empty query lists everything.
    fn query(&self, q: &Query) -> anyhow::Result<Vec<Hit>> {
        let opts = keel_query::Options {
            match_case: q.match_case,
            match_diacritics: q.match_diacritics,
            match_whole_words: q.whole_word,
            match_path: q.match_path,
            regex: q.regex,
            whole_filename_wildcards: q.whole_filename_wildcards,
            ..keel_query::Options::default()
        };
        let parsed = keel_query::parse(&q.text, &opts).map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(
            !parsed.reads_files(),
            "content: is not available in a file list tab: it would open the listed files"
        );
        let max = self.cap.unwrap_or(q.max) as usize;
        if max == 0 {
            return Ok(Vec::new());
        }
        let within = q.within.as_deref().map(within_prefix);
        // The rows to search and their indexes in the list.
        let (idx, rows): (Vec<usize>, Vec<Row>) = (self.list.entries.iter().enumerate())
            .filter(|(_, e)| !q.folders_only || e.is_dir)
            .filter(|(_, e)| {
                (within.as_ref())
                    .is_none_or(|w| e.path.replace('\\', "/").to_lowercase().starts_with(w))
            })
            .map(|(i, e)| (i, Row(e)))
            .unzip();
        // Exact name, then name prefix, only for one plain term (else path order).
        let text = q.text.trim();
        let literal = (!q.regex
            && !text.is_empty()
            && !text.contains(|c: char| c.is_whitespace() || ":|!<>*?\"".contains(c)))
        .then_some(text);
        let mut found: Vec<(u8, usize)> = Vec::new();
        for pos in parsed.select(&rows, None)? {
            let (i, e) = (idx[pos], rows[pos].0);
            let name = e.name();
            let quality = match literal {
                Some(lit) if eq_case(name, lit, q.match_case) => 0,
                Some(lit)
                    if name
                        .get(..lit.len())
                        .is_some_and(|head| eq_case(head, lit, q.match_case)) =>
                {
                    1
                }
                _ => 2,
            };
            found.push((quality, i));
        }
        // Quality, then path without regard to case, then list order; no per-entry copies
        // (an empty query over a big list ranks every entry).
        let order = |a: &(u8, usize), b: &(u8, usize)| {
            let lower = |i: usize| (self.list.entries[i].path.chars()).flat_map(char::to_lowercase);
            (a.0.cmp(&b.0))
                .then_with(|| lower(a.1).cmp(lower(b.1)))
                .then(a.1.cmp(&b.1))
        };
        if found.len() > max {
            found.select_nth_unstable_by(max - 1, order);
            found.truncate(max);
        }
        found.sort_unstable_by(order);
        Ok(found
            .into_iter()
            .map(|(_, i)| {
                let e = &self.list.entries[i];
                Hit {
                    path: keel_vfs::VPath::local(&e.path),
                    is_dir: e.is_dir,
                    size: if e.is_dir { 0 } else { e.size.unwrap_or(0) },
                    modified: e.modified.and_then(system_from_filetime),
                    snippet: None,
                }
            })
            .collect())
    }

    fn available(&self) -> bool {
        true
    }

    fn status(&self) -> Option<String> {
        Some(format!(
            "file list {}: {} entries",
            self.label,
            self.list.entries.len()
        ))
    }

    fn name(&self) -> &'static str {
        "File list"
    }
}
