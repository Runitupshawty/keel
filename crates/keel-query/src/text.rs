//! Text matching: case and accent folding, punctuation and space removal, wildcards,
//! whole words, prefix/suffix, start/end/whole, regular expressions and Soundex.

use std::borrow::Cow;
use std::io::{self, Read};

use regex::{Regex, RegexBuilder};

use crate::functions::Encoding;

/// Compiled regexes may not grow past this (bytes of program); a typed query is bounded.
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// How text is normalized before it is compared. Both sides go through the same fold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fold {
    pub case: bool,
    pub diacritics: bool,
    pub punct: bool,
    pub ws: bool,
}

impl Fold {
    pub fn apply<'a>(&self, s: &'a str) -> Cow<'a, str> {
        if self.case && self.diacritics && !self.punct && !self.ws {
            return Cow::Borrowed(s);
        }
        if s.is_ascii() && !self.punct && !self.ws {
            return if self.case || !s.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Borrowed(s)
            } else {
                Cow::Owned(s.to_ascii_lowercase())
            };
        }
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if self.punct && is_punct(c) || self.ws && c.is_whitespace() {
                continue;
            }
            if self.case {
                self.push(c, &mut out);
            } else {
                for l in c.to_lowercase() {
                    self.push(l, &mut out);
                }
            }
        }
        Cow::Owned(out)
    }

    fn push(&self, c: char, out: &mut String) {
        if self.diacritics {
            out.push(c);
        } else if !is_combining(c) {
            out.push(strip_accent(c));
        }
    }
}

fn is_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(c, '\u{a1}'..='\u{bf}' | '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{205e}' | '\u{3000}'..='\u{303f}')
}

fn is_combining(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}' | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}')
}

/// Base letters of U+00C0..U+017F (`.` = no plain base letter, kept as is).
const LATIN1: &[u8; 64] = b"AAAAAA.CEEEEIIIIDNOOOOO.OUUUUY..aaaaaa.ceeeeiiiidnooooo.ouuuuy.y";
const LATIN_EXT_A: &[u8; 128] = b"AaAaAaCcCcCcCcDdDdEeEeEeEeEeGgGgGgGgHhHhIiIiIiIiIi..JjKk.LlLlLlLlLlNnNnNn...OoOoOo..RrRrRrSsSsSsSsTtTtTtUuUuUuUuUuUuWwYyYZzZzZz.";

fn strip_accent(c: char) -> char {
    let cp = c as u32;
    let base = match cp {
        0xc0..=0xff => LATIN1[(cp - 0xc0) as usize],
        0x100..=0x17f => LATIN_EXT_A[(cp - 0x100) as usize],
        _ => b'.',
    };
    if base == b'.' {
        c
    } else {
        base as char
    }
}

/// American Soundex of the letters of `s` (`Robert` → `R163`); empty without letters.
pub(crate) fn soundex(s: &str) -> String {
    fn code(c: char) -> u8 {
        match c {
            'b' | 'f' | 'p' | 'v' => b'1',
            'c' | 'g' | 'j' | 'k' | 'q' | 's' | 'x' | 'z' => b'2',
            'd' | 't' => b'3',
            'l' => b'4',
            'm' | 'n' => b'5',
            'r' => b'6',
            'h' | 'w' => b'h',
            _ => b'0',
        }
    }
    let fold = Fold::default();
    let letters: Vec<char> = fold
        .apply(s)
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    let Some(&first) = letters.first() else {
        return String::new();
    };
    let mut out = String::from(first.to_ascii_uppercase());
    let mut last = code(first);
    for &c in &letters[1..] {
        let d = code(c);
        if d == b'h' {
            continue;
        }
        if d != b'0' && d != last {
            out.push(d as char);
            if out.len() == 4 {
                break;
            }
        }
        last = d;
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

/// Placement of a text inside the value.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Anchors {
    pub whole: bool,
    pub start: bool,
    pub end: bool,
    pub whole_words: bool,
    pub prefix: bool,
    pub suffix: bool,
}

/// Wildcard handling.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wild {
    /// `*` and `?` are wildcards.
    pub on: bool,
    /// A wildcard pattern must match the whole value.
    pub whole: bool,
    /// `*` crosses `\` (otherwise only `**` does).
    pub star_all: bool,
}

