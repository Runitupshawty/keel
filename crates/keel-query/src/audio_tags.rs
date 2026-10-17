//! The tags of an MP3 (ID3v2 and ID3v1) or FLAC (Vorbis comment) file, read from its headers,
//! for `artist:`, `album-artist:`, `album:`, `title:`, `genre:`, `comment:`, `track:` and
//! `year:`.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::functions::AudioProp;

/// At most this many bytes of an ID3v2 tag or of FLAC metadata are read.
const TAG_MAX: u64 = 1 << 20;

/// The tags a file gives; each is `None` when the file does not have it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AudioTags {
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    pub genre: Option<String>,
    pub comment: Option<String>,
    pub track: Option<u32>,
    pub year: Option<u32>,
}

impl AudioTags {
    /// A text tag's value (`None` for `track:` and `year:`).
    pub fn text(&self, p: AudioProp) -> Option<&str> {
        match p {
            AudioProp::Artist => self.artist.as_deref(),
            AudioProp::AlbumArtist => self.album_artist.as_deref(),
            AudioProp::Album => self.album.as_deref(),
            AudioProp::Title => self.title.as_deref(),
            AudioProp::Genre => self.genre.as_deref(),
            AudioProp::Comment => self.comment.as_deref(),
            AudioProp::Track | AudioProp::Year => None,
        }
    }

    /// A number tag's value (`None` for the text tags).
    pub fn num(&self, p: AudioProp) -> Option<u32> {
        match p {
            AudioProp::Track => self.track,
            AudioProp::Year => self.year,
            _ => None,
        }
    }

