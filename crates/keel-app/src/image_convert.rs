//! Local image conversion: new sibling files, never replacing an existing path.

use crate::a11y::Named as _;
use crate::i18n::tr;
use crate::keys::Action;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    WebP,
}

impl Format {
    fn encoding(self) -> image::ImageFormat {
        match self {
            Self::Png => image::ImageFormat::Png,
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::WebP => image::ImageFormat::WebP,
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }
}

/// How to turn the picture: 90° clockwise, 90° counter-clockwise or 180°.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Turn {
    #[default]
    None,
    Right,
    Left,
    Half,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Flip {
    #[default]
    None,
    Horizontal,
    Vertical,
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
    turn: Turn,
    flip: Flip,
    max: String,
    error: Option<String>,
}

impl ConvertDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            format: Format::Png,
            turn: Turn::None,
            flip: Flip::None,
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
            turn: self.turn,
            flip: self.flip,
            max,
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
        ] {
            ui.radio_value(&mut d.format, f, label);
        }
    });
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

pub fn run(
    src: &[PathBuf],
    format: Format,
    turn: Turn,
    flip: Flip,
    max: Option<u32>,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    anyhow::ensure!(max != Some(0), "maximum dimension must be positive");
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
        progress.current = format!("Reading {}", path.display());
        report(progress.clone());
        // Reuse the bounded, fuzzed decoder and bake orientation into the pixels before
        // dropping metadata and calculating the resized dimensions.
        anyhow::ensure!(
            supported(&VPath::local(path)),
            "Unsupported local image: {}",
            path.display()
        );
        let mut decoded = keel_core::decode_image(path, u32::MAX)
            .with_context(|| format!("Could not decode {}", path.display()))?;
        check()?;
        decoded = match turn {
            Turn::None => decoded,
            Turn::Right => decoded.rotate90(),
            Turn::Left => decoded.rotate270(),
            Turn::Half => decoded.rotate180(),
        };
        decoded = match flip {
            Flip::None => decoded,
            Flip::Horizontal => decoded.fliph(),
            Flip::Vertical => decoded.flipv(),
        };
        if let Some(max) = max {
            if decoded.width() > max || decoded.height() > max {
                progress.current = format!("Resizing {}", path.display());
                report(progress.clone());
                decoded = decoded.resize(max, max, image::imageops::FilterType::Lanczos3);
            }
        }
        if format == Format::Jpeg {
            decoded = image::DynamicImage::ImageRgb8(decoded.to_rgb8());
        }
        check()?;
        let stem = path
            .file_stem()
            .ok_or_else(|| anyhow::anyhow!("image has no name"))?;
        let mut number = 0;
        let (output, file) = loop {
            let mut name = stem.to_os_string();
            if number > 0 {
                name.push(format!(" - converted {number}"));
            }
            name.push(format!(".{}", format.extension()));
            let output = path.with_file_name(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
            {
                Ok(file) => break (output, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(e.into()),
            }
        };
        progress.current = format!("Writing {}", output.display());
        report(progress.clone());
        let result = (|| -> Result<()> {
            let mut writer = BufWriter::new(file);
            decoded.write_to(&mut writer, format.encoding())?;
            writer.flush()?;
            check()
        })();
        if let Err(e) = result {
            std::fs::remove_file(&output).with_context(|| {
                format!(
                    "Could not remove unfinished {} after {e:#}",
                    output.display()
                )
            })?;
            return Err(e);
        }
        progress.done_items += 1;
        report(progress.clone());
    }
    Ok(())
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
            Turn::None,
            Flip::None,
            Some(10),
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
            turn,
            flip,
            max,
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
        for format in [Format::Png, Format::Jpeg, Format::WebP] {
            let reports = std::cell::RefCell::new(Vec::new());
            run(
                std::slice::from_ref(&src),
                format,
                Turn::None,
                Flip::None,
                Some(8),
                &|p| reports.borrow_mut().push(p),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(reports.borrow().last().unwrap().done_items, 1);
            let name = if format == Format::WebP {
                "photo.webp".to_owned()
            } else {
                format!("photo - converted 1.{}", format.extension())
            };
            let output = image::open(dir.path().join(name)).unwrap();
            assert_eq!((output.width(), output.height()), (8, 4));
            if format != Format::Jpeg {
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
            Turn::None,
            Flip::None,
            None,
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
                Turn::None,
                Flip::None,
                max,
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
            Turn::None,
            Flip::None,
            Some(20),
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
            Turn::None,
            Flip::None,
            None,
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
}