/// User regex flags.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RegexFlags {
    pub case: bool,
    pub multi_line: bool,
    pub dot_all: bool,
    pub ungreedy: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum TextMatch {
    Contains(String),
    Equals(String),
    StartsWith(String),
    EndsWith(String),
    /// Built from wildcards or word anchors, run on folded text.
    Pattern(Regex),
    /// A `regex:` term, run on the text as it is.
    UserRegex(Regex),
    Soundex(String),
}

pub(crate) fn user_regex(src: &str, flags: RegexFlags) -> Result<Regex, String> {
    RegexBuilder::new(src)
        .case_insensitive(!flags.case)
        .multi_line(flags.multi_line)
        .dot_matches_new_line(flags.dot_all)
        .swap_greed(flags.ungreedy)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => "the regular expression is too large".to_string(),
            e => format!(
                "bad regular expression: {}",
                e.to_string().lines().last().unwrap_or("")
            ),
        })
}

const WORD_LEFT: &str = r"(?:^|[^\p{L}\p{N}_])";
const WORD_RIGHT: &str = r"(?:[^\p{L}\p{N}_]|$)";

/// Compiles `pattern` (already free of operators) into a matcher on folded text.
pub(crate) fn build(
    pattern: &str,
    fold: Fold,
    a: Anchors,
    wild: Wild,
) -> Result<TextMatch, String> {
    let has_wild = wild.on && pattern.contains(['*', '?']);
    if !has_wild {
        let needle = fold.apply(pattern).into_owned();
        let words = a.whole_words || a.prefix || a.suffix;
        if !words {
            return Ok(if a.whole || a.start && a.end {
                TextMatch::Equals(needle)
            } else if a.start {
                TextMatch::StartsWith(needle)
            } else if a.end {
                TextMatch::EndsWith(needle)
            } else {
                TextMatch::Contains(needle)
            });
        }
        return pattern_regex(&regex::escape(&needle), a, false);
    }
    let mut body = String::new();
    let mut lit = String::new();
    let mut chars = pattern.chars().peekable();
    let flush = |lit: &mut String, body: &mut String| {
        if !lit.is_empty() {
            body.push_str(&regex::escape(&fold.apply(lit)));
            lit.clear();
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                flush(&mut lit, &mut body);
                if chars.peek() == Some(&'*') {
                    chars.next();
                    body.push_str(".*");
                } else if wild.star_all {
                    body.push_str(".*");
                } else {
                    body.push_str(r"[^\\]*");
                }
            }
            '?' => {
                flush(&mut lit, &mut body);
                body.push_str(r"[^\\]");
            }
            c => lit.push(c),
        }
    }
    flush(&mut lit, &mut body);
    pattern_regex(&body, a, wild.whole)
}

fn pattern_regex(body: &str, a: Anchors, whole_default: bool) -> Result<TextMatch, String> {
    let words = a.whole_words || a.prefix || a.suffix;
    let left = if a.whole || a.start || whole_default && !words {
        "^"
    } else if a.whole_words || a.prefix {
        WORD_LEFT
    } else {
        ""
    };
    let right = if a.whole || a.end || whole_default && !words {
        "$"
    } else if a.whole_words || a.suffix {
        WORD_RIGHT
    } else {
        ""
    };
    RegexBuilder::new(&format!("(?s){left}(?:{body}){right}"))
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map(TextMatch::Pattern)
        .map_err(|_| "the pattern is too large".to_string())
}

impl TextMatch {
    /// `hay` is already folded (raw for [`TextMatch::UserRegex`] and Soundex).
    pub fn is_match(&self, hay: &str) -> bool {
        match self {
            TextMatch::Contains(n) => hay.contains(n.as_str()),
            TextMatch::Equals(n) => hay == n,
            TextMatch::StartsWith(n) => hay.starts_with(n.as_str()),
            TextMatch::EndsWith(n) => hay.ends_with(n.as_str()),
            TextMatch::Pattern(r) | TextMatch::UserRegex(r) => r.is_match(hay),
            TextMatch::Soundex(code) => !code.is_empty() && soundex(hay) == *code,
        }
    }

