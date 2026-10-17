//! The pixel size and bits per pixel of an image, read from its header, for `width:`,
//! `height:`, `dimensions:`, `orientation:`, `bit-depth:` and `aspect-ratio:`: PNG, GIF, BMP,
//! JPEG and WebP.

use std::io::Read;
use std::path::Path;

/// At most this many first bytes are read: enough for a JPEG's EXIF and ICC segments.
const HEADER_MAX: u64 = 1 << 20;

/// What an image header gives: its size in pixels and its bits per pixel, when known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    pub w: u32,
    pub h: u32,
    pub bits: Option<u32>,
}

/// The width, height and bits per pixel of the image at `path` (the real OS path when there is one), with
/// the content functions' guards (folders, special files, unreadable files and cloud
/// placeholders give `None` and are never read). Only the header is read, so a large image
/// has no size limit, like `file-signature:`. Anything not a known image gives `None`.
// shortcut: EXIF orientation is not applied (the stored size is reported), upgrade if users
// expect rotated sizes.
pub(crate) fn image_info(os_path: Option<&Path>, path: &str) -> Option<ImageInfo> {
    info_of(crate::text::open_file(os_path, path, u64::MAX)?)
}

/// [`image_info`] over any reader.
fn info_of(r: impl Read) -> Option<ImageInfo> {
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
    let byte = |i: usize| b.get(i).copied().map(u32::from);
    let info = |w: u32, h: u32, bits: Option<u32>| Some(ImageInfo { w, h, bits });
    if b.starts_with(b"\x89PNG\r\n\x1A\n") {
        (b.get(12..16)? == b"IHDR").then_some(())?;
        let channels = byte(25).and_then(|t| match t {
            0 | 3 => Some(1),
            2 => Some(3),
            4 => Some(2),
            6 => Some(4),
            _ => None,
        });
        return info(
            be32(16)?,
            be32(20)?,
            byte(24).zip(channels).map(|(d, c)| d * c),
        );
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        let bits = byte(10).map(|p| (p & 0x07) + 1);
        return info(le16(6)?.into(), le16(8)?.into(), bits);
    }
    if b.starts_with(b"BM") {
        return match le32(14)? {
            12 => info(le16(18)?.into(), le16(20)?.into(), le16(24).map(u32::from)),
            n if n >= 40 => {
                let (w, h) = (le32(18)? as i32, le32(22)? as i32);
                info(w.unsigned_abs(), h.unsigned_abs(), le16(28).map(u32::from))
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
                    let bits = byte(i + 2).zip(byte(i + 7)).map(|(p, n)| p * n);
                    return info(be16(i + 5)?.into(), be16(i + 3)?.into(), bits);
                }
                _ => i += usize::from(be16(i)?),
            }
        }
    }
    if b.starts_with(b"RIFF") && b.get(8..12)? == b"WEBP" {
        return match b.get(12..16)? {
            b"VP8 " => {
                (b.get(23..26)? == b"\x9D\x01\x2A").then_some(())?;
                info(
                    (le16(26)? & 0x3FFF).into(),
                    (le16(28)? & 0x3FFF).into(),
                    Some(24),
                )
            }
            b"VP8L" => {
                (*b.get(20)? == 0x2F).then_some(())?;
                let v = le32(21)?;
                let bits = if v & (1 << 28) != 0 { 32 } else { 24 };
                info(1 + (v & 0x3FFF), 1 + ((v >> 14) & 0x3FFF), Some(bits))
            }
            b"VP8X" => {
                let bits = if *b.get(20)? & 0x10 != 0 { 32 } else { 24 };
                info(1 + le24(24)?, 1 + le24(27)?, Some(bits))
            }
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

    fn size_of(b: &[u8]) -> Option<(u32, u32)> {
        info_of(b).map(|i| (i.w, i.h))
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
    fn reads_bits_per_pixel_from_png_gif_bmp_jpeg_webp() {
        let bits = |b: &[u8]| info_of(b).and_then(|i| i.bits);
        let png_of = |depth: u8, color: u8| [png(1, 1), vec![depth, color]].concat();
        assert_eq!(bits(&png_of(8, 6)), Some(32));
        assert_eq!(bits(&png_of(8, 2)), Some(24));
        assert_eq!(bits(&png_of(8, 3)), Some(8));
        assert_eq!(bits(&png_of(16, 0)), Some(16));
        assert_eq!(bits(&png_of(8, 4)), Some(16));
        assert_eq!(bits(&png_of(8, 5)), None);
        assert_eq!(bits(&png(1, 1)), None);
        assert_eq!(info_of(&png(1, 1)[..]).map(|i| i.w), Some(1));
        assert_eq!(bits(b"GIF89a\x02\0\x05\0\x07"), Some(8));
        assert_eq!(bits(b"GIF89a\x02\0\x05\0\x80"), Some(1));
        let mut bmp = b"BM".to_vec();
        bmp.resize(14, 0);
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(640i32.to_le_bytes());
        bmp.extend(480i32.to_le_bytes());
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        assert_eq!(bits(&bmp), Some(24));
        let mut core = b"BM".to_vec();
        core.resize(14, 0);
        core.extend(12u32.to_le_bytes());
        core.extend(&[7, 0, 9, 0, 1, 0, 4, 0]);
        assert_eq!(bits(&core), Some(4));
        let mut jpg = b"\xFF\xD8".to_vec();
        jpg.extend(sof(1920, 1080));
        jpg.push(3);
        assert_eq!(bits(&jpg), Some(24));
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9D\x01\x2A".to_vec();
        vp8.extend(&[0x20, 0x03, 0x58, 0x02]);
        assert_eq!(bits(&vp8), Some(24));
        let vp8l = |alpha: u32| {
            let mut b = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2F".to_vec();
            b.extend((99u32 | (49 << 14) | (alpha << 28)).to_le_bytes());
            b
        };
        assert_eq!(bits(&vp8l(1)), Some(32));
        assert_eq!(bits(&vp8l(0)), Some(24));
        let vp8x = |flags: u8| {
            let mut b = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
            b.extend(&[flags, 0, 0, 0]);
            b.extend(&[0x7F, 0x07, 0x00, 0x37, 0x04, 0x00]);
            b
        };
        assert_eq!(bits(&vp8x(0x10)), Some(32));
        assert_eq!(bits(&vp8x(0)), Some(24));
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
