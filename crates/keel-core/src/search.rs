//! Library search (spec 2.10 "Search"): one query across every source's store, FTS5 over
//! names and paths with filters, ranked by bm25 plus a recency boost. Works for offline
//! sources (their last generation); each hit carries its source's status.

use crate::library::{RecordRef, Source, SourceStatus};
use crate::Library;
use anyhow::{Context, Result};
use keel_vfs::VPath;
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Hits returned when a query names no limit.
pub const DEFAULT_MAX: usize = 500;
/// Ctrl+P reads at most this many library file names (`Library::file_names`, `files.names`).
pub const FILE_NAMES_MAX: usize = 100_000;
/// The most a fresh file's score improves on an old one's (bm25 scores run about -1 to -25).
const RECENCY: f64 = 1.0;
/// Recency halves over this many seconds (30 days).
const RECENCY_SCALE: f64 = 2_592_000.0;
/// Text queries with more matches than this are not ranked by bm25.
const RANK_CAP: usize = 50_000;
/// Text queries with at most this many matches score every match after the join (no bm25,
/// whose document frequencies cost a full read of each word's postings).
const DIRECT: i64 = 5_000;
/// Score bonus for each query word found in the name (not only in the path).
const NAME_BOOST: f64 = 2.0;
/// Rank of a hit from the text inside a document: after every name or path hit (its bm25
/// over the text moves it at most 1 within that).
const CONTENT_RANK: f64 = 100.0;
/// Hits (best first) that get a snippet of their text by default: the page a list shows.
pub const SNIPPET_PAGE: usize = 100;
/// A snippet's length at most, in characters.
pub const SNIPPET_CHARS: usize = 160;
/// Emphasis markers in FTS5 `snippet()` output (private-use characters, taken out of a
/// document's text before it is stored, so its own never read as one).
pub(crate) const MARK_ON: char = '\u{E000}';
pub(crate) const MARK_OFF: char = '\u{E001}';
/// Filter-only queries narrow through an index (extension, size) when it yields at most
/// this many records; broader filters walk the records newest first instead.
const NARROW_CAP: i64 = 20_000;
const NS: i64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KindFilter {
    File,
    Folder,
    Image,
    Video,
    Audio,
    Document,
    Archive,
}

impl KindFilter {
    /// The words are `chips::KIND_WORDS` (the filter chips light from the same table).
    fn parse(s: &str) -> Option<KindFilter> {
        Some(match crate::chips::kind_word(s)? {
            "file" => KindFilter::File,
            "folder" => KindFilter::Folder,
            "image" => KindFilter::Image,
            "video" => KindFilter::Video,
            "audio" => KindFilter::Audio,
            "document" => KindFilter::Document,
            "archive" => KindFilter::Archive,
            _ => return None,
        })
    }

    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            KindFilter::File | KindFilter::Folder => &[],
            KindFilter::Image => &[
                "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "heic", "heif", "avif",
                "svg", "ico", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "pef", "raf",
            ],
            KindFilter::Video => &[
                "mp4", "mkv", "mov", "avi", "wmv", "webm", "m4v", "mpg", "mpeg", "flv", "3gp",
            ],
            KindFilter::Audio => &[
                "mp3", "flac", "wav", "aac", "m4a", "ogg", "opus", "wma", "aiff",
            ],
            KindFilter::Document => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf",
                "txt", "md", "csv", "epub",
            ],
            KindFilter::Archive => &[
                "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso",
            ],
        }
    }
}

/// Inclusive bounds on a media number (`w:>4000`, `duration:<2m`); None = open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

impl Span {
    fn intersect(&mut self, other: Span) {
        self.min = self.min.into_iter().chain(other.min).max();
        self.max = self.max.into_iter().chain(other.max).min();
    }

    fn is_open(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    fn empty(&self) -> bool {
        self.min.zip(self.max).is_some_and(|(a, b)| a > b)
    }

    /// ` AND <col> >= ? AND <col> <= ?` for the bounds set.
    fn sql(&self, col: &str, sql: &mut String, args: &mut Vec<Value>) {
        for (bound, op) in [(self.min, ">="), (self.max, "<=")] {
            if let Some(b) = bound {
                sql.push_str(&format!(" AND {col} {op} ?"));
                args.push(Value::Integer(b));
            }
        }
    }
}

/// A parsed library query. `LibraryQuery::parse` reads an Everything-like string:
/// words (prefix match on name or path words), `"exact phrase"`, `ext:pdf;docx`,
/// `size:>1mb` / `size:<=10kb` / `size:1mb..5mb`, `dm:2026-10` / `dm:>=2026-01-15` /
/// `dm:2026-01..2026-03` / `dm:today`, `kind:image` (also `file:` and `folder:`),
/// `tag:work`, `in:"source label"`. Media filters (from the sidecar `media` rows):
/// `camera:canon`, `taken:2024` (same dates as `dm:`; no capture time, no match),
/// `w:>4000` / `h:<=1080` (pixels, `size:` comparisons), `duration:>30s` / `duration:<2m`
/// (videos), `has:gps`, `kind:photo`. Dates are local days for the UTC offset passed to
/// `parse`. Text inside documents (Task 62): bare words and phrases also match it unless
/// `contents:off`; `content:word` (or `content:"a phrase"`) only in it, `-content:word`
/// not in it, `name:word` only in names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryQuery {
    pub terms: Vec<String>,
    pub phrases: Vec<String>,
    pub kind: Option<KindFilter>,
    /// Lowercase, without the dot; any of them.
    pub ext: Vec<String>,
    /// Inclusive byte bounds (files only).
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Unix seconds: `modified_from <= mtime < modified_before`.
    pub modified_from: Option<i64>,
    pub modified_before: Option<i64>,
    /// Source labels (case-insensitive) or ids; any of them.
    pub sources: Vec<String>,
    /// Tag names (a tag also matches its nested tags); all of them.
    pub tags: Vec<String>,
    /// Camera text, prefix match on its words (case-insensitive).
    #[serde(default)]
    pub camera: Option<String>,
    /// Unix seconds, `taken_at` (never the modified time).
    #[serde(default)]
    pub taken: Span,
    #[serde(default)]
    pub width: Span,
    #[serde(default)]
    pub height: Span,
    #[serde(default)]
    pub duration_ms: Span,
    #[serde(default)]
    pub has_gps: bool,
    /// `kind:photo`: images with a media row and no duration.
    #[serde(default)]
    pub photo: bool,
    pub max: usize,
    // --- Task 62 ---
    /// Bare words and phrases also match the text inside documents (`contents:off`: names
    /// only).
    #[serde(default = "yes")]
    pub contents: bool,
    /// `content:` words and phrases: in the text inside documents only.
    #[serde(default)]
    pub content: Vec<String>,
    /// `-content:`: not in the text inside documents.
    #[serde(default)]
    pub not_content: Vec<String>,
    /// `name:`: in names only (prefix match on their words).
    #[serde(default)]
    pub name: Vec<String>,
    /// The first this many hits (best first) found by their text carry a snippet of it.
    #[serde(default = "snippet_page")]
    pub snippets: usize,
    /// A pane's folder (absolute, local): only the records under it. None: everywhere.
    #[serde(default)]
    pub within: Option<std::path::PathBuf>,
}