    /// Whether the value is compared unfolded.
    pub fn raw(&self) -> bool {
        matches!(self, TextMatch::UserRegex(_) | TextMatch::Soundex(_))
    }
}

/// Decodes `hex:` text (pairs of hex digits, spaces allowed) as UTF-8.
pub(crate) fn decode_hex(s: &str) -> Result<String, String> {
    let digits: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) {
        return Err("hex: needs pairs of hex digits".into());
    }
    let mut bytes = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks(2) {
        let s = std::str::from_utf8(pair).map_err(|_| "hex: needs hex digits".to_string())?;
        bytes.push(u8::from_str_radix(s, 16).map_err(|_| format!("hex: `{s}` is not a hex byte"))?);
    }
    String::from_utf8(bytes).map_err(|_| "hex: the bytes are not UTF-8 text".into())
}

/// Content functions read files in chunks of this many bytes.
const CONTENT_CHUNK: usize = 1 << 20;

/// Content functions never read more than this many bytes of a file.
const CONTENT_MAX_BYTES: u64 = 256 << 20;

/// Whether the regular file at `path` holds `needle` (already folded with `fold`) once its
/// bytes are decoded as `enc` and folded. Folders, special files (FIFOs, devices) and files
/// that cannot be read never match; an empty needle matches every readable file. Cloud
/// placeholders (files whose data is not on this machine: opening one downloads it) and files
/// over [`CONTENT_MAX_BYTES`] never match and are never opened; a file that grows past that
/// while it is read stops matching at the cap.
pub(crate) fn file_contains(
    os_path: Option<&std::path::Path>,
    path: &str,
    enc: Encoding,
    needle: &str,
    fold: Fold,
) -> bool {
    open_text(os_path, path).is_some_and(|file| {
        reader_contains(file, enc, needle, fold, CONTENT_CHUNK, CONTENT_MAX_BYTES)
    })
}

/// The lines and words of the regular file at `path`, for `line-count:` and `word-count:`,
/// with [`file_contains`]' guards: folders, special files, unreadable files, cloud
/// placeholders and files over [`CONTENT_MAX_BYTES`] give `None` and are never read. A file
/// with a NUL byte in its first [`BINARY_SNIFF`] bytes is binary and gives `None` too.
pub(crate) fn file_counts(os_path: Option<&std::path::Path>, path: &str) -> Option<(u64, u64)> {
    reader_counts(open_text(os_path, path)?, CONTENT_CHUNK, CONTENT_MAX_BYTES)
}

/// Known file signatures for `file-signature:`: a name and the (offset, bytes) parts the
/// file's first [`SIGNATURE_BYTES`] bytes must all hold. The first match names the file.
const SIGNATURES: &[(&str, &[Magic])] = &[
    ("jpg", &[(0, b"\xFF\xD8\xFF")]),
    ("png", &[(0, b"\x89PNG\r\n\x1A\n")]),
    ("gif", &[(0, b"GIF87a")]),
    ("gif", &[(0, b"GIF89a")]),
    ("bmp", &[(0, b"BM")]),
    ("tif", &[(0, b"II*\0")]),
    ("tif", &[(0, b"MM\0*")]),
    ("webp", &[(0, b"RIFF"), (8, b"WEBP")]),
    ("wav", &[(0, b"RIFF"), (8, b"WAVE")]),
    ("pdf", &[(0, b"%PDF-")]),
    ("zip", &[(0, b"PK\x03\x04")]),
    ("zip", &[(0, b"PK\x05\x06")]),
    ("7z", &[(0, b"7z\xBC\xAF\x27\x1C")]),
    ("rar", &[(0, b"Rar!\x1A\x07")]),
    ("gz", &[(0, b"\x1F\x8B")]),
    ("exe", &[(0, b"MZ")]),
    ("elf", &[(0, b"\x7FELF")]),
    ("mp3", &[(0, b"ID3")]),
    ("flac", &[(0, b"fLaC")]),
    ("ogg", &[(0, b"OggS")]),
    ("mp4", &[(4, b"ftyp")]),
    ("sqlite", &[(0, b"SQLite format 3\0")]),
    ("class", &[(0, b"\xCA\xFE\xBA\xBE")]),
];

