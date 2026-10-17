//! The pixel size of an image, read from its header, for `width:`, `height:`,
//! `dimensions:` and `orientation:`: PNG, GIF, BMP, JPEG and WebP.

use std::io::Read;
use std::path::Path;

/// At most this many first bytes are read: enough for a JPEG's EXIF and ICC segments.
const HEADER_MAX: u64 = 1 << 20;

/// The width and height of the image at `path` (the real OS path when there is one), with
/// the content functions' guards (folders, special files, unreadable files and cloud
/// placeholders give `None` and are never read). Only the header is read, so a large image
/// has no size limit, like `file-signature:`. Anything not a known image gives `None`.
// shortcut: EXIF orientation is not applied (the stored size is reported), upgrade if users
// expect rotated sizes.
pub(crate) fn image_size(os_path: Option<&Path>, path: &str) -> Option<(u32, u32)> {
    size_of(crate::text::open_file(os_path, path, u64::MAX)?)
}

/// [`image_size`] over any reader.
fn size_of(r: impl Read) -> Option<(u32, u32)> {
    let mut b = Vec::new();
    r.take(HEADER_MAX).read_to_end(&mut b).ok()?;
    let be16 = |i: usize| Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?));
    let le16 = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?));
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le32 = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le24 = |i: usize| {
        let s = b.get(i..i + 3)?;
        Some(u32::from(s[0]) | u32::from(s[1]) << 8 | u32::from(s[2]) << 16)
    };
    if b.starts_with(b"\x89PNG\r\n\x1A\n") {
        return (b.get(12..16)? == b"IHDR").then_some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some((le16(6)?.into(), le16(8)?.into()));
    }
    if b.starts_with(b"BM") {
        return match le32(14)? {
            12 => Some((le16(18)?.into(), le16(20)?.into())),
            n if n >= 40 => {
                let (w, h) = (le32(18)? as i32, le32(22)? as i32);
                Some((w.unsigned_abs(), h.unsigned_abs()))
            }
            _ => None,
        };
    }
    if b.starts_with(b"\xFF\xD8") {
        let mut i = 2;
        loop {
            while *b.get(i)? != 0xFF {
                i += 1;
            }
            while *b.get(i)? == 0xFF {
                i += 1;
            }
            let m = b[i];
            i += 1;
            match m {
                0x01 | 0xD0..=0xD8 => continue,
                0xD9 | 0xDA => return None,
                0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => {
                    return Some((be16(i + 5)?.into(), be16(i + 3)?.into()));
                }
                _ => i += usize::from(be16(i)?),
            }
        }
    }
    if b.starts_with(b"RIFF") && b.get(8..12)? == b"WEBP" {
        return match b.get(12..16)? {
            b"VP8 " => {
                (b.get(23..26)? == b"\x9D\x01\x2A").then_some(())?;
                Some(((le16(26)? & 0x3FFF).into(), (le16(28)? & 0x3FFF).into()))
            }
            b"VP8L" => {
                (*b.get(20)? == 0x2F).then_some(())?;
                let v = le32(21)?;
                Some((1 + (v & 0x3FFF), 1 + ((v >> 14) & 0x3FFF)))
            }
            b"VP8X" => Some((1 + le24(24)?, 1 + le24(27)?)),
            _ => None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b
    }

    fn sof(w: u16, h: u16) -> Vec<u8> {
        let mut b = vec![0xFF, 0xC2, 0, 17, 8];
        b.extend(h.to_be_bytes());
        b.extend(w.to_be_bytes());
        b
    }

    #[test]
    fn reads_png_gif_bmp_jpeg_webp_headers() {
        let at = |b: &[u8]| size_of(b);
        assert_eq!(at(&png(3, 2)), Some((3, 2)));
        assert_eq!(at(b"GIF89a\x02\0\x05\0"), Some((2, 5)));
        let mut bmp = b"BM".to_vec();
        bmp.resize(14, 0);
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(640i32.to_le_bytes());
        bmp.extend((-480i32).to_le_bytes());
        assert_eq!(at(&bmp), Some((640, 480)));
        let mut core = b"BM".to_vec();
        core.resize(14, 0);
        core.extend(12u32.to_le_bytes());
        core.extend(&[7, 0, 9, 0]);
        assert_eq!(at(&core), Some((7, 9)));
        let mut jpg = b"\xFF\xD8\xFF\xE0\0\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0".to_vec();
        jpg.extend(b"\xFF\xC4\0\x04\0\0"); // DHT is not a frame header
        jpg.extend(sof(1920, 1080));
        assert_eq!(at(&jpg), Some((1920, 1080)));
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9D\x01\x2A".to_vec();
        vp8.extend(&[0x20, 0x03, 0x58, 0x02]);
        assert_eq!(at(&vp8), Some((800, 600)));
        let mut vp8l = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2F".to_vec();
        vp8l.extend((99u32 | (49 << 14)).to_le_bytes());
        assert_eq!(at(&vp8l), Some((100, 50)));
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        vp8x.extend(&[0x7F, 0x07, 0x00, 0x37, 0x04, 0x00]);
        assert_eq!(at(&vp8x), Some((1920, 1080)));
        // Truncated headers and other files.
        assert_eq!(at(&png(3, 2)[..20]), None);
        assert_eq!(at(b"GIF89a\x02"), None);
        assert_eq!(at(&jpg[..jpg.len() - 2]), None);
        assert_eq!(at(&vp8x[..28]), None);
        assert_eq!(at(b"\xFF\xD8\xFF\xDA\0\x02"), None);
        assert_eq!(at(b"hello world"), None);
        assert_eq!(at(b""), None);
    }

    #[test]
    fn a_jpeg_with_big_app_segments_finds_its_sof() {
        let mut jpg = b"\xFF\xD8".to_vec();
        for marker in [0xE1, 0xE2, 0xED] {
            jpg.extend([0xFF, marker, 0xFF, 0xFF]);
            jpg.extend(vec![0xAB; 0xFFFD]);
        }
        jpg.extend(b"\xFF\xFF"); // fill bytes before a marker
        jpg.extend(sof(4032, 3024));
        assert_eq!(size_of(&jpg[..]), Some((4032, 3024)));
        // A frame header past the read limit is not found.
        let mut far = b"\xFF\xD8".to_vec();
        while far.len() < HEADER_MAX as usize {
            far.extend([0xFF, 0xE1, 0xFF, 0xFF]);
            far.extend(vec![0; 0xFFFD]);
        }
        far.extend(sof(1, 1));
        assert_eq!(size_of(&far[..]), None);
    }
}