fn yes() -> bool {
    true
}

fn snippet_page() -> usize {
    SNIPPET_PAGE
}

impl Default for LibraryQuery {
    fn default() -> Self {
        LibraryQuery {
            terms: Vec::new(),
            phrases: Vec::new(),
            kind: None,
            ext: Vec::new(),
            min_size: None,
            max_size: None,
            modified_from: None,
            modified_before: None,
            sources: Vec::new(),
            tags: Vec::new(),
            camera: None,
            taken: Span::default(),
            width: Span::default(),
            height: Span::default(),
            duration_ms: Span::default(),
            has_gps: false,
            photo: false,
            max: DEFAULT_MAX,
            contents: true,
            content: Vec::new(),
            not_content: Vec::new(),
            name: Vec::new(),
            snippets: SNIPPET_PAGE,
            within: None,
        }
    }
}

use crate::chips::tokens;

fn unquote(s: &str) -> String {
    s.replace('"', "")
}

/// `1.5mb` -> bytes (1024-based units).
fn bytes(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    Some((n * mult as f64) as u64)
}

/// Years a date filter may name (the day arithmetic stays far from overflow).
const MAX_YEAR: i64 = 100_000;

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The year and month of a day since 1970-01-01 (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m)
}

/// `[start, end)` in unix seconds of `2026`, `2026-10`, `2026-10-09`, `today`, `yesterday`,
/// `thisweek` (from Monday), `thismonth`, `thisyear`, as local dates `offset` seconds east of UTC. Years beyond [`MAX_YEAR`] either way are
/// refused.
fn date_range(s: &str, now: i64, offset: i64) -> Option<(i64, i64)> {
    const DAY: i64 = 86_400;
    let today = (now + offset).div_euclid(DAY) * DAY - offset;
    let day = |y, m, d| days_from_civil(y, m, d) * DAY - offset;
    let days = (now + offset).div_euclid(DAY);
    match s.to_ascii_lowercase().as_str() {
        "today" => return Some((today, today + DAY)),
        "yesterday" => return Some((today - DAY, today)),
        "thisweek" => {
            // 1970-01-01 was a Thursday.
            let monday = today - (days + 3).rem_euclid(7) * DAY;
            return Some((monday, monday + 7 * DAY));
        }
        "thismonth" => {
            let (y, m) = civil_from_days(days);
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            return Some((day(y, m, 1), day(ny, nm, 1)));
        }
        "thisyear" => {
            let y = civil_from_days(days).0;
            return Some((day(y, 1, 1), day(y + 1, 1, 1)));
        }
        _ => {}
    }
    let parts: Vec<i64> = s
        .split(['-', '/', '.'])
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    if !(-MAX_YEAR..=MAX_YEAR).contains(parts.first()?) {
        return None;
    }
    match parts[..] {
        [y] => Some((day(y, 1, 1), day(y + 1, 1, 1))),
        [y, m] if (1..=12).contains(&m) => {
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            Some((day(y, m, 1), day(ny, nm, 1)))
        }
        [y, m, d] if (1..=12).contains(&m) && (1..=31).contains(&d) => {
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let length = days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1);
            if d > length {
                return None;
            }
            Some((day(y, m, d), day(y, m, d) + DAY))
        }
        _ => None,
    }
}

/// `>x`, `>=x`, `<x`, `<=x`, `a..b`, `x` over ranges `[start, end)` of `x`:
/// the result is a `[from, before)` pair.
fn range_filter(
    v: &str,
    range: impl Fn(&str) -> Option<(i64, i64)>,
) -> Option<(Option<i64>, Option<i64>)> {
    if let Some((a, b)) = v.split_once("..") {
        return Some((Some(range(a)?.0), Some(range(b)?.1)));
    }
    for (op, f) in [(">=", 0), ("<=", 1), (">", 2), ("<", 3), ("=", 4)] {
        if let Some(x) = v.strip_prefix(op) {
            let (start, end) = range(x)?;
            return Some(match f {
                0 => (Some(start), None),
                1 => (None, Some(end)),
                2 => (Some(end), None),
                3 => (None, Some(start)),
                _ => (Some(start), Some(end)),
            });
        }
    }
    let (start, end) = range(v)?;
    Some((Some(start), Some(end)))
}

/// `30s`, `2m`, `1.5h`, `500ms`; a bare number is seconds. Milliseconds.
fn millis(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let mult = match unit {
        "ms" => 1.0,
        "" | "s" | "sec" => 1e3,
        "m" | "min" => 6e4,
        "h" | "hr" => 3.6e6,
        _ => return None,
    };
    Some((num.parse::<f64>().ok()? * mult) as i64)
}

/// An integer comparison (`>4000`, `a..b`) as inclusive bounds, like `size:`.
fn span(v: &str, num: impl Fn(&str) -> Option<i64>) -> Option<Span> {
    let (from, before) = range_filter(v, |x| {
        let n = num(x)?;
        Some((n, n.checked_add(1)?))
    })?;
    let max = match before {
        Some(b) => Some(b.checked_sub(1)?),
        None => None,
    };
    Some(Span { min: from, max })
}

impl LibraryQuery {
    /// `utc_offset`: seconds east of UTC of the user's local time, for `dm:` dates.
    pub fn parse(s: &str, utc_offset: i64) -> Result<LibraryQuery> {
        Self::parse_at(s, crate::now(), utc_offset)
    }