/// Bytes a file holds at an offset.
type Magic = (usize, &'static [u8]);

/// `file-signature:` reads at most this many first bytes of a file.
const SIGNATURE_BYTES: usize = 16;

/// The signature name a `file-signature:` value means (lower case, aliases resolved), or
/// `None` for a name not in [`SIGNATURES`].
pub(crate) fn signature_name(value: &str) -> Option<&'static str> {
    let v = value.to_ascii_lowercase();
    let v = match v.as_str() {
        "jpeg" => "jpg",
        "tiff" => "tif",
        "dll" => "exe",
        v => v,
    };
    SIGNATURES.iter().map(|(n, _)| *n).find(|n| *n == v)
}

/// The signature name of the regular file at `path` from its first [`SIGNATURE_BYTES`]
/// bytes, with [`file_contains`]' guards except the size cap (a 4 GB video still matches).
pub(crate) fn file_signature(
    os_path: Option<&std::path::Path>,
    path: &str,
) -> Option<&'static str> {
    let mut head = [0u8; SIGNATURE_BYTES];
    let n = fill(&mut open_file(os_path, path, u64::MAX)?, &mut head).ok()?;
    signature_of(&head[..n])
}

fn signature_of(head: &[u8]) -> Option<&'static str> {
    SIGNATURES.iter().find_map(|(name, parts)| {
        parts
            .iter()
            .all(|(at, magic)| head.get(*at..at + magic.len()) == Some(*magic))
            .then_some(*name)
    })
}

/// CRC-32/IEEE lookup table (reflected polynomial 0xEDB88320), built at compile time.
const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// The CRC-32 (as zip computes it) of the regular file at `path`, with [`file_counts`]'
/// guards: folders, special files, unreadable files, cloud placeholders and files over
/// [`CONTENT_MAX_BYTES`] give `None`.
pub(crate) fn file_crc32(os_path: Option<&std::path::Path>, path: &str) -> Option<u32> {
    reader_crc32(open_text(os_path, path)?, CONTENT_CHUNK, CONTENT_MAX_BYTES)
}

/// [`file_crc32`] over any reader, `chunk` bytes at a time; `None` for a read error or more
/// than `max_bytes`.
fn reader_crc32(r: impl Read, chunk: usize, max_bytes: u64) -> Option<u32> {
    let mut r = r.take(max_bytes.saturating_add(1));
    let mut buf = vec![0u8; chunk];
    let (mut crc, mut read) = (0xFFFF_FFFFu32, 0u64);
    loop {
        let n = fill(&mut r, &mut buf).ok()?;
        read += n as u64;
        if read > max_bytes {
            return None;
        }
        for &b in &buf[..n] {
            crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
        }
        if n < buf.len() {
            return Some(!crc);
        }
    }
}

/// The file at `path` (the real OS path when there is one), opened when it is a regular,
/// local file of at most [`CONTENT_MAX_BYTES`].
fn open_text(os_path: Option<&std::path::Path>, path: &str) -> Option<std::fs::File> {
    open_file(os_path, path, CONTENT_MAX_BYTES)
}

/// The file at `path` (the real OS path when there is one), opened when it is a regular,
/// local file of at most `max_bytes`.
pub(crate) fn open_file(
    os_path: Option<&std::path::Path>,
    path: &str,
    max_bytes: u64,
) -> Option<std::fs::File> {
    // shortcut: the path can become a FIFO between `metadata` and `open` (the open would then
    // block); opening with O_NONBLOCK and checking the handle closes that, upgrade if a source
    // hands over paths an attacker can swap.
    let path = match os_path {
        Some(p) => p,
        // A U+FFFD in the string may be a lossy conversion of a name that is not valid
        // Unicode: opening it could read a different file literally named with U+FFFD.
        // shortcut: so a row without an OS path whose real name holds U+FFFD (index rows) is
        // skipped; upgrade by giving that source an os_path.
        None if path.contains('\u{FFFD}') => return None,
        None => std::path::Path::new(path),
    };
    let m = std::fs::metadata(path).ok()?;
    if !m.is_file() || placeholder(&m) || m.len() > max_bytes {
        return None;
    }
    std::fs::File::open(path).ok()
}

