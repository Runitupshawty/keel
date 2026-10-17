//! Local image conversion: new sibling files, never replacing an existing path.

use crate::a11y::Named as _;
use crate::i18n::tr;
use crate::keys::Action;
use anyhow::{Context, Result};
use image::codecs::avif::AvifEncoder;
use image::codecs::gif::GifEncoder;
use image::codecs::ico::{IcoEncoder, IcoFrame};
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::ExtendedColorType;
use keel_vfs::{Progress, VPath};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// `keel image convert --to` takes these names (`jpg` for JPEG too).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Png,
    #[value(alias = "jpg")]
    Jpeg,
    #[value(name = "webp")]
    WebP,
    Tiff,
    Bmp,
    Ico,
    Avif,
    Gif,
}

impl Format {
    fn encoding(self) -> image::ImageFormat {
        match self {
            Self::Png => image::ImageFormat::Png,
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::WebP => image::ImageFormat::WebP,
            Self::Tiff => image::ImageFormat::Tiff,
            Self::Bmp => image::ImageFormat::Bmp,
            Self::Ico => image::ImageFormat::Ico,
            Self::Avif => image::ImageFormat::Avif,
            Self::Gif => image::ImageFormat::Gif,
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
            Self::Tiff => "tiff",
            Self::Bmp => "bmp",
            Self::Ico => "ico",
            Self::Avif => "avif",
            Self::Gif => "gif",
        }
    }
}

/// JPEG and AVIF compression: a smaller file or a better picture. Other formats ignore it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum JpegQuality {
    Smaller,
    /// The image crate's own default, so these files match earlier conversions.
    #[default]
    Standard,
    Better,
}

impl JpegQuality {
    fn value(self) -> u8 {
        match self {
            Self::Smaller => 55,
            Self::Standard => 75,
            Self::Better => 90,
        }
    }

    fn avif_value(self) -> u8 {
        match self {
            Self::Smaller => 60,
            Self::Standard => 80,
            Self::Better => 90,
        }
    }

    fn label(self) -> &'static str {
        tr(match self {
            Self::Smaller => "image_convert.quality_smaller",
            Self::Standard => "image_convert.quality_standard",
            Self::Better => "image_convert.quality_better",
        })
    }
}

/// How to turn the picture: 90° clockwise, 90° counter-clockwise or 180°.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum Turn {
    #[default]
    #[value(skip)]
    None,
    Right,
    Left,
    #[value(name = "180")]
    Half,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum Flip {
    #[default]
    #[value(skip)]
    None,
    Horizontal,
    Vertical,
}

/// Turn first, then flip, as one orientation `apply_orientation` can do in place
/// (or with one copy for a quarter turn).
fn orientation(turn: Turn, flip: Flip) -> Orientation {
    match (turn, flip) {
        (Turn::None, Flip::None) => Orientation::NoTransforms,
        (Turn::None, Flip::Horizontal) | (Turn::Half, Flip::Vertical) => {
            Orientation::FlipHorizontal
        }
        (Turn::None, Flip::Vertical) | (Turn::Half, Flip::Horizontal) => Orientation::FlipVertical,
        (Turn::Right, Flip::None) => Orientation::Rotate90,
        (Turn::Left, Flip::None) => Orientation::Rotate270,
        (Turn::Half, Flip::None) => Orientation::Rotate180,
        // A vertical flip is a horizontal one plus a half turn.
        (Turn::Right, Flip::Horizontal) | (Turn::Left, Flip::Vertical) => {
            Orientation::Rotate90FlipH
        }
        (Turn::Left, Flip::Horizontal) | (Turn::Right, Flip::Vertical) => {
            Orientation::Rotate270FlipH
        }
    }
}

/// A centred cut to a shape. The shape's long side follows the picture's long side.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum Crop {
    #[default]
    #[value(skip)]
    None,
    Square,
    #[value(name = "4:3")]
    FourThree,
    #[value(name = "3:2")]
    ThreeTwo,
    #[value(name = "16:9")]
    SixteenNine,
}

impl Crop {
    fn label(self) -> &'static str {
        tr(match self {
            Self::None => "image_convert.crop_none",
            Self::Square => "image_convert.crop_square",
            Self::FourThree => "image_convert.crop_4_3",
            Self::ThreeTwo => "image_convert.crop_3_2",
            Self::SixteenNine => "image_convert.crop_16_9",
        })
    }
}

/// The largest centred `(x, y, width, height)` of `crop`'s shape inside a `w`x`h` picture,
/// or `None` when there is no crop or the picture is already that shape (within 1 pixel).
fn crop_rect(w: u32, h: u32, crop: Crop) -> Option<(u32, u32, u32, u32)> {
    let (long, short) = match crop {
        Crop::None => return None,
        Crop::Square => (1, 1),
        Crop::FourThree => (4, 3),
        Crop::ThreeTwo => (3, 2),
        Crop::SixteenNine => (16, 9),
    };
    let (rw, rh) = if w >= h { (long, short) } else { (short, long) };
    let (w64, h64) = (u64::from(w), u64::from(h));
    // Too wide keeps the full height; otherwise keep the full width. Rounded to the nearest pixel.
    let (cw, ch) = if w64 * rh > h64 * rw {
        (((h64 * rw * 2 + rh) / (rh * 2)) as u32, h)
    } else {
        (w, ((w64 * rh * 2 + rw) / (rw * 2)) as u32)
    };
    if w - cw <= 1 && h - ch <= 1 {
        return None;
    }
    Some(((w - cw) / 2, (h - ch) / 2, cw, ch))
}

pub fn supported(path: &VPath) -> bool {
    path.to_local_path().is_some_and(|p| {
        !keel_core::is_converted_photo(&p)
            && image::ImageFormat::from_path(p).is_ok_and(|f| f.reading_enabled())
    })
}

pub struct ConvertDialog {
    src: Vec<PathBuf>,
    format: Format,
    quality: JpegQuality,
    turn: Turn,
    flip: Flip,
    crop: Crop,
    black_and_white: bool,
    max: String,
    error: Option<String>,
}