    pub(crate) fn parse_at(s: &str, now: i64, utc_offset: i64) -> Result<LibraryQuery> {
        let mut q = LibraryQuery::default();
        for tok in tokens(s) {
            if tok.starts_with('"') {
                let phrase = unquote(&tok);
                if wordy(&phrase) {
                    q.phrases.push(phrase);
                }
                continue;
            }
            let (key, value) = match tok.split_once(':') {
                Some((k, v)) => (k.to_ascii_lowercase(), unquote(v)),
                None => (String::new(), String::new()),
            };
            match key.as_str() {
                "ext" => q.ext.extend(
                    value
                        .split([';', ','])
                        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
                        .filter(|e| !e.is_empty()),
                ),
                "size" => {
                    // Sizes as an integer range: exclusive end = inclusive max + 1.
                    let (from, before) = range_filter(&value, |x| {
                        let b = i64::try_from(bytes(x)?).ok()?;
                        Some((b, b.checked_add(1)?))
                    })
                    .with_context(|| format!("bad size: {value}"))?;
                    let mut min = from.map(|b| b as u64);
                    let max = before.map(|b| (b - 1).max(0) as u64);
                    if before.is_some_and(|b| b <= 0) {
                        // `size:<0`: nothing (an empty range, not every size).
                        min = Some(1);
                    }
                    q.min_size = q.min_size.into_iter().chain(min).max();
                    q.max_size = q.max_size.into_iter().chain(max).min();
                }
                "dm" | "datemodified" | "modified" => {
                    let (from, before) = range_filter(&value, |x| date_range(x, now, utc_offset))
                        .with_context(|| format!("bad date: {value}"))?;
                    q.modified_from = q.modified_from.into_iter().chain(from).max();
                    q.modified_before = q.modified_before.into_iter().chain(before).min();
                }
                "camera" if !value.is_empty() => q.camera = Some(value),
                "taken" => {
                    let (from, before) = range_filter(&value, |x| date_range(x, now, utc_offset))
                        .with_context(|| format!("bad date: {value}"))?;
                    q.taken.intersect(Span {
                        min: from,
                        max: before.map(|b| b - 1),
                    });
                }
                "w" | "width" | "h" | "height" => {
                    let sp = span(&value, |x| x.trim().parse().ok())
                        .with_context(|| format!("bad pixel count: {value}"))?;
                    if key.starts_with('w') {
                        q.width.intersect(sp);
                    } else {
                        q.height.intersect(sp);
                    }
                }
                "duration" | "length" => {
                    q.duration_ms.intersect(
                        span(&value, millis).with_context(|| format!("bad duration: {value}"))?,
                    );
                }
                "has" if value.eq_ignore_ascii_case("gps") => q.has_gps = true,
                "kind" | "type"
                    if matches!(value.to_ascii_lowercase().as_str(), "photo" | "photos") =>
                {
                    q.photo = true;
                }
                "kind" | "type" => {
                    q.kind = Some(
                        KindFilter::parse(&value)
                            .with_context(|| format!("unknown kind: {value}"))?,
                    );
                }
                "file" if value.is_empty() => q.kind = Some(KindFilter::File),
                "folder" if value.is_empty() => q.kind = Some(KindFilter::Folder),
                "tag" if !value.is_empty() => q.tags.push(value),
                "content" if wordy(&value) => q.content.push(value),
                "-content" if wordy(&value) => q.not_content.push(value),
                "name" if wordy(&value) => q.name.push(value),
                "contents" => match value.to_ascii_lowercase().as_str() {
                    "off" | "no" | "false" | "0" => q.contents = false,
                    "on" | "yes" | "true" | "1" => q.contents = true,
                    _ => anyhow::bail!("contents: is on or off, not {value}"),
                },
                // `in:` with a full folder path searches that folder (the last one wins),
                // replacing the pane folder; `in:<name>` and `source:` name a source.
                "in" if std::path::Path::new(&value).is_absolute() => {
                    q.within = Some(std::path::Path::new(&value).components().collect());
                }
                "in" | "source" if !value.is_empty() => q.sources.push(value),
                _ => {
                    let term = unquote(&tok);
                    if term.chars().any(char::is_alphanumeric) {
                        q.terms.push(term);
                    }
                }
            }
        }
        Ok(q)
    }