/// Count functions treat a file with a NUL byte in this many first bytes as binary.
const BINARY_SNIFF: u64 = 8 << 10;

/// [`file_counts`] over any reader, `chunk` bytes at a time. Lines: the `\n` bytes, plus one
/// for a last line without one (an empty file has none). Words: runs of non-whitespace
/// characters in the lossily decoded UTF-8, a run may cross chunks. `None` for a binary file,
/// a read error or more than `max_bytes`.
fn reader_counts(r: impl Read, chunk: usize, max_bytes: u64) -> Option<(u64, u64)> {
    let mut r = r.take(max_bytes.saturating_add(1));
    let mut buf = vec![0u8; chunk];
    let mut pending: Vec<u8> = Vec::new();
    let (mut lines, mut words, mut read) = (0u64, 0u64, 0u64);
    let mut last = b'\n';
    let mut in_word = false;
    loop {
        let n = fill(&mut r, &mut buf).ok()?;
        let bytes = &buf[..n];
        let sniff = BINARY_SNIFF.saturating_sub(read).min(n as u64) as usize;
        if bytes[..sniff].contains(&0) {
            return None;
        }
        read += n as u64;
        if read > max_bytes {
            return None;
        }
        lines += bytes.iter().filter(|&&b| b == b'\n').count() as u64;
        if let Some(&b) = bytes.last() {
            last = b;
        }
        let eof = n < buf.len();
        pending.extend_from_slice(bytes);
        for c in decode(Encoding::Utf8, &mut pending, eof).chars() {
            let space = c.is_whitespace();
            words += u64::from(!space && !in_word);
            in_word = !space;
        }
        if eof {
            return Some((lines + u64::from(last != b'\n'), words));
        }
    }
}

/// Whether `m` is a cloud placeholder whose data is not on this machine (iCloud Drive,
/// OneDrive and other file providers): reading it would download it.
fn placeholder(m: &std::fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        // SF_DATALESS
        m.st_flags() & 0x4000_0000 != 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_OFFLINE, _RECALL_ON_OPEN, _RECALL_ON_DATA_ACCESS
        m.file_attributes() & (0x1000 | 0x40000 | 0x400000) != 0
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = m;
        false
    }
}

/// [`file_contains`] over any reader, `chunk` bytes at a time: each chunk is decoded (an
/// incomplete UTF-8 or UTF-16 sequence waits for the next one), folded and searched together
/// with the last (needle length - 1) characters of the previous chunk. Stops without a
/// match once `max_bytes` have been read.
fn reader_contains(
    r: impl Read,
    enc: Encoding,
    needle: &str,
    fold: Fold,
    chunk: usize,
    max_bytes: u64,
) -> bool {
    let mut r = r.take(max_bytes);
    if needle.is_empty() {
        return true;
    }
    let keep = needle.chars().count() - 1;
    let mut buf = vec![0u8; chunk];
    let mut pending: Vec<u8> = Vec::new();
    let mut tail = String::new();
    let mut enc = Some(enc);
    let mut resolved = Encoding::Utf8;
    loop {
        let Ok(n) = fill(&mut r, &mut buf) else {
            return false;
        };
        let eof = n < buf.len();
        pending.extend_from_slice(&buf[..n]);
        if let Some(e) = enc {
            if pending.len() < 3 && !eof {
                continue;
            }
            let (e, bom) = bom(e, &pending);
            resolved = e;
            pending.drain(..bom);
            enc = None;
        }
        let text = decode(resolved, &mut pending, eof);
        tail.push_str(&fold.apply(&text));
        if tail.contains(needle) {
            return true;
        }
        if eof {
            return false;
        }
        match keep.checked_sub(1) {
            None => tail.clear(),
            Some(k) => {
                if let Some((i, _)) = tail.char_indices().rev().nth(k) {
                    tail.drain(..i);
                }
            }
        }
    }
}

