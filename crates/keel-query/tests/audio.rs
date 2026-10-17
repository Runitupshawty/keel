//! Audio tag functions (`artist:`, `album:`, `title:`, `track:`, `year:`, ...) read MP3 (ID3)
//! and FLAC (Vorbis comment) tags from real files in a temporary folder.

use std::path::{Path, PathBuf};

use keel_query::{parse, DateProp, Options, Props};

struct Row {
    name: String,
    path: String,
    dir: bool,
}

impl Row {
    fn new(path: &Path) -> Self {
        Self {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            dir: path.is_dir(),
        }
    }
}

impl Props for Row {
    fn name(&self) -> &str {
        &self.name
    }
    fn path(&self) -> &str {
        &self.path
    }
    fn is_dir(&self) -> bool {
        self.dir
    }
    fn size(&self) -> Option<u64> {
        None
    }
    fn allocated(&self) -> Option<u64> {
        None
    }
    fn date(&self, _: DateProp) -> Option<i64> {
        None
    }
    fn attributes(&self) -> Option<u32> {
        None
    }
}

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("keel-query-audio-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> Row {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    Row::new(&p)
}

fn hit(query: &str, row: &Row) -> bool {
    parse(query, &Options::default())
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .matches(row)
}

/// The names of `rows` the query matches.
fn names<'a>(q: &str, rows: &[&'a Row]) -> Vec<&'a str> {
    rows.iter()
        .filter(|r| hit(q, r))
        .map(|r| r.name.as_str())
        .collect()
}

fn synchsafe(n: u32) -> [u8; 4] {
    [
        (n >> 21) as u8 & 0x7F,
        (n >> 14) as u8 & 0x7F,
        (n >> 7) as u8 & 0x7F,
        n as u8 & 0x7F,
    ]
}

/// An ID3v2 tag of version `ver` (3 or 4) with these frames.
fn id3(ver: u8, frames: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, data) in frames {
        body.extend(*id);
        let n = data.len() as u32;
        body.extend(if ver == 4 {
            synchsafe(n)
        } else {
            n.to_be_bytes()
        });
        body.extend([0, 0]);
        body.extend(*data);
    }
    body.extend([0; 16]); // padding
    let mut b = vec![b'I', b'D', b'3', ver, 0, 0];
    b.extend(synchsafe(body.len() as u32));
    b.extend(body);
    b.extend([0xFF, 0xFB, 0x90, 0x00]); // an MPEG frame
    b
}

/// A 128-byte ID3v1.1 tag after an MPEG frame.
fn id3v1(title: &str, artist: &str, year: &str, track: u8, genre: u8) -> Vec<u8> {
    let field = |s: &str, n: usize| {
        let mut v = s.as_bytes().to_vec();
        v.resize(n, 0);
        v
    };
    let mut b = vec![0xFF, 0xFB, 0x90, 0x00];
    b.extend(b"TAG");
    b.extend(field(title, 30));
    b.extend(field(artist, 30));
    b.extend(field("", 30));
    b.extend(field(year, 4));
    b.extend(field("", 28));
    b.extend([0, track, genre]);
    b
}

/// A FLAC file: STREAMINFO, then a VORBIS_COMMENT block with these fields.
fn flac(fields: &[&str]) -> Vec<u8> {
    let mut vc = Vec::new();
    vc.extend(4u32.to_le_bytes());
    vc.extend(b"keel");
    vc.extend((fields.len() as u32).to_le_bytes());
    for f in fields {
        vc.extend((f.len() as u32).to_le_bytes());
        vc.extend(f.as_bytes());
    }
    let mut b = b"fLaC\x00\x00\x00\x22".to_vec();
    b.extend([0; 0x22]);
    b.push(0x84);
    b.extend(&(vc.len() as u32).to_be_bytes()[1..]);
    b.extend(vc);
    b.extend([0xFF, 0xF8]); // audio frames follow
    b
}