    /// The FTS5 MATCH expressions (ANDed) for the words and phrases. Only the last word is a
    /// prefix (it may be half typed) unless `all_prefix`: a prefix of a
    /// very common word (one in every path) costs a full read of its postings.
    pub(crate) fn text_parts(&self, all_prefix: bool) -> Vec<String> {
        let last = self.terms.len().saturating_sub(1);
        let mut parts: Vec<String> = self
            .terms
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if all_prefix || i == last {
                    format!("{}*", quote(t))
                } else {
                    quote(t)
                }
            })
            .collect();
        parts.extend(self.phrases.iter().map(|p| quote(p)));
        parts.extend(self.name.iter().map(|n| format!("name : {}*", quote(n))));
        parts
    }

    /// The words `text_parts` matches, in its order (names last).
    fn text_words(&self) -> Vec<&String> {
        self.terms
            .iter()
            .chain(&self.phrases)
            .chain(&self.name)
            .collect()
    }

    /// The FTS5 MATCH expression over the text inside documents: the bare words and
    /// phrases (unless `contents:off`; the last word a prefix when it has 3 characters or
    /// more) and the `content:` terms, each quoted so no user text is an FTS5 operator;
    /// None when it has none.
    pub(crate) fn content_match(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if self.contents {
            let last = self.terms.len().saturating_sub(1);
            parts.extend(self.terms.iter().enumerate().map(|(i, t)| {
                match i == last && t.chars().filter(|c| c.is_alphanumeric()).count() >= 3 {
                    true => format!("{}*", quote(t)),
                    false => quote(t),
                }
            }));
            parts.extend(self.phrases.iter().map(|p| quote(p)));
        }
        parts.extend(self.content.iter().map(|c| quote(c)));
        (!parts.is_empty()).then(|| parts.join(" AND "))
    }

    /// The extensions a match must have (`ext:`, narrowed by `kind:`); empty for any, None
    /// when none can match.
    fn extensions(&self) -> Option<Vec<&str>> {
        let mut ext: Vec<&str> = self.ext.iter().map(String::as_str).collect();
        let kinds = self
            .kind
            .into_iter()
            .chain(self.photo.then_some(KindFilter::Image));
        for k in kinds.filter(|k| !k.extensions().is_empty()) {
            if ext.is_empty() {
                ext = k.extensions().to_vec();
            } else {
                ext.retain(|e| k.extensions().contains(e));
                if ext.is_empty() {
                    return None;
                }
            }
        }
        Some(ext)
    }

    /// Extensions are name tokens too: a query with `ext:` (or a `kind:` that implies
    /// extensions) narrows through the index before the exact LIKE check.
    pub(crate) fn ext_match(&self) -> Option<String> {
        let ext = self.extensions()?;
        let usable = !ext.is_empty() && ext.iter().all(|e| e.chars().any(char::is_alphanumeric));
        usable.then(|| {
            let any: Vec<String> = ext.iter().map(|e| format!("name : {}", quote(e))).collect();
            any.join(" OR ")
        })
    }

    fn has_filters(&self) -> bool {
        self.kind.is_some()
            || !self.ext.is_empty()
            || self.min_size.is_some()
            || self.max_size.is_some()
            || self.modified_from.is_some()
            || self.modified_before.is_some()
            || !self.tags.is_empty()
            || self.has_media_filters()
            || !self.content.is_empty()
            || !self.not_content.is_empty()
            || self.within.is_some()
    }

    fn has_media_filters(&self) -> bool {
        self.camera.is_some()
            || !(self.taken.is_open() && self.width.is_open() && self.height.is_open())
            || !self.duration_ms.is_open()
            || self.has_gps
            || self.photo
    }

    /// Conditions on `media m` (each starting with " AND "); None when none can match.
    /// The camera is a word-prefix match in `media_fts` (case-insensitive).
    fn media_conds(&self) -> Option<(String, Vec<Value>)> {
        let (mut sql, mut args) = (String::new(), Vec::new());
        let spans = [
            (&self.taken, "m.taken_at"),
            (&self.width, "m.width"),
            (&self.height, "m.height"),
            (&self.duration_ms, "m.duration_ms"),
        ];
        for (sp, col) in spans {
            if sp.empty() {
                return None;
            }
            sp.sql(col, &mut sql, &mut args);
        }
        if self.has_gps {
            sql.push_str(" AND m.gps_lat IS NOT NULL AND m.gps_lon IS NOT NULL");
        }
        if self.photo {
            sql.push_str(" AND m.duration_ms IS NULL");
        }
        if let Some(c) = &self.camera {
            sql.push_str(" AND m.record IN (SELECT rowid FROM media_fts WHERE media_fts MATCH ?)");
            args.push(Value::Text(format!("camera : {}*", quote(c))));
        }
        Some((sql, args))
    }

    /// SQL conditions on `record r` (each starting with " AND ") and their arguments; None
    /// when nothing can match.
    pub(crate) fn filters(&self) -> Option<(String, Vec<Value>)> {
        let mut sql = String::from(" AND r.parent IS NOT NULL");
        let mut args = Vec::new();
        let ext = self.extensions()?;
        if self.min_size.zip(self.max_size).is_some_and(|(a, b)| a > b) {
            return None;
        }
        match self.kind {
            Some(KindFilter::Folder) => sql.push_str(" AND r.kind = 1"),
            Some(_) => sql.push_str(" AND r.kind = 0"),
            None => {}
        }
        if !ext.is_empty() {
            let likes = vec!["r.name LIKE ? ESCAPE '\\'"; ext.len()].join(" OR ");
            sql.push_str(&format!(" AND ({likes})"));
            args.extend(
                ext.iter()
                    .map(|e| Value::Text(format!("%.{}", like_escape(e)))),
            );
        }
        if self.min_size.is_some() || self.max_size.is_some() {
            sql.push_str(" AND r.kind = 0");
        }
        for (bound, op) in [(self.min_size, ">="), (self.max_size, "<=")] {
            if let Some(b) = bound {
                sql.push_str(&format!(" AND r.size {op} ?"));
                args.push(Value::Integer(b.min(i64::MAX as u64) as i64));
            }
        }
        // Stored in nanoseconds.
        for (bound, op) in [(self.modified_from, ">="), (self.modified_before, "<")] {
            if let Some(t) = bound {
                sql.push_str(&format!(" AND r.mtime {op} ?"));
                args.push(Value::Integer(t.saturating_mul(NS)));
            }
        }
        if self.has_media_filters() {
            let (m, margs) = self.media_conds()?;
            sql.push_str(&format!(
                " AND r.id IN (SELECT m.record FROM media m WHERE 1{m})"
            ));
            args.extend(margs);
        }
        // Tag names resolve through the store's copy of the library's tags (nested included).
        for tag in &self.tags {
            sql.push_str(&format!(" AND r.id IN ({TAGGED})"));
            args.push(Value::Text(tag.clone()));
        }
        // Task 62: `content:` and `-content:` (quoted words: never FTS5 operators).
        if !self.content.is_empty() {
            sql.push_str(&format!(" AND r.id IN ({IN_CONTENT})"));
            let all: Vec<String> = self.content.iter().map(|c| quote(c)).collect();
            args.push(Value::Text(all.join(" AND ")));
        }
        for c in &self.not_content {
            sql.push_str(&format!(" AND r.id NOT IN ({IN_CONTENT})"));
            args.push(Value::Text(quote(c)));
        }
        Some((sql, args))
    }

    /// [`Self::filters`] for `src`'s records, `within` included.
    pub(crate) fn filters_in(&self, src: &Source) -> Option<(String, Vec<Value>)> {
        let (mut sql, mut args) = self.filters()?;
        if let Some(rel) = self.within_rel(src)? {
            // Whole names: the folder itself or below it (never LIKE: ASCII case-insensitive).
            let nocase = if src.nocase() { " COLLATE NOCASE" } else { "" };
            sql.push_str(&format!(
                " AND (r.path = ?{nocase} OR substr(r.path, 1, length(?)) = ?{nocase})"
            ));
            let dir = format!("{rel}/");
            args.extend([Value::Text(rel), Value::Text(dir.clone()), Value::Text(dir)]);
        }
        Some((sql, args))
    }

    /// `within` as a record path of `src` (relative to its root): None when the source is
    /// not under it and does not hold it, Some(None) when all of it is under it.
    fn within_rel(&self, src: &Source) -> Option<Option<String>> {
        let Some(dir) = &self.within else {
            return Some(None);
        };
        let root = src.def.root.to_local_path()?;
        let dir = lexical(dir);
        // Out of scope: Windows non-ASCII case folding of the rel part under COLLATE NOCASE.
        rel_in(&root, &dir).or_else(|| {
            // A folder reached through a link (/tmp vs /private/tmp): compare real paths.
            // Never a network path: canonicalize could block on an offline server.
            let net = |p: &Path| {
                let s = p.to_string_lossy();
                s.starts_with("//") || s.starts_with("\\\\")
            };
            if !src.def.root.authority.is_empty() || net(&root) || net(&dir) {
                return None;
            }
            // shortcut: canonicalizes the root once per source per query on this fallback
            // only, nothing cached; cache it on Source if many sources make `in:` slow.
            let dir = std::fs::canonicalize(&dir).ok()?;
            rel_in(&std::fs::canonicalize(&root).ok()?, &dir)
        })
    }

    pub(crate) fn wants(&self, src: &Source) -> bool {
        self.within_rel(src).is_some()
            && (self.sources.is_empty()
                || self
                    .sources
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&src.def.label) || *s == src.id.0))
    }
}