/// Reads until `buf` is full or the reader ends; the number of bytes read.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// The encoding a byte order mark picks for `enc`, and the mark's length to skip.
fn bom(enc: Encoding, b: &[u8]) -> (Encoding, usize) {
    let utf8 = b.starts_with(&[0xef, 0xbb, 0xbf]);
    let le = b.starts_with(&[0xff, 0xfe]);
    let be = b.starts_with(&[0xfe, 0xff]);
    match enc {
        Encoding::Auto if le => (Encoding::Utf16Le, 2),
        Encoding::Auto if be => (Encoding::Utf16Be, 2),
        Encoding::Auto | Encoding::Utf8 => (Encoding::Utf8, if utf8 { 3 } else { 0 }),
        Encoding::Utf16Le => (enc, if le { 2 } else { 0 }),
        Encoding::Utf16Be => (enc, if be { 2 } else { 0 }),
        Encoding::Ansi => (enc, 0),
    }
}

/// Decodes the complete characters of `pending` (lossily), leaving an incomplete sequence at
/// its end there unless `eof`.
fn decode(enc: Encoding, pending: &mut Vec<u8>, eof: bool) -> String {
    match enc {
        // shortcut: bytes 0x80..0x9f stay C1 controls, not Windows-1252's extras (€, smart
        // quotes); map them if `ansicontent:` searches for those characters come up.
        Encoding::Ansi => pending.drain(..).map(char::from).collect(),
        Encoding::Auto | Encoding::Utf8 => {
            let end = if eof {
                pending.len()
            } else {
                utf8_complete(pending)
            };
            let text = String::from_utf8_lossy(&pending[..end]).into_owned();
            pending.drain(..end);
            text
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let mut units: Vec<u16> = pending
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&p| match enc {
                    Encoding::Utf16Be => u16::from_be_bytes(p),
                    _ => u16::from_le_bytes(p),
                })
                .collect();
            let mut used = units.len() * 2;
            if !eof && units.last().is_some_and(|u| (0xd800..0xdc00).contains(u)) {
                units.pop();
                used -= 2;
            }
            if eof {
                used = pending.len();
            }
            pending.drain(..used);
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
    }
}