#[test]
fn artist_and_title_read_id3v23() {
    let d = dir("v23");
    let a = file(
        &d,
        "a.mp3",
        &id3(
            3,
            &[
                (b"TIT2", b"\0Hey Jude\0"),
                (b"TPE1", b"\0The Beatles"),
                (b"TPE2", b"\x01\xFF\xFEV\0a\0r\0"), // UTF-16 with a BOM
                (b"TALB", b"\0Hey Jude"),
                (b"TCON", b"\0(17)"),
                (b"COMM", b"\0eng\0A classic"),
            ],
        ),
    );
    let b = file(&d, "b.mp3", &id3(3, &[(b"TPE1", b"\0Queen")]));
    let rows = [&a, &b];
    assert_eq!(names("artist:beatles", &rows), ["a.mp3"]);
    assert_eq!(names("artist:", &rows), ["a.mp3", "b.mp3"]);
    assert_eq!(names("title:jude", &rows), ["a.mp3"]);
    assert_eq!(names("title:", &rows), ["a.mp3"]);
    assert_eq!(names("case:title:jude", &rows), Vec::<&str>::new());
    assert_eq!(names("title:=hey", &rows), Vec::<&str>::new());
    assert_eq!(names("title:hey*", &rows), ["a.mp3"]);
    assert_eq!(names("album-artist:var", &rows), ["a.mp3"]);
    assert_eq!(names("album:jude", &rows), ["a.mp3"]);
    assert_eq!(names("genre:rock", &rows), ["a.mp3"]);
    assert_eq!(names("comment:classic", &rows), ["a.mp3"]);
    assert_eq!(names("artist:!=queen", &rows), ["a.mp3"]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn id3v24_utf8_and_multiple_values() {
    let d = dir("v24");
    let a = file(
        &d,
        "a.mp3",
        &id3(
            4,
            &[
                (b"TPE1", "\x03Beyoncé\0Jay-Z\0".as_bytes()),
                (b"TCON", b"\x0313\0Soul"),
                (b"TDRC", b"\x032003-06-24"),
                (b"TIT2", b"\x02\0C\0r\0a\0z\0y"), // UTF-16BE
            ],
        ),
    );
    let rows = [&a];
    assert_eq!(names("artist:beyonce", &rows), ["a.mp3"]);
    assert_eq!(
        names("diacritics:artist:beyonce", &rows),
        Vec::<&str>::new()
    );
    assert_eq!(names("artist:jay-z", &rows), ["a.mp3"]);
    assert_eq!(names("artist:\"é; Jay\"", &rows), ["a.mp3"]);
    assert_eq!(names("genre:pop", &rows), ["a.mp3"]);
    assert_eq!(names("genre:soul", &rows), ["a.mp3"]);
    assert_eq!(names("year:2003", &rows), ["a.mp3"]);
    assert_eq!(names("title:crazy", &rows), ["a.mp3"]);
    // A frame unsynchronised at frame level is skipped, not misread.
    let mut b = id3(4, &[(b"TIT2", b"\x03Song")]);
    b[19] = 0x02;
    let b = file(&d, "b.mp3", &b);
    assert!(!hit("title:", &b));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn id3v1_fallback_and_track_byte() {
    let d = dir("v1");
    let a = file(&d, "a.mp3", &id3v1("Old Song", "Elvis", "1957", 7, 78));
    let mut both = id3(3, &[(b"TIT2", b"\0New Title")]);
    both.extend(&id3v1("Old Title", "Fallback", "1999", 2, 255)[4..]);
    let b = file(&d, "b.mp3", &both);
    let rows = [&a, &b];
    assert_eq!(names("title:song", &rows), ["a.mp3"]);
    assert_eq!(names("title:new", &rows), ["b.mp3"]);
    assert_eq!(names("title:old", &rows), ["a.mp3"]);
    assert_eq!(names("artist:fallback", &rows), ["b.mp3"]);
    assert_eq!(names("track:7", &rows), ["a.mp3"]);
    assert_eq!(names("track:2", &rows), ["b.mp3"]);
    assert_eq!(names("genre:rock", &rows), ["a.mp3"]);
    assert_eq!(names("genre:", &rows), ["a.mp3"]);
    assert_eq!(names("year:<1960", &rows), ["a.mp3"]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn flac_vorbis_comment_tags() {
    let d = dir("flac");
    let a = file(
        &d,
        "a.flac",
        &flac(&[
            "artist=Miles Davis",
            "ARTIST=John Coltrane",
            "ALBUMARTIST=Miles Davis Quintet",
            "Album=Kind of Blue",
            "TITLE=So What",
            "GENRE=Jazz",
            "TRACKNUMBER=1/5",
            "DATE=1959-08-17",
            "DESCRIPTION=Modal",
        ]),
    );
    let rows = [&a];
    assert_eq!(names("artist:coltrane", &rows), ["a.flac"]);
    assert_eq!(names("artist:davis", &rows), ["a.flac"]);
    assert_eq!(names("album-artist:quintet", &rows), ["a.flac"]);
    assert_eq!(names("album:blue", &rows), ["a.flac"]);
    assert_eq!(names("title:\"so what\"", &rows), ["a.flac"]);
    assert_eq!(names("genre:jazz", &rows), ["a.flac"]);
    assert_eq!(names("track:1", &rows), ["a.flac"]);
    assert_eq!(names("year:1959", &rows), ["a.flac"]);
    assert_eq!(names("comment:modal", &rows), ["a.flac"]);
    assert_eq!(names("genre:rock", &rows), Vec::<&str>::new());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn track_and_year_compare_as_numbers() {
    let d = dir("numbers");
    let rows: Vec<Row> = [
        ("a.mp3", "3/12", "1995"),
        ("b.mp3", "10", "1989"),
        ("c.mp3", "4", "2001"),
    ]
    .iter()
    .map(|(n, track, year)| {
        let t = format!("\0{track}");
        let y = format!("\0{year}");
        file(
            &d,
            n,
            &id3(3, &[(b"TRCK", t.as_bytes()), (b"TYER", y.as_bytes())]),
        )
    })
    .collect();
    let rows: Vec<&Row> = rows.iter().collect();
    assert_eq!(names("track:<5", &rows), ["a.mp3", "c.mp3"]);
    assert_eq!(names("track:>=10", &rows), ["b.mp3"]);
    assert_eq!(names("track:3..4", &rows), ["a.mp3", "c.mp3"]);
    assert_eq!(names("year:1990..1999", &rows), ["a.mp3"]);
    assert_eq!(names("year:>2000", &rows), ["c.mp3"]);
    assert_eq!(names("year:!=1989", &rows), ["a.mp3", "c.mp3"]);
    assert_eq!(names("track:", &rows), ["a.mp3", "b.mp3", "c.mp3"]);
    assert!(parse("track:many", &Options::default()).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn non_audio_and_folders_never_match() {
    let d = dir("other");
    let txt = file(&d, "a.txt", b"artist: The Beatles\ntitle: Hey Jude\n");
    // An ID3v1-looking tail on a file that is not an MP3.
    let mut tail = b"plain text ".to_vec();
    tail.extend(&id3v1("Fake", "Fake", "2000", 1, 1)[4..]);
    let fake = file(&d, "b.bin", &tail);
    let none = file(&d, "c.mp3", &id3(3, &[(b"TXXX", b"\0x\0y")]));
    let folder = Row::new(&d);
    let rows = [&txt, &fake, &none, &folder];
    for q in [
        "artist:",
        "title:",
        "album:",
        "album-artist:",
        "genre:",
        "comment:",
        "track:",
        "year:",
        "artist:!=x",
        "track:!=1",
        "title:fake",
    ] {
        assert_eq!(names(q, &rows), Vec::<&str>::new(), "{q}");
    }
    for q in ["artist:x", "year:2000", "track:<5"] {
        assert!(parse(q, &Options::default()).unwrap().reads_files(), "{q}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn malformed_tags_never_panic() {
    let d = dir("malformed");
    let mut seeds = vec![
        id3(
            3,
            &[
                (b"TIT2", b"\x01\xFF\xFEA\0"),
                (b"COMM", b"\x01eng\xFF\xFE\0\0"),
            ],
        ),
        id3(4, &[(b"TPE1", b"\x03x")]),
        flac(&["ARTIST=x", "DATE=19"]),
        id3v1("t", "a", "1", 1, 200),
    ];
    // Lengths that pass the data: a huge frame, a huge FLAC block, a huge field count.
    let mut big = id3(3, &[(b"TIT2", b"\0x")]);
    big[14..18].copy_from_slice(&u32::MAX.to_be_bytes());
    seeds.push(big);
    let mut fl = flac(&["ARTIST=x"]);
    fl[0x2B..0x2E].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    seeds.push(fl);
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let p = d.join("x.mp3");
    let probe = |b: &[u8]| {
        std::fs::write(&p, b).unwrap();
        let row = Row::new(&p);
        for q in [
            "artist:x", "title:", "track:>0", "year:", "comment:", "genre:",
        ] {
            let _ = hit(q, &row);
        }
    };
    for s in &seeds {
        for n in (0..=s.len()).step_by(7) {
            probe(&s[..n]);
        }
        for _ in 0..40 {
            let mut b = s.clone();
            for _ in 0..1 + rnd() % 6 {
                let i = (rnd() % b.len() as u64) as usize;
                b[i] = rnd() as u8;
            }
            probe(&b);
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}