/// `dir` without `.` and with each `..` popping the folder before it (never the root).
fn lexical(dir: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in dir.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(c),
            },
            c => out.push(c),
        }
    }
    out
}

/// [`LibraryQuery::within_rel`] for plain paths: None when neither holds the other.
fn rel_in(root: &Path, dir: &Path) -> Option<Option<String>> {
    if keel_search::is_under(root, dir) {
        return Some(None);
    }
    keel_search::is_under(dir, root).then(|| {
        let rel: Vec<_> = dir
            .components()
            .skip(root.components().count())
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        Some(rel.join("/"))
    })
}

/// A search result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LibraryHit {
    pub record: RecordRef,
    pub source_label: String,
    /// Offline sources answer from their last generation.
    pub status: SourceStatus,
    pub path: VPath,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub modified: Option<i64>,
    /// Lower ranks first.
    pub score: f64,
    /// Task 62: a hit found by the text inside the document: a bounded snippet of it
    /// around the words (only for the first `LibraryQuery::snippets` hits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<Snippet>,
}

/// A snippet of a document's text (at most [`SNIPPET_CHARS`] characters, on one line) and
/// the byte ranges in it of the words that matched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    pub text: String,
    pub marks: Vec<(usize, usize)>,
}

impl Snippet {
    /// From FTS5 `snippet()` output with [`MARK_ON`] / [`MARK_OFF`]: whitespace runs become
    /// one space, cut to [`SNIPPET_CHARS`] characters (an ellipsis after a cut).
    pub(crate) fn from_marked(raw: &str) -> Snippet {
        let mut out = Snippet::default();
        let (mut chars, mut open, mut space) = (0usize, None, false);
        for c in raw.trim().chars() {
            match c {
                MARK_ON => open = Some(out.text.len() + usize::from(space && chars > 0)),
                MARK_OFF => {
                    if let Some(start) = open.take().filter(|s| *s < out.text.len()) {
                        out.marks.push((start, out.text.len()));
                    }
                }
                c if c.is_whitespace() || c.is_control() => space = true,
                c => {
                    if chars + usize::from(space) + 1 >= SNIPPET_CHARS {
                        out.text.push('\u{2026}');
                        break;
                    }
                    if space && chars > 0 {
                        out.text.push(' ');
                        chars += 1;
                    }
                    space = false;
                    out.text.push(c);
                    chars += 1;
                }
            }
        }
        if let Some(start) = open {
            let end = out.text.trim_end_matches('\u{2026}').len();
            if start < end {
                out.marks.push((start, end));
            }
        }
        out
    }
}

/// An FTS5 string: the quotes doubled, a NUL (which would end the query text early, so
/// the string would never close) a space.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\"").replace('\0', " "))
}

/// Has a letter or digit (words without one match nothing and are dropped).
fn wordy(s: &str) -> bool {
    s.chars().any(char::is_alphanumeric)
}

/// The records whose text matches the one parameter.
const IN_CONTENT: &str = "SELECT rowid FROM record_content WHERE record_content MATCH ?";

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The record columns every hit query selects (`r` = record), in `hit_of` order.
pub(crate) const HIT_COLUMNS: &str = "r.id, r.path, r.name, r.kind, r.size, r.mtime";

pub(crate) fn hit_of(src: &Source, r: &rusqlite::Row, score: f64) -> rusqlite::Result<LibraryHit> {
    let path: String = r.get(1)?;
    Ok(LibraryHit {
        record: RecordRef {
            source: src.id.clone(),
            id: r.get(0)?,
        },
        source_label: src.def.label.clone(),
        status: src.status.read().clone(),
        path: src.absolute(&path),
        name: r.get(2)?,
        is_dir: r.get::<_, i64>(3)? == crate::fsid::DIR,
        size: r.get::<_, i64>(4)? as u64,
        modified: r.get::<_, Option<i64>>(5)?.map(|ns| ns.div_euclid(NS)),
        score,
        snippet: None,
    })
}

/// The recency part of a hit's score (`r` = record): up to [`RECENCY`] off for a fresh file.
fn recency(now: i64) -> String {
    format!("{RECENCY} / (1.0 + max(0, {now} - coalesce(r.mtime, 0) / {NS}) / {RECENCY_SCALE})")
}