    fn slot(&mut self, p: AudioProp) -> &mut Option<String> {
        match p {
            AudioProp::Artist => &mut self.artist,
            AudioProp::AlbumArtist => &mut self.album_artist,
            AudioProp::Album => &mut self.album,
            AudioProp::Title => &mut self.title,
            AudioProp::Genre => &mut self.genre,
            _ => &mut self.comment,
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The tags of the file at `path` (the real OS path when there is one), with the content
/// functions' guards (folders, special files, unreadable files and cloud placeholders give
/// `None` and are never read). Only the headers are read, so there is no size limit. Anything
/// not an MP3 or FLAC with tags gives `None`.
pub(crate) fn audio_tags(os_path: Option<&Path>, path: &str) -> Option<AudioTags> {
    tags_of(crate::text::open_file(os_path, path, u64::MAX)?)
}

/// Up to `n` bytes from `r`.
fn read_n(r: &mut impl Read, n: u64) -> Option<Vec<u8>> {
    let mut b = Vec::new();
    r.take(n).read_to_end(&mut b).ok()?;
    Some(b)
}

/// [`audio_tags`] over any reader.
fn tags_of(mut r: impl Read + Seek) -> Option<AudioTags> {
    let head = read_n(&mut r, 10)?;
    let mut t = AudioTags::default();
    if head.starts_with(b"fLaC") {
        flac(&mut r, &mut t);
    } else {
        let id3 = head.starts_with(b"ID3");
        // An MPEG frame sync: an MP3 without an ID3v2 tag.
        let mpeg = head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0;
        if !id3 && !mpeg {
            return None;
        }
        if id3 {
            id3v2(&head, &mut r, &mut t);
        }
        id3v1(&mut r, &mut t);
    }
    (!t.is_empty()).then_some(t)
}

/// A synchsafe 28-bit integer (7 bits per byte), `None` when a byte has its top bit set.
fn synchsafe(b: &[u8]) -> Option<u32> {
    b.iter()
        .try_fold(0u32, |n, &x| (x < 0x80).then_some(n << 7 | u32::from(x)))
}

/// The ID3v2 tag after the 10-byte header `head`. Unsynchronised tags or frames, compressed
/// and encrypted frames are skipped rather than misread.
fn id3v2(head: &[u8], r: &mut impl Read, t: &mut AudioTags) -> Option<()> {
    let (ver, flags) = (*head.get(3)?, *head.get(5)?);
    let size = synchsafe(head.get(6..10)?)?;
    // 0x80: the whole tag is unsynchronised; 0x40 in v2.2: compressed.
    if !(2..=4).contains(&ver) || flags & 0x80 != 0 || (ver == 2 && flags & 0x40 != 0) {
        return None;
    }
    let b = read_n(r, u64::from(size).min(TAG_MAX))?;
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let mut i = 0usize;
    if ver >= 3 && flags & 0x40 != 0 {
        i = match ver {
            3 => 4 + be32(0)? as usize,
            _ => synchsafe(b.get(0..4)?)? as usize,
        };
    }
    let (id_len, hdr_len) = if ver == 2 { (3, 6) } else { (4, 10) };
    let mut plain_comment = false;
    while let Some(h) = b.get(i..i + hdr_len) {
        if h[0] == 0 {
            break; // padding
        }
        let len = match ver {
            2 => u32::from_be_bytes([0, h[3], h[4], h[5]]),
            3 => u32::from_be_bytes(h[4..8].try_into().ok()?),
            _ => synchsafe(&h[4..8])?,
        } as usize;
        let start = i + hdr_len;
        let end = start.checked_add(len)?;
        let Some(body) = b.get(start..end) else {
            break;
        };
        i = end;
        // v2.3: compression, encryption, grouping; v2.4: grouping, compression, encryption,
        // unsynchronisation, data length.
        let skip = match ver {
            3 => h[9] & 0xE0 != 0,
            4 => h[9] & 0x4F != 0,
            _ => false,
        };
        let (Some((&enc, text)), false) = (body.split_first(), skip) else {
            continue;
        };
        let prop = match &h[..id_len] {
            b"TIT2" | b"TT2" => AudioProp::Title,
            b"TPE1" | b"TP1" => AudioProp::Artist,
            b"TPE2" | b"TP2" => AudioProp::AlbumArtist,
            b"TALB" | b"TAL" => AudioProp::Album,
            b"TCON" | b"TCO" => AudioProp::Genre,
            b"TRCK" | b"TRK" => AudioProp::Track,
            b"TYER" | b"TYE" | b"TDRC" => AudioProp::Year,
            b"COMM" | b"COM" => AudioProp::Comment,
            _ => continue,
        };
        if prop == AudioProp::Comment {
            // Language, then a terminated description: a comment without one wins.
            let Some(rest) = text.get(3..) else { continue };
            let (desc, rest) = split_term(enc, rest);
            let plain = desc.is_empty();
            if t.comment.is_none() || (plain && !plain_comment) {
                t.comment = join(decode(enc, rest));
                plain_comment |= plain;
            }
            continue;
        }
        let values = decode(enc, text);
        set(t, prop, values);
    }
    Some(())
}

/// Stores `values` in the tag for `prop`, unless it is already set.
fn set(t: &mut AudioTags, prop: AudioProp, values: Vec<String>) {
    match prop {
        AudioProp::Track if t.track.is_none() => t.track = values.first().and_then(|v| track(v)),
        AudioProp::Year if t.year.is_none() => t.year = values.first().and_then(|v| year(v)),
        AudioProp::Track | AudioProp::Year => {}
        _ => {
            let values = if prop == AudioProp::Genre {
                values.iter().map(|v| genre_ref(v)).collect()
            } else {
                values
            };
            let slot = t.slot(prop);
            if slot.is_none() {
                *slot = join(values);
            }
        }
    }
}

/// Non-empty values joined with `; `.
fn join(values: Vec<String>) -> Option<String> {
    let v: Vec<String> = values.into_iter().filter(|v| !v.is_empty()).collect();
    (!v.is_empty()).then(|| v.join("; "))
}

/// The leading number of `3/12`.
fn track(v: &str) -> Option<u32> {
    let d: String = v.trim().chars().take_while(char::is_ascii_digit).collect();
    d.parse().ok()
}

/// The year in the first 4 characters (`1995`, `1995-05-01`).
fn year(v: &str) -> Option<u32> {
    let y = v.trim().get(..4)?;
    y.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| y.parse().ok())?
}

/// ID3v1 genres 0 to 79.
const GENRES: [&str; 80] = [
    "Blues",
    "Classic Rock",
    "Country",
    "Dance",
    "Disco",
    "Funk",
    "Grunge",
    "Hip-Hop",
    "Jazz",
    "Metal",
    "New Age",
    "Oldies",
    "Other",
    "Pop",
    "R&B",
    "Rap",
    "Reggae",
    "Rock",
    "Techno",
    "Industrial",
    "Alternative",
    "Ska",
    "Death Metal",
    "Pranks",
    "Soundtrack",
    "Euro-Techno",
    "Ambient",
    "Trip-Hop",
    "Vocal",
    "Jazz+Funk",
    "Fusion",
    "Trance",
    "Classical",
    "Instrumental",
    "Acid",
    "House",
    "Game",
    "Sound Clip",
    "Gospel",
    "Noise",
    "AlternRock",
    "Bass",
    "Soul",
    "Punk",
    "Space",
    "Meditative",
    "Instrumental Pop",
    "Instrumental Rock",
    "Ethnic",
    "Gothic",
    "Darkwave",
    "Techno-Industrial",
    "Electronic",
    "Pop-Folk",
    "Eurodance",
    "Dream",
    "Southern Rock",
    "Comedy",
    "Cult",
    "Gangsta",
    "Top 40",
    "Christian Rap",
    "Pop/Funk",
    "Jungle",
    "Native American",
    "Cabaret",
    "New Wave",
    "Psychedelic",
    "Rave",
    "Showtunes",
    "Trailer",
    "Lo-Fi",
    "Tribal",
    "Acid Punk",
    "Acid Jazz",
    "Polka",
    "Retro",
    "Musical",
    "Rock & Roll",
    "Hard Rock",
];

/// A TCON value: `13` or `(13)` is the ID3v1 genre's name, `(13)Pop` its refinement; any other
/// text is kept.
fn genre_ref(v: &str) -> String {
    let name = |n: &str| {
        n.parse::<usize>()
            .ok()
            .and_then(|i| GENRES.get(i))
            .map(|g| g.to_string())
    };
    if let Some(g) = name(v) {
        return g;
    }
    if let Some((n, rest)) = v.strip_prefix('(').and_then(|r| r.split_once(')')) {
        if !rest.is_empty() {
            return rest.to_string();
        }
        if let Some(g) = name(n) {
            return g;
        }
    }
    v.to_string()
}

/// Splits ID3 text at its first terminator: a NUL byte, or two aligned ones for UTF-16.
fn split_term(enc: u8, b: &[u8]) -> (&[u8], &[u8]) {
    let at = if matches!(enc, 1 | 2) {
        (0..b.len() / 2)
            .map(|k| k * 2)
            .find(|&k| b[k] == 0 && b[k + 1] == 0)
    } else {
        b.iter().position(|&x| x == 0)
    };
    match at {
        Some(k) => (&b[..k], &b[k + if matches!(enc, 1 | 2) { 2 } else { 1 }..]),
        None => (b, &[]),
    }
}

/// ID3 text in encoding `enc` (0 Latin-1, 1 UTF-16 with BOM, 2 UTF-16BE, 3 UTF-8), split at
/// its NUL separators; trailing NULs give no value.
fn decode(enc: u8, mut b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut le = false;
    while !b.is_empty() {
        let (v, rest) = split_term(enc, b);
        out.push(match enc {
            0 => v.iter().map(|&c| char::from(c)).collect(),
            1 | 2 => {
                let mut v = v;
                match v.get(..2) {
                    Some([0xFF, 0xFE]) => (le, v) = (true, &v[2..]),
                    Some([0xFE, 0xFF]) => (le, v) = (false, &v[2..]),
                    _ => {}
                }
                let units: Vec<u16> = v
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&p| {
                        if enc == 1 && le {
                            u16::from_le_bytes(p)
                        } else {
                            u16::from_be_bytes(p)
                        }
                    })
                    .collect();
                String::from_utf16_lossy(&units)
            }
            _ => String::from_utf8_lossy(v).into_owned(),
        });
        b = rest;
    }
    out
}

/// The ID3v1 tag in the last 128 bytes fills the tags ID3v2 did not give (ID3v1.1: a track
/// byte at the end of the comment).
fn id3v1(r: &mut (impl Read + Seek), t: &mut AudioTags) -> Option<()> {
    let len = r.seek(SeekFrom::End(0)).ok()?;
    if len < 128 {
        return None;
    }
    r.seek(SeekFrom::Start(len - 128)).ok()?;
    let b = read_n(r, 128)?;
    if b.len() != 128 || !b.starts_with(b"TAG") {
        return None;
    }
    let text = |s: &[u8]| -> Vec<String> {
        let s = s.split(|&c| c == 0).next().unwrap_or(&[]);
        vec![s
            .iter()
            .map(|&c| char::from(c))
            .collect::<String>()
            .trim_end()
            .to_string()]
    };
    set(t, AudioProp::Title, text(&b[3..33]));
    set(t, AudioProp::Artist, text(&b[33..63]));
    set(t, AudioProp::Album, text(&b[63..93]));
    set(t, AudioProp::Year, text(&b[93..97]));
    let v11 = b[125] == 0 && b[126] != 0;
    if t.comment.is_none() {
        t.comment = join(text(&b[97..if v11 { 125 } else { 127 }]));
    }
    if v11 && t.track.is_none() {
        t.track = Some(u32::from(b[126]));
    }
    if t.genre.is_none() {
        t.genre = GENRES.get(usize::from(b[127])).map(|g| g.to_string());
    }
    Some(())
}

/// FLAC metadata blocks after `fLaC`: the VORBIS_COMMENT block's fields. A block that passes
/// the read cap or the end of the file stops the walk.
fn flac(r: &mut (impl Read + Seek), t: &mut AudioTags) -> Option<()> {
    let file_len = r.seek(SeekFrom::End(0)).ok()?;
    let mut pos = r.seek(SeekFrom::Start(4)).ok()?;
    for _ in 0..256 {
        let h = read_n(r, 4)?;
        let [flags, a, b, c] = <[u8; 4]>::try_from(h).ok()?;
        let len = u64::from(u32::from_be_bytes([0, a, b, c]));
        pos += 4;
        if pos + len > file_len {
            return None;
        }
        if flags & 0x7F == 4 {
            if len > TAG_MAX {
                return None;
            }
            vorbis(&read_n(r, len)?, t);
            return Some(());
        }
        pos = r.seek(SeekFrom::Start(pos + len)).ok()?;
        if flags & 0x80 != 0 {
            break;
        }
    }
    None
}

/// A Vorbis comment block: vendor string, then `KEY=value` fields, lengths little-endian.
fn vorbis(b: &[u8], t: &mut AudioTags) -> Option<()> {
    let le32 = |i: usize| -> Option<usize> {
        Some(u32::from_le_bytes(b.get(i..i.checked_add(4)?)?.try_into().ok()?) as usize)
    };
    let mut i = 4usize.checked_add(le32(0)?)?;
    let count = le32(i)?;
    i += 4;
    for _ in 0..count {
        let len = le32(i)?;
        let field = b.get(i + 4..(i + 4).checked_add(len)?)?;
        i += 4 + len;
        let field = String::from_utf8_lossy(field);
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        let prop = match key.to_ascii_uppercase().as_str() {
            "ARTIST" => AudioProp::Artist,
            "ALBUMARTIST" => AudioProp::AlbumArtist,
            "ALBUM" => AudioProp::Album,
            "TITLE" => AudioProp::Title,
            "GENRE" => AudioProp::Genre,
            "TRACKNUMBER" => AudioProp::Track,
            "DATE" => AudioProp::Year,
            "COMMENT" | "DESCRIPTION" => AudioProp::Comment,
            _ => continue,
        };
        match prop {
            AudioProp::Track if t.track.is_none() => t.track = track(value),
            AudioProp::Year if t.year.is_none() => t.year = year(value),
            AudioProp::Track | AudioProp::Year => {}
            _ if value.is_empty() => {}
            _ => {
                // A field given more than once (two ARTIST fields) keeps every value.
                let slot = t.slot(prop);
                *slot = Some(match slot.take() {
                    Some(s) => format!("{s}; {value}"),
                    None => value.to_string(),
                });
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn tags(b: &[u8]) -> Option<AudioTags> {
        tags_of(Cursor::new(b))
    }

    fn frame(id: &[u8], body: &[u8]) -> Vec<u8> {
        [id, &(body.len() as u32).to_be_bytes()[..], &[0, 0], body].concat()
    }

    fn id3v23(frames: &[u8]) -> Vec<u8> {
        let n = frames.len() as u32;
        let size = [
            (n >> 21) as u8 & 0x7F,
            (n >> 14) as u8 & 0x7F,
            (n >> 7) as u8 & 0x7F,
            n as u8 & 0x7F,
        ];
        [&b"ID3\x03\x00\x00"[..], &size, frames].concat()
    }

    #[test]
    fn reads_v23_frames_genres_and_comments() {
        let mut frames = frame(b"TIT2", b"\0Song\0");
        frames.extend(frame(b"TCON", b"\0(17)"));
        frames.extend(frame(b"TRCK", b"\x003/12"));
        frames.extend(frame(b"COMM", b"\0engiTunNORM\0 000"));
        frames.extend(frame(b"COMM", b"\0eng\0Nice"));
        frames.extend(frame(b"TYER", b"\x001995"));
        // UTF-16 with a BOM.
        frames.extend(frame(b"TPE1", b"\x01\xFF\xFEA\0b\0\0\0"));
        let t = tags(&id3v23(&frames)).unwrap();
        assert_eq!(t.title.as_deref(), Some("Song"));
        assert_eq!(t.genre.as_deref(), Some("Rock"));
        assert_eq!(t.track, Some(3));
        assert_eq!(t.year, Some(1995));
        assert_eq!(t.comment.as_deref(), Some("Nice"));
        assert_eq!(t.artist.as_deref(), Some("Ab"));
        assert_eq!(genre_ref("13"), "Pop");
        assert_eq!(genre_ref("(4)Eurodisco"), "Eurodisco");
        assert_eq!(genre_ref("(200)"), "(200)");
    }

    #[test]
    fn unsynchronised_tags_are_refused() {
        let mut b = id3v23(&frame(b"TIT2", b"\0Song"));
        b[5] = 0x80;
        assert_eq!(tags(&b), None);
    }

    /// Truncated and randomly corrupted headers give `None` or partial tags, never a panic.
    #[test]
    fn malformed_input_never_panics() {
        let mut frames = frame(b"TIT2", b"\x01\xFE\xFF\0S");
        frames.extend(frame(b"COMM", b"\x02eng\0\0\0x"));
        let mut seeds = vec![id3v23(&frames)];
        let mut fl = b"fLaC\x84\0\0\x20".to_vec();
        fl.extend(3u32.to_le_bytes());
        fl.extend(b"abc");
        fl.extend(2u32.to_le_bytes());
        fl.extend(6u32.to_le_bytes());
        fl.extend(b"DATE=1");
        fl.extend(9u32.to_le_bytes());
        fl.extend(b"ARTIST=x\xFF");
        seeds.push(fl);
        let mut v1 = vec![0xFF, 0xFB];
        v1.extend(b"TAG");
        v1.resize(130, 0xFF);
        seeds.push(v1);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for s in &seeds {
            for n in 0..=s.len() {
                let _ = tags(&s[..n]);
            }
            for _ in 0..2000 {
                let mut b = s.clone();
                for _ in 0..1 + rnd() % 4 {
                    let i = (rnd() % b.len() as u64) as usize;
                    b[i] = rnd() as u8;
                }
                let _ = tags(&b);
            }
        }
    }
}