impl ConvertDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            format: Format::Png,
            quality: JpegQuality::default(),
            turn: Turn::None,
            flip: Flip::None,
            crop: Crop::None,
            black_and_white: false,
            max: String::new(),
            error: None,
        }
    }

    fn action(&self) -> Result<Action> {
        let max = match self.max.trim() {
            "" => None,
            s => Some(
                s.parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| anyhow::anyhow!("{}", tr("image_convert.bad_max")))?,
            ),
        };
        Ok(Action::ConvertImages {
            src: self.src.clone(),
            format: self.format,
            quality: self.quality,
            turn: self.turn,
            flip: self.flip,
            max,
            crop: self.crop,
            black_and_white: self.black_and_white,
        })
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut ConvertDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("image_convert.title"));
    ui.label(
        tr("image_convert.convert_items").replace("{items}", &crate::i18n::items(d.src.len())),
    );
    ui.horizontal(|ui| {
        for (label, f) in [
            ("PNG", Format::Png),
            ("JPEG", Format::Jpeg),
            ("WebP", Format::WebP),
            (tr("image_convert.format_tiff"), Format::Tiff),
            (tr("image_convert.format_bmp"), Format::Bmp),
            (tr("image_convert.format_ico"), Format::Ico),
            (tr("image_convert.format_avif"), Format::Avif),
            (tr("image_convert.format_gif"), Format::Gif),
        ] {
            ui.radio_value(&mut d.format, f, label);
        }
    });
    if matches!(d.format, Format::Jpeg | Format::Avif) {
        ui.label(tr("image_convert.quality"))
            .on_hover_text(tr("image_convert.quality_hover"));
        ui.horizontal(|ui| {
            for q in [
                JpegQuality::Smaller,
                JpegQuality::Standard,
                JpegQuality::Better,
            ] {
                ui.radio_value(&mut d.quality, q, q.label());
            }
        });
    }
    ui.label(tr("image_convert.turn"));
    ui.horizontal(|ui| {
        for (key, t) in [
            ("image_convert.turn_none", Turn::None),
            ("image_convert.turn_right", Turn::Right),
            ("image_convert.turn_left", Turn::Left),
            ("image_convert.turn_half", Turn::Half),
        ] {
            ui.radio_value(&mut d.turn, t, tr(key));
        }
    });
    ui.horizontal(|ui| {
        for (key, f) in [
            ("image_convert.flip_none", Flip::None),
            ("image_convert.flip_horizontal", Flip::Horizontal),
            ("image_convert.flip_vertical", Flip::Vertical),
        ] {
            ui.radio_value(&mut d.flip, f, tr(key));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr("image_convert.crop"));
        for c in [
            Crop::None,
            Crop::Square,
            Crop::FourThree,
            Crop::ThreeTwo,
            Crop::SixteenNine,
        ] {
            ui.radio_value(&mut d.crop, c, c.label());
        }
    });
    ui.checkbox(&mut d.black_and_white, tr("image_convert.black_and_white"));
    ui.label(tr("image_convert.max"));
    ui.text_edit_singleline(&mut d.max)
        .named(tr("image_convert.max_name"));
    ui.weak(tr("image_convert.note"));
    if let Some(e) = &d.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button(tr("image_convert.convert"));
        crate::a11y::first_focus(&go);
        if go.clicked() {
            match d.action() {
                Ok(a) => out = Some(a),
                Err(e) => d.error = Some(e.to_string()),
            }
        }
        *cancel |= ui.button(tr("image_convert.cancel")).clicked();
    });
    out
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    src: &[PathBuf],
    format: Format,
    quality: JpegQuality,
    turn: Turn,
    flip: Flip,
    max: Option<u32>,
    crop: Crop,
    black_and_white: bool,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    anyhow::ensure!(max != Some(0), "maximum dimension must be positive");
    let mut written = Vec::new();
    let mut progress = Progress {
        total_items: src.len(),
        ..Progress::default()
    };
    for path in src {
        let check = || -> Result<()> {
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
            Ok(())
        };
        check()?;
        progress.current = tr("tool_jobs.reading").replace("{path}", &path.display().to_string());
        report(progress.clone());
        // Reuse the bounded, fuzzed decoder and bake orientation into the pixels before
        // dropping metadata and calculating the resized dimensions.
        anyhow::ensure!(
            supported(&VPath::local(path)),
            "{}",
            tr("tool_jobs.unsupported_image").replace("{path}", &path.display().to_string())
        );
        let mut decoded = keel_core::decode_image(path, u32::MAX).with_context(|| {
            tr("tool_jobs.decode_failed").replace("{path}", &path.display().to_string())
        })?;
        check()?;
        decoded.apply_orientation(orientation(turn, flip));
        if let Some((x, y, w, h)) = crop_rect(decoded.width(), decoded.height(), crop) {
            decoded = decoded.crop_imm(x, y, w, h);
        }
        if black_and_white {
            decoded = decoded.grayscale();
        }
        if let Some(max) = max {
            if decoded.width() > max || decoded.height() > max {
                progress.current =
                    tr("tool_jobs.resizing").replace("{path}", &path.display().to_string());
                report(progress.clone());
                decoded = decoded.resize(max, max, image::imageops::FilterType::Lanczos3);
            }
        }
        match (format, decoded.color()) {
            // JPEG has no transparency: lay see-through pixels on white, not their stored colour.
            (Format::Jpeg, color) if color.has_alpha() => {
                let rgba = decoded.to_rgba8();
                decoded = image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                    let [r, g, b, a] = rgba.get_pixel(x, y).0;
                    let a = u32::from(a);
                    image::Rgb(
                        [r, g, b].map(|c| ((u32::from(c) * a + 255 * (255 - a) + 127) / 255) as u8),
                    )
                })
                .into();
            }
            (Format::Jpeg, _) => decoded = decoded.to_rgb8().into(),
            // The PNG and TIFF encoders refuse float pixels (HDR, EXR).
            (Format::Png | Format::Tiff, image::ColorType::Rgba32F) => {
                decoded = decoded.to_rgba16().into()
            }
            (Format::Png | Format::Tiff, image::ColorType::Rgb32F) => {
                decoded = decoded.to_rgb16().into()
            }
            // The TIFF encoder refuses grey with alpha.
            (Format::Tiff, image::ColorType::La8) => decoded = decoded.to_rgba8().into(),
            (Format::Tiff, image::ColorType::La16) => decoded = decoded.to_rgba16().into(),
            // The BMP encoder takes 8-bit grey or colour only; it writes grey with alpha as
            // paletted grey, dropping the alpha, so that goes to RGBA below.
            (
                Format::Bmp,
                image::ColorType::L8 | image::ColorType::Rgb8 | image::ColorType::Rgba8,
            ) => {}
            (Format::Bmp, color) if color.has_alpha() => decoded = decoded.to_rgba8().into(),
            (Format::Bmp, _) => decoded = decoded.to_rgb8().into(),
            (Format::Ico, _) => decoded = decoded.to_rgba8().into(),
            // The AVIF encoder is fed 8-bit colour; 16-bit and float pixels become 8-bit.
            (Format::Avif, image::ColorType::Rgb8 | image::ColorType::Rgba8) => {}
            (Format::Avif, color) if color.has_alpha() => decoded = decoded.to_rgba8().into(),
            (Format::Avif, _) => decoded = decoded.to_rgb8().into(),
            // One frame through the GIF encoder's quantizer; fully transparent pixels stay so.
            (Format::Gif, _) => decoded = decoded.to_rgba8().into(),
            _ => {}
        }
        check()?;
        let stem = path
            .file_stem()
            .ok_or_else(|| anyhow::anyhow!("{}", tr("tool_jobs.image_no_name")))?;
        let mut number = 0;
        // Reserve the final name (never an existing file), but encode into a hidden sibling
        // so a quit mid-write cannot leave a truncated picture under a valid name.
        let output = loop {
            let mut suffix = String::new();
            if number > 0 {
                suffix = format!(" - converted {number}");
            }
            suffix.push('.');
            suffix.push_str(format.extension());
            let name = match stem.to_str() {
                Some(stem) => fit_name(stem, &suffix).into(),
                None => {
                    let mut name = stem.to_os_string();
                    name.push(&suffix);
                    name
                }
            };
            let output = path.with_file_name(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
            {
                Ok(_) => break output,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => {
                    return Err(anyhow::Error::new(e).context(
                        tr("tool_jobs.create_failed")
                            .replace("{path}", &output.display().to_string()),
                    ))
                }
            }
        };
        // A short temp name, so it fits whatever length the output name has.
        let mut n = 0;
        let (partial, file) = loop {
            let partial =
                output.with_file_name(format!(".keel-partial-{}-{n}", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&partial)
            {
                Ok(file) => break (partial, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
                Err(e) => {
                    let e = if e.kind() == std::io::ErrorKind::AlreadyExists {
                        anyhow::anyhow!(
                            "{}",
                            tr("tool_jobs.partial_left")
                                .replace("{path}", &partial.display().to_string())
                        )
                    } else {
                        anyhow::Error::new(e).context(
                            tr("tool_jobs.create_failed")
                                .replace("{path}", &partial.display().to_string()),
                        )
                    };
                    return Err(discard(&[&output], e));
                }
            }
        };
        progress.current = tr("tool_jobs.writing").replace("{file}", &output.display().to_string());
        report(progress.clone());
        let result = (|| -> Result<()> {
            let mut writer = BufWriter::new(file);
            if format == Format::Jpeg {
                let encoder = JpegEncoder::new_with_quality(&mut writer, quality.value());
                decoded.write_with_encoder(encoder)?;
            } else if format == Format::Avif {
                // shortcut: speed 8 trades some size for a quick job; offer slower speeds if asked.
                let encoder =
                    AvifEncoder::new_with_speed_quality(&mut writer, 8, quality.avif_value());
                decoded.write_with_encoder(encoder)?;
            } else if format == Format::Ico {
                // The common icon sizes below the picture's, plus the picture fitted within
                // 256x256 (the format's limit); never enlarged.
                let longest = decoded.width().max(decoded.height());
                let mut sizes: Vec<u32> = [16, 32, 48, 256]
                    .into_iter()
                    .filter(|&s| s < longest)
                    .collect();
                sizes.push(longest.min(256));
                sizes.dedup();
                let frames = sizes
                    .into_iter()
                    .map(|s| {
                        let frame = if s == longest {
                            decoded.to_rgba8()
                        } else {
                            decoded
                                .resize(s, s, image::imageops::FilterType::Lanczos3)
                                .to_rgba8()
                        };
                        IcoFrame::as_png(
                            &frame,
                            frame.width(),
                            frame.height(),
                            ExtendedColorType::Rgba8,
                        )
                    })
                    .collect::<image::ImageResult<Vec<_>>>()?;
                IcoEncoder::new(&mut writer).encode_images(&frames)?;
            } else if format == Format::Gif {
                // shortcut: speed 10 (of 1-30) keeps big photos quick; offer slower speeds if asked.
                let encoder = GifEncoder::new_with_speed(&mut writer, 10);
                decoded.write_with_encoder(encoder)?;
            } else {
                decoded.write_to(&mut writer, format.encoding())?;
            }
            writer.flush()?;
            check()?;
            std::fs::rename(&partial, &output)?;
            Ok(())
        })();
        if let Err(e) = result {
            return Err(discard(&[&partial, &output], e));
        }
        written.push(output);
        progress.done_items += 1;
        report(progress.clone());
    }
    Ok(written)
}

/// `stem` + `suffix`, the stem cut on a char boundary so the name fits in 255 bytes.
fn fit_name(stem: &str, suffix: &str) -> String {
    let mut end = stem.len().min(255usize.saturating_sub(suffix.len()));
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &stem[..end])
}