/// Runs one candidate query (`id`, `rank` columns) through the filters, best first: the
/// candidate's rank, minus [`NAME_BOOST`] for each word found in the name, minus recency.
/// The candidates drive the join (`CROSS JOIN`), never an index on a broad filter.
fn run(
    src: &Source,
    q: &LibraryQuery,
    now: i64,
    cand: &str,
    cand_args: Vec<Value>,
    also: &[String],
) -> Result<Vec<LibraryHit>> {
    let Some((filters, filter_args)) = q.filters_in(src) else {
        return Ok(Vec::new());
    };
    // Placeholders in text order: name boost (select list), candidates, filters, limit.
    let mut args = Vec::new();
    let mut boost = String::from("0");
    for w in q.terms.iter().chain(&q.phrases) {
        boost.push_str(" + (instr(lower(r.name), ?) > 0)");
        args.push(Value::Text(w.to_lowercase()));
    }
    args.extend(cand_args);
    args.extend(filter_args);
    // Words left out of the candidate query: substrings of the path.
    let mut filters = filters;
    for word in also {
        filters.push_str(" AND lower(r.path) LIKE ? ESCAPE '\\'");
        args.push(Value::Text(format!(
            "%{}%",
            like_escape(&word.to_lowercase())
        )));
    }
    args.push(Value::Integer(q.max as i64));
    let sql = format!(
        "SELECT {HIT_COLUMNS}, cand.rank - {NAME_BOOST} * ({boost}) - {} AS score
         FROM ({cand}) AS cand CROSS JOIN record r ON r.id = cand.id
         WHERE 1{filters} ORDER BY score LIMIT ?",
        recency(now)
    );
    let c = src.store.get()?;
    let mut stmt = c.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
        let score = r.get(6)?;
        hit_of(src, r, score)
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Rows `sql` (a candidate query) yields, counted up to `cap + 1`.
fn count_upto(src: &Source, sql: &str, args: &[Value], cap: i64) -> Result<i64> {
    let mut all = args.to_vec();
    all.push(Value::Integer(cap + 1));
    Ok(src.store.get()?.query_row(
        &format!("SELECT count(*) FROM ({sql} LIMIT ?)"),
        rusqlite::params_from_iter(all),
        |r| r.get(0),
    )?)
}

/// A filter-only query: through the index of a selective filter (an extension or a size
/// range) when it yields at most [`NARROW_CAP`] records, all of them scored; else
/// the records newest first (the mtime and kind indexes), checked until enough pass, so a
/// broad filter stops early.
fn search_filters(src: &Source, q: &LibraryQuery, now: i64) -> Result<Vec<LibraryHit>> {
    let mut narrow: Vec<(String, Vec<Value>)> = Vec::new();
    if let Some(e) = q.ext_match() {
        narrow.push((
            "SELECT rowid AS id, 0.0 AS rank FROM record_fts WHERE record_fts MATCH ?".into(),
            vec![Value::Text(e)],
        ));
    }
    if q.min_size.is_some() || q.max_size.is_some() {
        narrow.push((
            "SELECT id, 0.0 AS rank FROM record INDEXED BY record_size
             WHERE kind = 0 AND size >= ? AND size <= ?"
                .into(),
            vec![
                Value::Integer(q.min_size.unwrap_or(0).min(i64::MAX as u64) as i64),
                Value::Integer(q.max_size.unwrap_or(u64::MAX).min(i64::MAX as u64) as i64),
            ],
        ));
    }
    if q.has_media_filters() {
        // The media table is small next to the records: its taken index when dated, else a
        // scan (ponytail: no index on width/height/duration; a rare one costs ~50 ns a
        // media row, add an index in the next schema migration if that ever shows).
        let Some((m, margs)) = q.media_conds() else {
            return Ok(Vec::new());
        };
        let by = if q.taken.is_open() {
            ""
        } else {
            " INDEXED BY media_taken"
        };
        narrow.insert(
            0,
            (
                format!("SELECT m.record AS id, 0.0 AS rank FROM media m{by} WHERE 1{m}"),
                margs,
            ),
        );
    }
    for (sql, args) in narrow {
        if count_upto(src, &sql, &args, NARROW_CAP)? <= NARROW_CAP {
            return run(src, q, now, &sql, args, &[]);
        }
    }
    let Some((filters, mut args)) = q.filters_in(src) else {
        return Ok(Vec::new());
    };
    args.push(Value::Integer(q.max as i64));
    // Newest first is best first here (no words: the score is recency alone).
    let sql = format!(
        "SELECT {HIT_COLUMNS}, 0.0 - {} AS score FROM record r
         WHERE 1{filters} ORDER BY r.mtime DESC LIMIT ?",
        recency(now)
    );
    let c = src.store.get()?;
    let mut stmt = c.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| {
        let score = r.get(6)?;
        hit_of(src, r, score)
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The records carrying the tag named by the one parameter, or a tag nested in it.
const TAGGED: &str = "SELECT record FROM record_tag WHERE tag IN (
    WITH RECURSIVE t(id) AS (
        SELECT id FROM tag WHERE name = ? COLLATE NOCASE
        UNION SELECT tag.id FROM tag JOIN t ON tag.parent = t.id)
    SELECT id FROM t)";

/// Rank of a media-only (camera or keyword) hit: worse than any name or path hit.
const MEDIA_RANK: f64 = 10.0;

/// One source's hits: by name and path (or the filters alone), then (Task 62) by the text
/// inside its documents when `contents` (its contents are indexed and it has text), each
/// record once. Content hits come back with an empty snippet (`Library::search` fills it).
pub(crate) fn search_source(
    src: &Source,
    q: &LibraryQuery,
    now: i64,
    contents: bool,
) -> Result<Vec<LibraryHit>> {
    let by_content = q.content_match().filter(|_| contents);
    let mut hits = search_names(src, q, now, by_content.is_some())?;
    let Some(m) = by_content else {
        return Ok(hits);
    };
    let seen: std::collections::HashSet<i64> = hits.iter().map(|h| h.record.id).collect();
    let more = search_content(src, q, now, &m)?;
    hits.extend(more.into_iter().filter(|h| !seen.contains(&h.record.id)));
    hits.sort_by(|a, b| a.score.total_cmp(&b.score));
    hits.truncate(q.max);
    Ok(hits)
}

/// Hits by name and path, or by the filters alone when the query has no words (none
/// when the text inside documents is all it asks for: `content:` alone).
fn search_names(
    src: &Source,
    q: &LibraryQuery,
    now: i64,
    by_content: bool,
) -> Result<Vec<LibraryHit>> {
    let parts = q.text_parts(false);
    if parts.is_empty() {
        if by_content {
            return Ok(Vec::new());
        }
        return search_filters(src, q, now);
    }
    let mut hits = search_text(src, q, now, parts)?;
    if hits.is_empty() && q.terms.len() > 1 {
        // Nothing with whole earlier words: every word as a prefix.
        hits = search_text(src, q, now, q.text_parts(true))?;
    }
    if hits.is_empty() && q.name.is_empty() {
        // No name or path hit: the words may be a camera or XMP keywords (`media_fts`).
        let m = q.text_parts(true).join(" AND ");
        let cand = format!(
            "SELECT rowid AS id, {MEDIA_RANK} AS rank FROM media_fts WHERE media_fts MATCH ?"
        );
        return run(src, q, now, &cand, vec![Value::Text(m)], &[]);
    }
    Ok(hits)
}

/// Hits by the text inside documents (`m`, from `content_match`), `name:` words checked in
/// the name index: the best `max * 4` (at least 1,000) by bm25, or the first ones by
/// record id when more than [`RANK_CAP`] documents match, scored after every name hit.
/// When the filters (`ext:`, `tag:`, `size:`, ...) leave fewer than `max` of those, the
/// candidates are taken again among the matches that pass them, so documents the filters
/// ask for are not crowded out by better-ranked ones they drop.
fn search_content(src: &Source, q: &LibraryQuery, now: i64, m: &str) -> Result<Vec<LibraryHit>> {
    let candidates = (q.max * 4).max(1_000) as i64;
    let matches: i64 = src.store.get()?.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM record_content WHERE record_content MATCH ?1 LIMIT ?2)",
        rusqlite::params![m, RANK_CAP as i64 + 1],
        |r| r.get(0),
    )?;
    if matches == 0 {
        return Ok(Vec::new());
    }
    let mut args = vec![Value::Text(m.to_owned())];
    let mut names = String::new();
    if !q.name.is_empty() {
        names.push_str(
            " AND record_content.rowid IN (SELECT rowid FROM record_fts WHERE record_fts MATCH ?)",
        );
        let all: Vec<String> = q
            .name
            .iter()
            .map(|n| format!("name : {}*", quote(n)))
            .collect();
        args.push(Value::Text(all.join(" AND ")));
    }
    // bm25 is negative: x / (1 - x) keeps it within (-1, 0].
    let (rank, order) = match matches as usize > RANK_CAP {
        true => (format!("{CONTENT_RANK}"), ""),
        false => (
            format!("{CONTENT_RANK} + bm25(record_content) / (1.0 - bm25(record_content))"),
            " ORDER BY rank",
        ),
    };
    let cand = |filters: &str| {
        format!(
            "SELECT record_content.rowid AS id, {rank} AS rank FROM record_content{}
             WHERE record_content MATCH ?{names}{filters}{order} LIMIT ?",
            match filters.is_empty() {
                true => "",
                false => " JOIN record r ON r.id = record_content.rowid",
            }
        )
    };
    let mut first = args.clone();
    first.push(Value::Integer(candidates));
    let mut hits = run(src, q, now, &cand(""), first, &[])?;
    if hits.len() < q.max && q.has_filters() {
        let Some((filters, filter_args)) = q.filters_in(src) else {
            return Ok(Vec::new());
        };
        args.extend(filter_args);
        args.push(Value::Integer(candidates));
        hits = run(src, q, now, &cand(&filters), args, &[])?;
    }
    for h in &mut hits {
        h.snippet = Some(Snippet::default());
    }
    Ok(hits)
}