/// The length of `b` without a UTF-8 sequence cut off at its end.
fn utf8_complete(b: &[u8]) -> usize {
    let n = b.len();
    for back in 1..=n.min(3) {
        let c = b[n - back];
        if c & 0xc0 != 0x80 {
            let need = match c {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            return if need > back { n - back } else { n };
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ci() -> Fold {
        Fold::default()
    }

    #[test]
    fn folding() {
        assert_eq!(ci().apply("Résumé ÀÉÎÕÜ"), "resume aeiou");
        assert_eq!(ci().apply("Łódź"), "lodz");
        let keep = Fold {
            diacritics: true,
            ..Fold::default()
        };
        assert_eq!(keep.apply("Résumé"), "résumé");
        let p = Fold {
            punct: true,
            ws: true,
            ..Fold::default()
        };
        assert_eq!(p.apply("a-b c_d.e"), "abcde");
        assert_eq!(ci().apply("e\u{301}"), "e");
    }

    #[test]
    fn soundex_codes() {
        assert_eq!(soundex("Robert"), "R163");
        assert_eq!(soundex("Rupert"), "R163");
        assert_eq!(soundex("Tymczak"), "T522");
        assert_eq!(soundex("Ashcraft"), "A261");
        assert_eq!(soundex("123"), "");
    }

    #[test]
    fn wildcards() {
        let w = Wild {
            on: true,
            whole: true,
            star_all: false,
        };
        let m = build("*.TXT", ci(), Anchors::default(), w).unwrap();
        assert!(m.is_match("a.txt"));
        assert!(!m.is_match("a.txt.bak"));
        assert!(!m.is_match("x\\a.txt"));
        let m = build("**.txt", ci(), Anchors::default(), w).unwrap();
        assert!(m.is_match("x\\a.txt"));
        let m = build("a?c", ci(), Anchors::default(), w).unwrap();
        assert!(m.is_match("abc") && !m.is_match("abcd"));
    }

    #[test]
    fn regex_flags() {
        let re = |src: &str, f: RegexFlags| user_regex(src, f).unwrap();
        assert!(!re("a.b", RegexFlags::default()).is_match("a\nb"));
        assert!(re(
            "a.b",
            RegexFlags {
                dot_all: true,
                ..RegexFlags::default()
            }
        )
        .is_match("a\nb"));
        assert!(!re("^b", RegexFlags::default()).is_match("a\nb"));
        assert!(re(
            "^b",
            RegexFlags {
                multi_line: true,
                ..RegexFlags::default()
            }
        )
        .is_match("a\nb"));
        assert!(!re(
            "A",
            RegexFlags {
                case: true,
                ..RegexFlags::default()
            }
        )
        .is_match("a"));
        let lazy = re(
            "a+",
            RegexFlags {
                ungreedy: true,
                ..RegexFlags::default()
            },
        );
        assert_eq!(lazy.find("aaa").map(|m| m.as_str()), Some("a"));
        assert!(user_regex("(", RegexFlags::default()).is_err());
        assert!(user_regex("(a{1000}){1000}", RegexFlags::default()).is_err());
    }

    #[test]
    fn hex() {
        assert_eq!(decode_hex("4b 65 65 6c").unwrap(), "Keel");
        assert!(decode_hex("4").is_err());
        assert!(decode_hex("zz").is_err());
        assert!(decode_hex("ff").is_err());
    }

    #[test]
    fn content_is_found_at_every_chunk_size() {
        let fold = Fold::default();
        let text = "aé🙂 Ünïcode needle Z";
        let mut le = vec![0xff, 0xfe];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let cases: [(&[u8], Encoding); 3] = [
            (text.as_bytes(), Encoding::Utf8),
            (text.as_bytes(), Encoding::Auto),
            (&le, Encoding::Auto),
        ];
        for (bytes, enc) in cases {
            for chunk in 1..=bytes.len() + 1 {
                for needle in ["aé🙂", "🙂 ünï", "unicode needle z", "z"] {
                    let n = fold.apply(needle).into_owned();
                    assert!(
                        reader_contains(bytes, enc, &n, fold, chunk, u64::MAX),
                        "{enc:?} {chunk} {needle}"
                    );
                }
                assert!(
                    !reader_contains(bytes, enc, "needles", fold, chunk, u64::MAX),
                    "{enc:?} {chunk}"
                );
            }
        }
    }

    #[test]
    fn content_stops_at_the_byte_cap() {
        let fold = Fold::default();
        let text = b"0123456789 needle";
        let at = |max: u64, chunk: usize| {
            reader_contains(
                std::io::Cursor::new(text),
                Encoding::Utf8,
                "needle",
                fold,
                chunk,
                max,
            )
        };
        for chunk in [1, 4, 64] {
            assert!(!at(8, chunk), "{chunk}");
            assert!(!at(16, chunk), "{chunk}");
            assert!(at(17, chunk), "{chunk}");
        }
    }

    #[test]
    fn line_count_counts_lines_with_and_without_a_final_newline() {
        let lines = |b: &[u8]| reader_counts(b, 4, u64::MAX).map(|c| c.0);
        assert_eq!(lines(b""), Some(0));
        assert_eq!(lines(b"a"), Some(1));
        assert_eq!(lines(b"a\n"), Some(1));
        assert_eq!(lines(b"a\nb"), Some(2));
        assert_eq!(lines(b"a\r\nb\r\n"), Some(2));
        assert_eq!(lines(b"\n\n\n"), Some(3));
    }

    #[test]
    fn word_count_counts_across_chunk_boundaries() {
        let text = "  héllo wörld\tone\ntwo\u{3000}three 🙂  ";
        for chunk in 1..=text.len() + 1 {
            assert_eq!(
                reader_counts(text.as_bytes(), chunk, u64::MAX),
                Some((2, 6)),
                "{chunk}"
            );
        }
        assert_eq!(reader_counts(&b""[..], 1, u64::MAX), Some((0, 0)));
    }

    #[test]
    fn count_functions_skip_folders_binary_and_big_files() {
        // NUL in the first 8 KiB: binary; after it: text.
        let mut early = [b'a'; 100];
        early[50] = 0;
        assert_eq!(reader_counts(&early[..], 7, u64::MAX), None);
        let mut late = [b'a'; 9000];
        late[8500] = 0;
        assert_eq!(reader_counts(&late[..], 7, u64::MAX), Some((1, 1)));
        // Past the byte cap: no counts.
        assert_eq!(reader_counts(&b"one two"[..], 3, 6), None);
        assert_eq!(reader_counts(&b"one two"[..], 3, 7), Some((1, 2)));
        let d = std::env::temp_dir().join(format!("keel-query-counts-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.txt");
        std::fs::write(&f, b"x y\nz").unwrap();
        assert_eq!(file_counts(Some(&d), ""), None);
        assert_eq!(file_counts(Some(&f), ""), Some((2, 3)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(
            reader_crc32(&b"123456789"[..], 4, u64::MAX),
            Some(0xCBF4_3926)
        );
        assert_eq!(
            reader_crc32(&b"123456789"[..], 9, u64::MAX),
            Some(0xCBF4_3926)
        );
        assert_eq!(reader_crc32(&b""[..], 4, u64::MAX), Some(0));
        assert_eq!(reader_crc32(&b"123456789"[..], 4, 8), None);
        let d = std::env::temp_dir().join(format!("keel-query-crc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("check.txt");
        std::fs::write(&f, b"123456789").unwrap();
        let e = d.join("empty");
        std::fs::write(&e, b"").unwrap();
        assert_eq!(file_crc32(Some(&f), ""), Some(0xCBF4_3926));
        assert_eq!(file_crc32(Some(&e), ""), Some(0));
        assert_eq!(file_crc32(Some(&d), ""), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_signature_reads_only_the_first_bytes() {
        let d = std::env::temp_dir().join(format!("keel-query-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let w = |name: &str, bytes: &[u8]| {
            let p = d.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let png = w("a.png", b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR");
        let webp = w("a.webp", b"RIFF\x10\0\0\0WEBPVP8 ");
        let wav = w("a.wav", b"RIFF\x10\0\0\0WAVEfmt ");
        let mp4 = w("a.mp4", b"\0\0\0\x18ftypmp42");
        let txt = w("a.txt", b"just some text");
        let short = w("short", b"RI");
        assert_eq!(file_signature(Some(&png), ""), Some("png"));
        assert_eq!(file_signature(Some(&webp), ""), Some("webp"));
        assert_eq!(file_signature(Some(&wav), ""), Some("wav"));
        assert_eq!(file_signature(Some(&mp4), ""), Some("mp4"));
        assert_eq!(file_signature(Some(&txt), ""), None);
        assert_eq!(file_signature(Some(&short), ""), None);
        assert_eq!(file_signature(Some(&d), ""), None);
        #[cfg(unix)]
        {
            // A FIFO with no writer would block an open: it is never opened.
            let fifo = d.join("pipe");
            let ok = std::process::Command::new("mkfifo").arg(&fifo).status();
            if ok.is_ok_and(|s| s.success()) {
                assert_eq!(file_signature(Some(&fifo), ""), None);
            }
        }
        assert_eq!(signature_name("JPEG"), Some("jpg"));
        assert_eq!(signature_name("tiff"), Some("tif"));
        assert_eq!(signature_name("dll"), Some("exe"));
        assert_eq!(signature_name("docx"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_plain_file_is_not_a_placeholder() {
        let p = std::env::temp_dir().join(format!("keel-query-plain-{}", std::process::id()));
        std::fs::write(&p, b"hello").unwrap();
        let m = std::fs::metadata(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(!placeholder(&m));
    }
}