/// Removes the unfinished files of a failed conversion, reporting `e` (or the removal failure).
fn discard(paths: &[&std::path::Path], e: anyhow::Error) -> anyhow::Error {
    for path in paths {
        if let Err(r) = std::fs::remove_file(path) {
            return anyhow::Error::new(r).context(
                tr("tool_jobs.remove_unfinished")
                    .replace("{path}", &path.display().to_string())
                    .replace("{error}", &format!("{e:#}")),
            );
        }
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bakes_exif_orientation_into_output_before_resizing() {
        let dir = tempfile::tempdir().unwrap();
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(40, 20, image::Rgb([255, 0, 0]))
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = jpeg.into_inner();
        // APP1 Exif: big-endian TIFF, Orientation (SHORT) = 6, as in the viewer test.
        let tiff: &[u8] = &[
            b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0,
            0,
        ];
        let payload = [b"Exif\0\0".as_slice(), tiff].concat();
        let mut bytes = jpeg[..2].to_vec();
        bytes.extend([0xff, 0xe1]);
        bytes.extend(((payload.len() + 2) as u16).to_be_bytes());
        bytes.extend(payload);
        bytes.extend(&jpeg[2..]);
        let src = dir.path().join("rotated.jpg");
        std::fs::write(&src, bytes).unwrap();
        run(
            &[src],
            Format::Png,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            Some(10),
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let output = image::open(dir.path().join("rotated.png")).unwrap();
        assert_eq!((output.width(), output.height()), (5, 10));
    }

    /// A `w`x`h` PNG whose left half is red and right half blue.
    fn split_png(dir: &std::path::Path, w: u32, h: u32) -> PathBuf {
        let src = dir.join("split.png");
        image::RgbImage::from_fn(w, h, |x, _| {
            image::Rgb(if x < w / 2 { [255, 0, 0] } else { [0, 0, 255] })
        })
        .save(&src)
        .unwrap();
        src
    }

    fn convert(src: &std::path::Path, turn: Turn, flip: Flip, max: Option<u32>) -> image::RgbImage {
        run(
            &[src.to_path_buf()],
            Format::Png,
            JpegQuality::Standard,
            turn,
            flip,
            max,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = src.with_file_name("split - converted 1.png");
        image::open(out).unwrap().to_rgb8()
    }

    #[test]
    fn turns_the_picture_before_resizing() {
        let dir = tempfile::tempdir().unwrap();
        let src = split_png(dir.path(), 40, 20);
        let out = convert(&src, Turn::Right, Flip::None, Some(10));
        // Turned first: 20x40 scaled to fit 10 is 5x10, the red left half now on top.
        assert_eq!(out.dimensions(), (5, 10));
        assert_eq!(out.get_pixel(2, 1).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(2, 8).0, [0, 0, 255]);
    }

    #[test]
    fn flips_horizontally() {
        let dir = tempfile::tempdir().unwrap();
        let src = split_png(dir.path(), 2, 1);
        let out = convert(&src, Turn::None, Flip::Horizontal, None);
        assert_eq!(out.get_pixel(0, 0).0, [0, 0, 255]);
        assert_eq!(out.get_pixel(1, 0).0, [255, 0, 0]);
    }

    #[test]
    fn no_turn_keeps_the_picture() {
        let dir = tempfile::tempdir().unwrap();
        let src = split_png(dir.path(), 4, 2);
        let out = convert(&src, Turn::None, Flip::None, None);
        assert_eq!(out.dimensions(), (4, 2));
        assert_eq!(out.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(3, 0).0, [0, 0, 255]);
    }

    #[test]
    fn supported_formats_are_local_raster_images() {
        assert!(supported(&VPath::local("photo.png")));
        assert!(supported(&VPath::local("photo.JPG")));
        assert!(!supported(&VPath::local("notes.txt")));
        assert!(!supported(&VPath::local("drawing.svg")));
        assert!(!supported(&VPath::local("phone.heic")));
        assert!(!supported(&VPath::local("photo.avif")));
        assert!(!supported(&VPath::parse("sftp://host/photo.png").unwrap()));
        assert!(!supported(&VPath::join_archive(
            &VPath::local("photos.zip"),
            "photo.png"
        )));
    }

    #[test]
    fn converts_all_formats_resizes_and_keeps_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(12, 6, image::Rgba([90, 60, 30, 128]))
            .save(&src)
            .unwrap();
        let original = std::fs::read(&src).unwrap();
        std::fs::write(dir.path().join("photo.jpg"), b"keep").unwrap();
        for format in [Format::Png, Format::Jpeg, Format::WebP, Format::Gif] {
            let reports = std::cell::RefCell::new(Vec::new());
            run(
                std::slice::from_ref(&src),
                format,
                JpegQuality::Standard,
                Turn::None,
                Flip::None,
                Some(8),
                Crop::None,
                false,
                &|p| reports.borrow_mut().push(p),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(reports.borrow().last().unwrap().done_items, 1);
            let name = if matches!(format, Format::WebP | Format::Gif) {
                format!("photo.{}", format.extension())
            } else {
                format!("photo - converted 1.{}", format.extension())
            };
            let output = image::open(dir.path().join(name)).unwrap();
            assert_eq!((output.width(), output.height()), (8, 4));
            // GIF transparency is all or nothing.
            if !matches!(format, Format::Jpeg | Format::Gif) {
                assert_eq!(output.to_rgba8().get_pixel(0, 0)[3], 128);
            }
        }
        assert_eq!(std::fs::read(&src).unwrap(), original);
        assert_eq!(
            std::fs::read(dir.path().join("photo.jpg")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn batch_failure_keeps_completed_outputs_and_names_the_failed_source() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.png");
        let bad = dir.path().join("bad.png");
        image::RgbImage::new(3, 2).save(&good).unwrap();
        std::fs::write(&bad, b"broken").unwrap();
        let progress = std::cell::RefCell::new(Vec::new());
        let error = run(
            &[good, bad],
            Format::WebP,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|p| progress.borrow_mut().push(p),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("bad.png"));
        assert!(dir.path().join("good.webp").is_file());
        assert!(!dir.path().join("bad.webp").exists());
        assert_eq!(progress.borrow().last().unwrap().done_items, 1);
        assert_eq!(progress.borrow().last().unwrap().total_items, 2);
    }

    #[test]
    fn cancellation_invalid_images_and_dimensions_leave_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bad.png");
        std::fs::write(&src, b"not an image").unwrap();
        for (max, cancelled) in [(None, true), (None, false), (Some(0), false)] {
            assert!(run(
                std::slice::from_ref(&src),
                Format::WebP,
                JpegQuality::Standard,
                Turn::None,
                Flip::None,
                max,
                Crop::None,
                false,
                &|_| {},
                &AtomicBool::new(cancelled)
            )
            .is_err());
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let mut d = ConvertDialog::new(vec![src]);
        for invalid in ["0", "-2", "abc", "4294967296"] {
            d.max = invalid.into();
            assert!(d.action().is_err());
        }
        d.max.clear();
        assert!(d.action().is_ok());
    }

    #[test]
    fn never_enlarges_and_removes_cancelled_output() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("small.png");
        image::RgbImage::new(2, 1).save(&src).unwrap();
        let cancel = AtomicBool::new(false);
        run(
            std::slice::from_ref(&src),
            Format::WebP,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            Some(20),
            Crop::None,
            false,
            &|_| {},
            &cancel,
        )
        .unwrap();
        let output = image::open(dir.path().join("small.webp")).unwrap();
        assert_eq!((output.width(), output.height()), (2, 1));
        std::fs::remove_file(dir.path().join("small.webp")).unwrap();
        assert!(run(
            &[src],
            Format::WebP,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|p| {
                if p.current.starts_with("Writing") {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel
        )
        .is_err());
        assert!(!dir.path().join("small.webp").exists());
    }

    #[test]
    fn float_images_convert_to_png() {
        let dir = tempfile::tempdir().unwrap();
        let rgb =
            image::Rgb32FImage::from_fn(3, 2, |x, y| image::Rgb([x as f32 / 3.0, y as f32, 0.5]));
        let rgba =
            image::Rgba32FImage::from_fn(3, 2, |x, _| image::Rgba([0.2, x as f32 / 3.0, 1.5, 0.5]));
        let sources = [
            (
                dir.path().join("rgb.hdr"),
                image::DynamicImage::from(rgb.clone()),
            ),
            (dir.path().join("rgb.exr"), image::DynamicImage::from(rgb)),
            (dir.path().join("rgba.exr"), image::DynamicImage::from(rgba)),
        ];
        for (src, img) in &sources {
            img.save(src).unwrap();
            run(
                std::slice::from_ref(src),
                Format::Png,
                JpegQuality::Standard,
                Turn::None,
                Flip::None,
                None,
                Crop::None,
                false,
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap_or_else(|e| panic!("{}: {e:#}", src.display()));
            let out = image::open(src.with_extension("png")).unwrap();
            assert_eq!((out.width(), out.height()), (3, 2), "{}", src.display());
            std::fs::remove_file(src.with_extension("png")).unwrap();
        }
    }

    #[test]
    fn transparent_pixels_become_white_in_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clear.png");
        image::RgbaImage::from_fn(4, 4, |x, y| match (x, y) {
            (0, _) => image::Rgba([0, 0, 0, 0]),
            (1, _) => image::Rgba([255, 0, 0, 0]),
            _ => image::Rgba([255, 0, 0, 255]),
        })
        .save(&src)
        .unwrap();
        run(
            std::slice::from_ref(&src),
            Format::Jpeg,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = image::open(dir.path().join("clear.jpg")).unwrap().to_rgb8();
        for y in 0..4 {
            assert!(
                out.get_pixel(0, y).0.iter().all(|c| *c >= 245),
                "{:?}",
                out.get_pixel(0, y)
            );
        }
        // JPEG blurs colour across the block, so check the far opaque column only loosely.
        let red = out.get_pixel(3, 2).0;
        assert!(red[0] >= 200 && red[1] <= 80 && red[2] <= 80, "{red:?}");
    }

    #[test]
    fn conversion_leaves_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pic.png");
        image::RgbImage::new(3, 2).save(&src).unwrap();
        run(
            std::slice::from_ref(&src),
            Format::WebP,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["pic.png", "pic.webp"]);
        assert!(image::open(dir.path().join("pic.webp")).is_ok());
    }

    fn to_webp(src: &std::path::Path) -> Result<Vec<PathBuf>> {
        run(
            &[src.to_path_buf()],
            Format::WebP,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
    }

    #[test]
    fn leftover_partial_file_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pic.png");
        image::RgbImage::new(3, 2).save(&src).unwrap();
        let partial = dir
            .path()
            .join(format!(".keel-partial-{}-0", std::process::id()));
        std::fs::write(&partial, b"old").unwrap();
        to_webp(&src).unwrap();
        assert_eq!(std::fs::read(&partial).unwrap(), b"old");
        assert!(image::open(dir.path().join("pic.webp")).is_ok());
    }

    #[test]
    fn no_temp_file_is_left_after_a_failed_convert() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pic.png");
        std::fs::write(&src, b"not a png").unwrap();
        assert!(to_webp(&src).is_err());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["pic.png"]);
    }

    #[test]
    fn fit_name_keeps_names_within_255_bytes() {
        let ascii = "a".repeat(250);
        let cjk = "\u{732b}".repeat(84); // 252 bytes
        for stem in [ascii.as_str(), cjk.as_str()] {
            for suffix in [".webp", " - converted 12.webp"] {
                let name = fit_name(stem, suffix);
                assert!(name.len() <= 255 && name.len() > 250, "{}", name.len());
                assert!(name.ends_with(suffix));
            }
        }
        assert_eq!(fit_name("short", ".png"), "short.png");
    }

    #[test]
    fn converts_a_picture_whose_name_is_250_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(format!("{}.png", "p".repeat(246)));
        image::RgbImage::new(3, 2).save(&src).unwrap();
        let first = to_webp(&src).unwrap();
        let second = to_webp(&src).unwrap();
        for out in first.iter().chain(&second) {
            assert!(out.file_name().unwrap().len() <= 255);
            assert!(image::open(out).is_ok());
        }
        assert!(second[0].to_string_lossy().ends_with(" - converted 1.webp"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn gif_output_of_a_photo_sized_picture_is_quick() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.png");
        let mut seed = 0x2545_f491_u32;
        image::RgbImage::from_fn(1500, 1000, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            image::Rgb(seed.to_le_bytes()[..3].try_into().unwrap())
        })
        .save(&src)
        .unwrap();
        let out = run(
            &[src],
            Format::Gif,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let bytes = std::fs::read(&out[0]).unwrap();
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Gif
        );
        assert_eq!(image::open(&out[0]).unwrap().width(), 1500);
    }

    /// A 256x256 picture of pseudo-random pixels, which JPEG cannot squeeze much.
    fn noisy_png(dir: &std::path::Path) -> PathBuf {
        let src = dir.join("noise.png");
        let mut seed = 0x2545_f491_u32;
        image::RgbImage::from_fn(256, 256, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        })
        .save(&src)
        .unwrap();
        src
    }

    fn jpeg_bytes(src: &std::path::Path, quality: JpegQuality) -> Vec<u8> {
        run(
            &[src.to_path_buf()],
            Format::Jpeg,
            quality,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = src.with_extension("jpg");
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_file(out).unwrap();
        bytes
    }

    #[test]
    fn jpeg_quality_changes_the_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let src = noisy_png(dir.path());
        let smaller = jpeg_bytes(&src, JpegQuality::Smaller);
        let better = jpeg_bytes(&src, JpegQuality::Better);
        assert!(
            smaller.len() < better.len(),
            "{} vs {}",
            smaller.len(),
            better.len()
        );
        for bytes in [smaller, better] {
            let img = image::load_from_memory(&bytes).unwrap();
            assert_eq!((img.width(), img.height()), (256, 256));
        }
    }

    #[test]
    fn standard_jpeg_quality_matches_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let src = noisy_png(dir.path());
        let mut expected = std::io::Cursor::new(Vec::new());
        image::open(&src)
            .unwrap()
            .to_rgb8()
            .write_to(&mut expected, image::ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(
            jpeg_bytes(&src, JpegQuality::Standard),
            expected.into_inner()
        );
    }

    #[test]
    fn dialog_action_carries_the_quality() {
        let mut d = ConvertDialog::new(vec![PathBuf::from("a.png")]);
        let quality = |d: &ConvertDialog| match d.action().unwrap() {
            Action::ConvertImages { quality, .. } => quality,
            _ => unreachable!(),
        };
        assert_eq!(quality(&d), JpegQuality::Standard);
        d.format = Format::Jpeg;
        d.quality = JpegQuality::Better;
        assert_eq!(quality(&d), JpegQuality::Better);
    }

    /// Converts `src` to `format` with no other change and opens the output.
    fn convert_to(src: &std::path::Path, format: Format) -> image::DynamicImage {
        run(
            &[src.to_path_buf()],
            format,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|e| panic!("{}: {e:#}", src.display()));
        let out = src.with_extension(format.extension());
        let img = image::open(&out).unwrap();
        std::fs::remove_file(out).unwrap();
        img
    }

    #[test]
    fn converts_png_to_tiff_keeping_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clear.png");
        image::RgbaImage::from_pixel(5, 3, image::Rgba([10, 20, 30, 77]))
            .save(&src)
            .unwrap();
        let out = convert_to(&src, Format::Tiff);
        assert!(out.color().has_alpha());
        assert_eq!((out.width(), out.height()), (5, 3));
        assert_eq!(out.to_rgba8().get_pixel(1, 1).0, [10, 20, 30, 77]);
    }

    #[test]
    fn converts_16_bit_png_to_bmp() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("deep.png");
        image::ImageBuffer::<image::Rgba<u16>, _>::from_pixel(
            7,
            4,
            image::Rgba([65535, 0, 0, 65535]),
        )
        .save(&src)
        .unwrap();
        let out = convert_to(&src, Format::Bmp);
        assert!(matches!(
            out.color(),
            image::ColorType::Rgb8 | image::ColorType::Rgba8
        ));
        assert_eq!((out.width(), out.height()), (7, 4));
        assert_eq!(out.to_rgb8().get_pixel(0, 0).0, [255, 0, 0]);
    }

    /// Converts `src` to ICO and returns each icon's (width, height) from the directory.
    fn ico_sizes(src: &std::path::Path) -> Vec<(u32, u32)> {
        run(
            &[src.to_path_buf()],
            Format::Ico,
            JpegQuality::Standard,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = src.with_extension("ico");
        let bytes = std::fs::read(&out).unwrap();
        image::open(&out).unwrap();
        std::fs::remove_file(out).unwrap();
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        (0..count)
            .map(|i| {
                let entry = &bytes[6 + 16 * i..];
                (side(entry[0]), side(entry[1]))
            })
            .collect()
    }

    #[test]
    fn converts_a_large_image_to_ico_within_256() {
        let dir = tempfile::tempdir().unwrap();
        for ((w, h), largest) in [((1000, 500), (256, 128)), ((100, 60), (100, 60))] {
            let src = dir.path().join(format!("icon{w}.png"));
            image::RgbImage::new(w, h).save(&src).unwrap();
            assert_eq!(ico_sizes(&src).last(), Some(&largest));
        }
    }

    #[test]
    fn converts_png_to_ico_with_several_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.png");
        image::RgbaImage::new(512, 512).save(&src).unwrap();
        let mut sizes = ico_sizes(&src);
        sizes.sort();
        assert_eq!(sizes, [(16, 16), (32, 32), (48, 48), (256, 256)]);
    }

    #[test]
    fn small_image_to_ico_keeps_its_own_size() {
        let dir = tempfile::tempdir().unwrap();
        for ((w, h), expected) in [
            ((20, 10), vec![(16, 8), (20, 10)]),
            ((10, 10), vec![(10, 10)]),
        ] {
            let src = dir.path().join(format!("small{w}.png"));
            image::RgbaImage::new(w, h).save(&src).unwrap();
            let mut sizes = ico_sizes(&src);
            sizes.sort();
            assert_eq!(sizes, expected);
        }
    }

    #[test]
    fn luma_alpha_png_to_tiff_converts() {
        let dir = tempfile::tempdir().unwrap();
        let src8 = dir.path().join("grey8.png");
        image::GrayAlphaImage::from_pixel(4, 3, image::LumaA([90, 40]))
            .save(&src8)
            .unwrap();
        let src16 = dir.path().join("grey16.png");
        image::ImageBuffer::<image::LumaA<u16>, _>::from_pixel(4, 3, image::LumaA([9000, 4000]))
            .save(&src16)
            .unwrap();
        for src in [src8, src16] {
            let out = convert_to(&src, Format::Tiff);
            assert!(out.color().has_alpha(), "{}", src.display());
            assert_eq!((out.width(), out.height()), (4, 3));
        }
    }

    #[test]
    fn translucent_luma_alpha_png_to_bmp_keeps_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("grey.png");
        let mut img = image::GrayAlphaImage::from_pixel(3, 2, image::LumaA([200, 255]));
        img.put_pixel(0, 0, image::LumaA([50, 0]));
        img.put_pixel(1, 0, image::LumaA([50, 128]));
        img.save(&src).unwrap();
        let out = convert_to(&src, Format::Bmp);
        assert!(out.color().has_alpha());
        let rgba = out.to_rgba8();
        assert_eq!(rgba.get_pixel(0, 0).0[3], 0);
        assert_eq!(rgba.get_pixel(1, 0).0[3], 128);
        assert_eq!(rgba.get_pixel(2, 1).0, [200, 200, 200, 255]);
    }

    #[test]
    fn hdr_or_float_image_to_tiff_does_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let rgb =
            image::Rgb32FImage::from_fn(3, 2, |x, y| image::Rgb([x as f32 / 3.0, y as f32, 0.5]));
        for name in ["float.exr", "float.hdr"] {
            let src = dir.path().join(name);
            image::DynamicImage::from(rgb.clone()).save(&src).unwrap();
            let out = convert_to(&src, Format::Tiff);
            assert_eq!((out.width(), out.height()), (3, 2), "{name}");
        }
    }

    #[test]
    fn crop_rect_keeps_the_centre_and_the_picture_direction() {
        assert_eq!(crop_rect(400, 300, Crop::Square), Some((50, 0, 300, 300)));
        // Portrait pictures get the portrait shape: 3:4, not 4:3.
        assert_eq!(
            crop_rect(300, 500, Crop::FourThree),
            Some((0, 50, 300, 400))
        );
        assert_eq!(
            crop_rect(400, 400, Crop::FourThree),
            Some((0, 50, 400, 300))
        );
        // Already the shape (within a pixel): left as is.
        assert_eq!(crop_rect(300, 400, Crop::FourThree), None);
        assert_eq!(crop_rect(1600, 900, Crop::SixteenNine), None);
        assert_eq!(crop_rect(1601, 900, Crop::SixteenNine), None);
        assert_eq!(crop_rect(1920, 1081, Crop::SixteenNine), None);
        assert_eq!(crop_rect(500, 500, Crop::None), None);
        // Rounded to the nearest pixel: 1000 * 9 / 16 = 562.5.
        assert_eq!(
            crop_rect(1000, 1000, Crop::SixteenNine),
            Some((0, 218, 1000, 563))
        );
    }

    #[test]
    fn crop_happens_after_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let src = split_png(dir.path(), 40, 20);
        run(
            std::slice::from_ref(&src),
            Format::Png,
            JpegQuality::Standard,
            Turn::Right,
            Flip::None,
            None,
            Crop::Square,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = image::open(src.with_file_name("split - converted 1.png"))
            .unwrap()
            .to_rgb8();
        // Turned to 20x40 (red on top), then the middle 20x20: half red, half blue.
        assert_eq!(out.dimensions(), (20, 20));
        assert_eq!(out.get_pixel(10, 2).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(10, 17).0, [0, 0, 255]);
    }

    #[test]
    fn black_and_white_converts_to_every_format() {
        let dir = tempfile::tempdir().unwrap();
        let rgba = dir.path().join("rgba.png");
        image::RgbaImage::from_fn(6, 4, |x, y| {
            image::Rgba([200, (x * 40) as u8, (y * 60) as u8, 100 + (x * 20) as u8])
        })
        .save(&rgba)
        .unwrap();
        let deep = dir.path().join("deep.png");
        image::ImageBuffer::<image::Rgb<u16>, _>::from_fn(6, 4, |x, y| {
            image::Rgb([60000, (x * 9000) as u16, (y * 15000) as u16])
        })
        .save(&deep)
        .unwrap();
        for src in [&rgba, &deep] {
            for format in [
                Format::Png,
                Format::Jpeg,
                Format::WebP,
                Format::Tiff,
                Format::Bmp,
                Format::Ico,
            ] {
                run(
                    std::slice::from_ref(src),
                    format,
                    JpegQuality::Standard,
                    Turn::None,
                    Flip::None,
                    None,
                    Crop::None,
                    true,
                    &|_| {},
                    &AtomicBool::new(false),
                )
                .unwrap_or_else(|e| panic!("{} to {format:?}: {e:#}", src.display()));
                // A PNG source keeps its name, so the PNG copy gets a number.
                let out = match format {
                    Format::Png => {
                        let stem = src.file_stem().unwrap().to_string_lossy();
                        src.with_file_name(format!("{stem} - converted 1.png"))
                    }
                    _ => src.with_extension(format.extension()),
                };
                let img = image::open(&out)
                    .unwrap_or_else(|e| panic!("{}: {e}", out.display()))
                    .to_rgba8();
                assert_eq!((img.width(), img.height()), (6, 4), "{}", out.display());
                for p in img.pixels() {
                    let [r, g, b, _] = p.0;
                    assert!(r == g && g == b, "{}: {:?}", out.display(), p.0);
                }
                std::fs::remove_file(out).unwrap();
            }
        }
    }

    #[test]
    fn dialog_action_carries_crop_and_black_and_white() {
        let mut d = ConvertDialog::new(vec![PathBuf::from("a.png")]);
        let get = |d: &ConvertDialog| match d.action().unwrap() {
            Action::ConvertImages {
                crop,
                black_and_white,
                ..
            } => (crop, black_and_white),
            _ => unreachable!(),
        };
        assert_eq!(get(&d), (Crop::None, false));
        d.crop = Crop::ThreeTwo;
        d.black_and_white = true;
        assert_eq!(get(&d), (Crop::ThreeTwo, true));
    }

    #[test]
    fn crop_and_black_and_white_have_spanish_labels() {
        crate::i18n::set("es");
        let got = [
            tr("image_convert.crop"),
            Crop::None.label(),
            Crop::Square.label(),
            tr("image_convert.black_and_white"),
        ];
        crate::i18n::set("en");
        assert_eq!(got, ["Recortar", "Original", "Cuadrado", "Blanco y negro"]);
    }

    #[test]
    fn new_formats_have_spanish_labels() {
        crate::i18n::set("es");
        let got = [
            tr("image_convert.format_tiff"),
            tr("image_convert.format_bmp"),
            tr("image_convert.format_ico"),
            tr("image_convert.format_avif"),
            tr("image_convert.format_gif"),
        ];
        crate::i18n::set("en");
        assert_eq!(
            got,
            [
                "TIFF",
                "BMP",
                "ICO (icono, hasta 256 píxeles)",
                "AVIF",
                "GIF"
            ]
        );
    }

    /// Converts `src` with no other change and returns the output's bytes, removing it.
    fn converted_bytes(src: &std::path::Path, format: Format, quality: JpegQuality) -> Vec<u8> {
        run(
            &[src.to_path_buf()],
            format,
            quality,
            Turn::None,
            Flip::None,
            None,
            Crop::None,
            false,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|e| panic!("{} to {format:?}: {e:#}", src.display()));
        let out = src.with_extension(format.extension());
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_file(out).unwrap();
        bytes
    }

    /// Checks the AVIF `ftyp` box and returns the size from its `ispe` box; the image
    /// crate cannot decode AVIF without dav1d.
    fn avif_size(bytes: &[u8]) -> (u32, u32) {
        assert_eq!(&bytes[4..12], b"ftypavif");
        let at = bytes
            .windows(4)
            .position(|w| w == b"ispe")
            .expect("ispe box")
            + 8;
        let be = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        (be(at), be(at + 4))
    }

    #[test]
    fn converts_png_to_avif_and_gif() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.png");
        image::RgbaImage::from_fn(48, 32, |x, y| {
            image::Rgba([(x * 5) as u8, (y * 7) as u8, 90, 255])
        })
        .save(&src)
        .unwrap();
        let avif = converted_bytes(&src, Format::Avif, JpegQuality::Standard);
        assert_eq!(avif_size(&avif), (48, 32));
        let gif = image::load_from_memory_with_format(
            &converted_bytes(&src, Format::Gif, JpegQuality::Standard),
            image::ImageFormat::Gif,
        )
        .unwrap();
        assert_eq!((gif.width(), gif.height()), (48, 32));
    }

    #[test]
    fn avif_quality_changes_the_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let noise = image::open(noisy_png(dir.path()))
            .unwrap()
            .crop_imm(0, 0, 64, 64);
        let src = dir.path().join("small noise.png");
        noise.save(&src).unwrap();
        let smaller = converted_bytes(&src, Format::Avif, JpegQuality::Smaller);
        let better = converted_bytes(&src, Format::Avif, JpegQuality::Better);
        assert!(
            smaller.len() < better.len(),
            "{} vs {}",
            smaller.len(),
            better.len()
        );
    }

    #[test]
    fn gif_keeps_transparent_pixels_transparent() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("half.png");
        image::RgbaImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                image::Rgba([200, 30, 30, 0])
            } else {
                image::Rgba([20, 40, 200, 255])
            }
        })
        .save(&src)
        .unwrap();
        let gif = convert_to(&src, Format::Gif).to_rgba8();
        assert_eq!(gif.get_pixel(0, 0)[3], 0);
        assert_eq!(gif.get_pixel(3, 3)[3], 0);
        assert_eq!(gif.get_pixel(4, 0)[3], 255);
        assert_eq!(gif.get_pixel(7, 3)[3], 255);
    }

    #[test]
    fn sixteen_bit_and_float_images_convert_to_avif_and_gif() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("deep.png");
        image::ImageBuffer::<image::Rgba<u16>, _>::from_fn(16, 8, |x, y| {
            image::Rgba([60000, (x * 3000) as u16, (y * 7000) as u16, 40000])
        })
        .save(&deep)
        .unwrap();
        let float = dir.path().join("float.exr");
        image::DynamicImage::from(image::Rgba32FImage::from_fn(16, 8, |x, y| {
            image::Rgba([x as f32 / 16.0, y as f32 / 8.0, 0.5, 1.0])
        }))
        .save(&float)
        .unwrap();
        for src in [&deep, &float] {
            let avif = converted_bytes(src, Format::Avif, JpegQuality::Standard);
            assert_eq!(avif_size(&avif), (16, 8), "{}", src.display());
            let gif = convert_to(src, Format::Gif);
            assert_eq!((gif.width(), gif.height()), (16, 8), "{}", src.display());
        }
    }

    #[test]
    fn orientation_matches_turn_then_flip() {
        let img = image::DynamicImage::from(image::RgbImage::from_fn(3, 2, |x, y| {
            image::Rgb([x as u8, y as u8, (y * 3 + x) as u8])
        }));
        for turn in [Turn::None, Turn::Right, Turn::Left, Turn::Half] {
            for flip in [Flip::None, Flip::Horizontal, Flip::Vertical] {
                let turned = match turn {
                    Turn::None => img.clone(),
                    Turn::Right => img.rotate90(),
                    Turn::Left => img.rotate270(),
                    Turn::Half => img.rotate180(),
                };
                let expected = match flip {
                    Flip::None => turned,
                    Flip::Horizontal => turned.fliph(),
                    Flip::Vertical => turned.flipv(),
                };
                let mut actual = img.clone();
                actual.apply_orientation(orientation(turn, flip));
                assert_eq!(actual, expected, "{turn:?} then {flip:?}");
            }
        }
    }

    #[test]
    fn image_job_text_follows_the_window_language() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("broken.png");
        std::fs::write(&src, b"not a picture").unwrap();
        let go = || {
            let lines = std::cell::RefCell::new(Vec::new());
            let error = run(
                std::slice::from_ref(&src),
                Format::Jpeg,
                JpegQuality::Standard,
                Turn::None,
                Flip::None,
                None,
                Crop::None,
                false,
                &|p| lines.borrow_mut().push(p.current),
                &AtomicBool::new(false),
            )
            .unwrap_err();
            (lines.into_inner(), format!("{error:#}"))
        };
        crate::i18n::set("es");
        let (lines, error) = go();
        crate::i18n::set("en");
        assert_eq!(lines, [format!("Leyendo {}", src.display())]);
        assert!(
            error.starts_with(&format!("No se pudo descodificar {}: ", src.display())),
            "{error}"
        );
        let (lines, error) = go();
        assert_eq!(lines, [format!("Reading {}", src.display())]);
        assert!(
            error.starts_with(&format!("Could not decode {}: ", src.display())),
            "{error}"
        );
    }
}