/// The snippet of record `id`'s text around the words of `m` (`content_match`).
fn snippet(src: &Source, id: i64, m: &str) -> Result<Option<Snippet>> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = src
        .store
        .get()?
        .prepare_cached(&format!(
            "SELECT snippet(record_content, 0, '{MARK_ON}', '{MARK_OFF}', '', 24)
             FROM record_content WHERE record_content MATCH ?1 AND rowid = ?2"
        ))?
        .query_row(rusqlite::params![m, id], |r| r.get(0))
        .optional()?;
    Ok(raw
        .map(|r| Snippet::from_marked(&r))
        .filter(|s| !s.text.is_empty()))
}

/// Whether `src`'s documents are searched by their text: contents are on for it and it
/// has some.
fn has_text(lib: &crate::library::Shared, src: &Source) -> bool {
    crate::text_job::contents_on(lib, src)
        && src.store.get().is_ok_and(|c| {
            c.prepare_cached("SELECT 1 FROM record_text_body LIMIT 1")
                .and_then(|mut s| s.exists([]))
                .unwrap_or(false)
        })
}

/// SQLITE_SCHEMA: the store's schema changed since this connection read it.
fn schema_changed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(c.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::SchemaChanged)
    })
}

/// Matches of `m`, at most `RANK_CAP + 1`.
fn count(src: &Source, m: &str) -> Result<i64> {
    Ok(src.store.get()?.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM record_fts WHERE record_fts MATCH ?1 LIMIT ?2)",
        rusqlite::params![m, RANK_CAP as i64 + 1],
        |r| r.get(0),
    )?)
}

fn search_text(
    src: &Source,
    q: &LibraryQuery,
    now: i64,
    parts: Vec<String>,
) -> Result<Vec<LibraryHit>> {
    // Extensions are name tokens: narrowing by them in the index keeps candidates relevant.
    let ext = q.ext_match().map(|e| format!("({e})"));
    let all_of = |parts: &[String]| -> String {
        parts
            .iter()
            .chain(&ext)
            .cloned()
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let m = all_of(&parts);
    let matches = count(src, &m)?;
    if matches == 0 {
        return Ok(Vec::new());
    }
    let candidates = (q.max * 4).max(1_000) as i64;
    // A tag holding few records: its records that match, scored (ranking every match and
    // then dropping the untagged ones read all of a common word's matches twice). Ranked
    // by bm25 where the path below would be, so the order is the same.
    #[cfg(test)]
    let narrow = !tests::WIDE_TAGS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let narrow = true;
    if let Some(tag) = q.tags.first().filter(|_| narrow) {
        let tag = Value::Text(tag.clone());
        if count_upto(src, TAGGED, std::slice::from_ref(&tag), NARROW_CAP)? <= NARROW_CAP {
            let ranked = matches > DIRECT.max(candidates) && matches as usize <= RANK_CAP;
            let rank = if ranked {
                "bm25(record_fts, 4.0, 1.0)"
            } else {
                "0.0"
            };
            // `+rowid`: the tag's records are a set to check the matches against; as a
            // rowid constraint FTS5 would run the match once per tagged record.
            let cand = format!(
                "SELECT rowid AS id, {rank} AS rank FROM record_fts
                 WHERE record_fts MATCH ? AND +rowid IN ({TAGGED})"
            );
            return run(src, q, now, &cand, vec![Value::Text(m), tag], &[]);
        }
    }
    const ALL: &str = "SELECT rowid AS id, 0.0 AS rank FROM record_fts WHERE record_fts MATCH ?";
    if matches <= DIRECT.max(candidates) {
        return run(src, q, now, ALL, vec![Value::Text(m)], &[]);
    }
    if matches as usize > RANK_CAP {
        // ponytail: too broad to rank within budget (about 1 us a match): the first matches
        // by record id that pass the filters (checked before the limit, so a rare filter
        // still finds its few), scored. A narrower query ranks.
        let Some((filters, filter_args)) = q.filters_in(src) else {
            return Ok(Vec::new());
        };
        let mut args = vec![Value::Text(m)];
        args.extend(filter_args);
        args.push(Value::Integer(candidates));
        return run(
            src,
            q,
            now,
            &format!(
                "SELECT record_fts.rowid AS id, 0.0 AS rank
                 FROM record_fts JOIN record r ON r.id = record_fts.rowid
                 WHERE record_fts MATCH ?{filters} LIMIT ?"
            ),
            args,
            &[],
        );
    }
    // bm25 reads every posting of each word to weigh it, and a word in most records weighs
    // nothing: rank by the rarer words and check the common ones in the candidates' paths
    // (ponytail: as substrings, so `client` also passes `subclient`; a word that common
    // matches nearly everything anyway).
    let words = q.text_words();
    let (mut rare, mut common, mut common_words) = (Vec::new(), Vec::new(), Vec::new());
    for (part, word) in parts.into_iter().zip(words) {
        if count(src, &part)? as usize > RANK_CAP {
            common.push(part);
            common_words.push(word.clone());
        } else {
            rare.push(part);
        }
    }
    if rare.is_empty() {
        (rare, common_words) = (common, Vec::new());
    }
    // The best bm25 candidates (name weighted over path), re-scored after the join.
    const RANKED: &str = "SELECT rowid AS id, bm25(record_fts, 4.0, 1.0) AS rank FROM record_fts
                          WHERE record_fts MATCH ? ORDER BY rank LIMIT ?";
    let ranked = all_of(&rare);
    let hits = run(
        src,
        q,
        now,
        RANKED,
        vec![Value::Text(ranked), Value::Integer(candidates)],
        &common_words,
    )?;
    if hits.len() < q.max && (q.has_filters() || !common_words.is_empty()) {
        // Filters or common words dropped too many candidates: score every match.
        return run(src, q, now, ALL, vec![Value::Text(m)], &[]);
    }
    Ok(hits)
}

impl Library {
    /// Searches every source (offline ones from their last generation), best first. A store
    /// that cannot be read is skipped (logged).
    pub fn search(&self, q: &LibraryQuery) -> Result<Vec<LibraryHit>> {
        let now = crate::now();
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        let mut hits = Vec::new();
        for src in sources.iter().filter(|s| q.wants(s)) {
            let contents = has_text(&self.shared, src);
            // A walk rebuilds the filter indexes (a schema change); FTS5 reports that from
            // its constructor on a connection that read the old schema instead of preparing
            // again, so the search would come back empty: once more on the fresh schema.
            let found =
                search_source(src, q, now, contents).or_else(|e| match schema_changed(&e) {
                    true => search_source(src, q, now, contents),
                    false => Err(e),
                });
            match found {
                Ok(h) => hits.extend(h),
                Err(e) => tracing::warn!("search in {}: {e:#}", src.def.label),
            }
        }
        hits.sort_by(|a, b| a.score.total_cmp(&b.score));
        hits.truncate(q.max);
        // Snippets for the page shown only (content hits carry an empty one until here).
        let m = q.content_match();
        for (i, h) in hits.iter_mut().enumerate() {
            if h.snippet.is_none() {
                continue;
            }
            h.snippet = match (&m, i < q.snippets) {
                (Some(m), true) => sources
                    .iter()
                    .find(|s| s.id == h.record.source)
                    .and_then(|s| snippet(s, h.record.id, m).ok().flatten()),
                _ => None,
            };
        }
        Ok(hits)
    }

    /// Up to `max` indexed files (no folders) for Ctrl+P's file finder, each source's newest
    /// first, and whether there were more. Offline sources are left out (their folders
    /// cannot be opened); a store that cannot be read is skipped (logged).
    pub fn file_names(&self, max: usize) -> Result<(Vec<VPath>, bool)> {
        let sources: Vec<Arc<Source>> = self.shared.sources.read().clone();
        let mut out = Vec::new();
        for src in &sources {
            if matches!(*src.status.read(), SourceStatus::Offline { .. }) {
                continue;
            }
            // One more than fits: a source with files left over says there were more.
            let want = (max - out.len()) as i64 + 1;
            let read = || -> Result<Vec<String>> {
                let c = src.store.get()?;
                let mut q = c.prepare_cached(
                    "SELECT path FROM record WHERE kind = ?1 AND parent IS NOT NULL
                     ORDER BY mtime DESC LIMIT ?2",
                )?;
                let rows = q.query_map(rusqlite::params![crate::fsid::FILE, want], |r| r.get(0))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            };
            match read() {
                Ok(paths) => {
                    for rel in paths {
                        if out.len() == max {
                            return Ok((out, true));
                        }
                        out.push(src.absolute(&rel));
                    }
                }
                Err(e) => tracing::warn!("file names of {}: {e:#}", src.def.label),
            }
        }
        Ok((out, false))
    }
}

/// The library as a `keel_search` backend, so the search tab can pick "Library".
pub struct LibrarySearcher(pub Arc<Library>);

impl keel_search::Searcher for LibrarySearcher {
    fn query(&self, q: &keel_search::Query) -> Result<Vec<keel_search::Hit>> {
        if !q.regex && crate::search_query::library_needs_query(&q.text) {
            return self.0.search_everything(q);
        }
        let mut lq = LibraryQuery::parse(&q.text, self.0.utc_offset())?;
        if q.folders_only {
            lq.kind = Some(KindFilter::Folder);
        }
        lq.max = q.max as usize;
        if lq.within.is_none() {
            lq.within = q.within.clone();
        }
        Ok(self
            .0
            .search(&lq)?
            .into_iter()
            .map(|h| keel_search::Hit {
                path: h.path,
                is_dir: h.is_dir,
                size: h.size,
                snippet: h.snippet.map(|s| keel_search::Snippet {
                    text: s.text,
                    marks: s.marks,
                }),
                modified: h.modified.map(|t| {
                    let d = std::time::Duration::from_secs(t.unsigned_abs());
                    if t >= 0 {
                        std::time::UNIX_EPOCH + d
                    } else {
                        std::time::UNIX_EPOCH - d
                    }
                }),
            })
            .collect())
    }

    fn available(&self) -> bool {
        true
    }

    fn status(&self) -> Option<String> {
        let offline = self
            .0
            .sources()
            .iter()
            .filter(|s| matches!(s.status, SourceStatus::Offline { .. }))
            .count();
        (offline > 0).then(|| format!("{offline} offline source(s): last indexed contents"))
    }

    fn name(&self) -> &'static str {
        "Library"
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
