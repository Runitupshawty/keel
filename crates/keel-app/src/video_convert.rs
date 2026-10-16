//! Local video and audio conversion with ffmpeg: new sibling files, never replacing an
//! existing path.

use crate::keys::Action;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Mp4,
    M4a,
    Mp3,
    Flac,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::M4a => "m4a",
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4 video (H.264, AAC)",
            Self::M4a => "M4A audio (AAC)",
            Self::Mp3 => "MP3 audio",
            Self::Flac => "FLAC audio (lossless)",
        }
    }
}

const EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp",
    "mp3", "wav", "flac", "ogg", "opus", "m4a", "aac", "wma", "aiff",
];

pub fn supported(path: &VPath) -> bool {
    path.to_local_path().is_some_and(|p| {
        !p.is_dir()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
    })
}

/// The ffmpeg command line; `-y` writes over `output`, which `reserve_output` created empty.
/// `max_height` caps an MP4's height (keeping its shape); audio formats ignore it.
pub fn args(
    ffmpeg_has_x264: bool,
    format: Format,
    max_height: Option<u32>,
    input: &Path,
    output: &Path,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"]
        .map(OsString::from)
        .into();
    a.push(input.into());
    if format == Format::Mp4 {
        // Even sizes for yuv420p; -2 keeps the aspect with an even width, min() never upscales.
        a.push("-vf".into());
        a.push(match max_height {
            None => "scale=trunc(iw/2)*2:trunc(ih/2)*2".into(),
            Some(h) => format!("scale=-2:'min({h},trunc(ih/2)*2)'").into(),
        });
    }
    let rest: &[&str] = match format {
        Format::Mp4 if ffmpeg_has_x264 => &[
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ],
        Format::Mp4 => &[
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-c:v",
            "mpeg4",
            "-q:v",
            "3",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ],
        Format::M4a => &["-vn", "-map", "0:a:0", "-c:a", "aac", "-b:a", "192k"],
        Format::Mp3 => &["-vn", "-map", "0:a:0", "-c:a", "libmp3lame", "-q:a", "2"],
        Format::Flac => &["-vn", "-map", "0:a:0", "-c:a", "flac"],
    };
    a.extend(rest.iter().map(OsString::from));
    a.extend(["-progress", "pipe:1", "-nostats"].map(OsString::from));
    a.push(output.into());
    a
}

fn command(tool: &Path) -> Command {
    let mut cmd = Command::new(tool);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `ffmpeg -encoders` output per ffmpeg path, kept only for successful probes.
static ENCODERS: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

/// What the cache says about `name` for this ffmpeg; None until it was probed successfully.
fn known_encoder(ffmpeg: &Path, name: &str) -> Option<bool> {
    let cache = ENCODERS.lock().unwrap_or_else(|e| e.into_inner());
    let list = cache.get(ffmpeg)?;
    Some(list.split_whitespace().any(|word| word == name))
}

/// Whether this ffmpeg lists the encoder `name`. Runs `-encoders` with keel-core's tool
/// timeout; only a successful listing is cached, so a failed probe is retried next time.
fn has_encoder(ffmpeg: &Path, name: &str) -> bool {
    if let Some(known) = known_encoder(ffmpeg, name) {
        return known;
    }
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-encoders"]);
    let Ok((status, stdout, _)) = keel_core::run_tool(cmd) else {
        return false;
    };
    let list = String::from_utf8_lossy(&stdout).into_owned();
    if !status.success() || list.trim().is_empty() {
        return false;
    }
    let found = list.split_whitespace().any(|word| word == name);
    ENCODERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(ffmpeg.to_path_buf(), list);
    found
}

/// Whether `format` can be made with this ffmpeg (MP3 needs libmp3lame, often left out).
fn can_make(ffmpeg: &Path, format: Format) -> bool {
    format != Format::Mp3 || has_encoder(ffmpeg, "libmp3lame")
}

/// Seconds of media, when ffprobe is installed and can read it within keel-core's tool
/// timeout (a stalled file must not block the job).
fn duration(input: &Path) -> Option<f64> {
    let v = keel_core::ffprobe_json(input).ok()?;
    keel_core::parse_probe(&v)
        .duration_ms
        .map(|ms| ms as f64 / 1000.0)
        .filter(|d| *d > 0.0)
}

pub struct ConvertDialog {
    src: Vec<PathBuf>,
    format: Format,
    max_height: Option<u32>,
    /// From the encoder cache when the dialog opens; true when ffmpeg is missing or not yet
    /// probed (run() reports a missing encoder).
    mp3: bool,
}

impl ConvertDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            format: Format::Mp4,
            max_height: None,
            mp3: mp3_known_or_unknown(),
        }
    }
}

/// False only when the cache says this ffmpeg has no libmp3lame; never probes on the UI
/// thread, but warms the cache in the background so the next dialog knows.
fn mp3_known_or_unknown() -> bool {
    let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
        return true;
    };
    known_encoder(&ffmpeg, "libmp3lame").unwrap_or_else(|| {
        std::thread::spawn(move || has_encoder(&ffmpeg, "libmp3lame"));
        true
    })
}

pub fn ui(ui: &mut egui::Ui, d: &mut ConvertDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong("Convert video or audio");
    ui.label(format!(
        "Convert {} beside the originals",
        crate::jobs::items(d.src.len())
    ));
    for f in [Format::Mp4, Format::M4a, Format::Mp3, Format::Flac] {
        let ok = f != Format::Mp3 || d.mp3;
        let radio = ui
            .add_enabled(ok, egui::RadioButton::new(d.format == f, f.label()))
            .on_disabled_hover_text("This ffmpeg has no MP3 encoder");
        if radio.clicked() {
            d.format = f;
        }
    }
    if d.format == Format::Mp4 {
        let size = |h: Option<u32>| h.map_or("Original size".into(), |h| format!("{h}p"));
        egui::ComboBox::from_label("Size")
            .selected_text(size(d.max_height))
            .show_ui(ui, |ui| {
                for h in [None, Some(1080), Some(720), Some(480)] {
                    ui.selectable_value(&mut d.max_height, h, size(h));
                }
            })
            .response
            .on_hover_text("Smaller sizes make smaller files. Videos are never made larger.");
    }
    ui.weak("Uses ffmpeg. Existing files are kept. Audio formats keep only the first audio track.");
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button("Convert");
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::ConvertMedia {
                src: d.src.clone(),
                format: d.format,
                max_height: d.max_height,
            });
        }
        *cancel |= ui.button("Cancel").clicked();
    });
    out
}

pub fn run(
    src: &[PathBuf],
    format: Format,
    max_height: Option<u32>,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    anyhow::ensure!(!cancelled(), "operation cancelled");
    let ffmpeg = keel_core::find_tool("ffmpeg")
        .ok_or_else(|| anyhow::anyhow!("ffmpeg was not found; install it to convert media"))?;
    anyhow::ensure!(
        can_make(&ffmpeg, format),
        "This ffmpeg has no MP3 encoder (libmp3lame); install a full ffmpeg build to convert to MP3"
    );
    let x264 = has_encoder(&ffmpeg, "libx264");
    let mut progress = Progress {
        total_items: src.len(),
        ..Progress::default()
    };
    for path in src {
        anyhow::ensure!(!cancelled(), "operation cancelled");
        anyhow::ensure!(
            supported(&VPath::local(path)),
            "Unsupported local video or audio file: {}",
            path.display()
        );
        // A FIFO or device named like media would block ffprobe and ffmpeg.
        anyhow::ensure!(
            std::fs::metadata(path).is_ok_and(|m| m.is_file()),
            "Unsupported local video or audio file: {}",
            path.display()
        );
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let output = reserve_output(path, format)
            .with_context(|| format!("Could not create the output for {}", path.display()))?;
        progress.current = format!("Converting {name}");
        report(progress.clone());
        let total = duration(path);
        // Cancel pressed while ffprobe ran: skip ffmpeg, clean up like any other failure.
        let result = if cancelled() {
            Err(anyhow::anyhow!("operation cancelled"))
        } else {
            convert(
                &ffmpeg,
                &args(x264, format, max_height, path, &output),
                cancel,
                |us| {
                    if let Some(total) = total {
                        let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                        progress.current = format!("Converting {name} ({percent:.0}%)");
                        report(progress.clone());
                    }
                },
            )
        };
        if let Err(e) = result {
            let _ = std::fs::remove_file(&output);
            return Err(e).with_context(|| format!("Could not convert {}", path.display()));
        }
        progress.done_items += 1;
        progress.current = format!("Converted {name}");
        report(progress.clone());
    }
    Ok(())
}

/// Creates the first free `stem[ - converted N].ext` beside `path` with `create_new`, so
/// no other process's file (or the input) is ever chosen; the empty file is ours to fill.
fn reserve_output(path: &Path, format: Format) -> std::io::Result<PathBuf> {
    let stem = path
        .file_stem()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "file has no name"))?;
    for number in 0.. {
        let mut name = stem.to_os_string();
        if number > 0 {
            name.push(format!(" - converted {number}"));
        }
        name.push(format!(".{}", format.extension()));
        let p = path.with_file_name(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
        {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("unbounded names")
}

/// Runs ffmpeg, passing each `out_time_us` to `on_time`, and kills it on cancel.
fn convert(
    ffmpeg: &Path,
    args: &[OsString],
    cancel: &AtomicBool,
    mut on_time: impl FnMut(u64),
) -> Result<()> {
    let mut child = command(ffmpeg)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not start ffmpeg")?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(us) = line
                .strip_prefix("out_time_us=")
                .and_then(|v| v.parse().ok())
            {
                if tx.send(us).is_err() {
                    break;
                }
            }
        }
    });
    let mut stopped = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            stopped = true;
            break;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(us) => on_time(us),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().context("ffmpeg did not finish")?;
    // After a kill a grandchild (a .cmd shim's ffmpeg) may still hold stderr open: drop
    // the reader instead of joining it.
    anyhow::ensure!(
        !stopped && !cancel.load(Ordering::Relaxed),
        "operation cancelled"
    );
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        let last = errors.lines().rev().find(|l| !l.trim().is_empty());
        anyhow::bail!(
            "ffmpeg failed ({status}){}",
            last.map(|l| format!(": {}", l.trim())).unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn encoder_probe_failure_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_encoder(&dir.path().join("missing"), "libmp3lame"));
        let good = script(dir.path(), "good", "echo ' A..... libmp3lame  MP3'");
        assert!(has_encoder(&good, "libmp3lame"));
        let empty = script(dir.path(), "empty", "true");
        assert!(!has_encoder(&empty, "libmp3lame"));
        assert!(has_encoder(&good, "libmp3lame"));
    }

    #[cfg(unix)]
    #[test]
    fn known_encoder_is_none_until_probed() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = script(dir.path(), "ffmpeg", "echo ' A..... libmp3lame  MP3'");
        assert_eq!(known_encoder(&ffmpeg, "libmp3lame"), None);
        assert!(has_encoder(&ffmpeg, "libmp3lame"));
        assert_eq!(known_encoder(&ffmpeg, "libmp3lame"), Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_does_not_wait_for_a_grandchild_holding_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = script(dir.path(), "ffmpeg", "sleep 30 &\nexec sleep 30");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Relaxed);
        });
        let start = std::time::Instant::now();
        let err = convert(&ffmpeg, &[], &cancel, |_| {}).unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    fn test_clip(dir: &Path) -> Option<PathBuf> {
        sized_clip(dir, "160x120")
    }

    fn sized_clip(dir: &Path, size: &str) -> Option<PathBuf> {
        let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
            eprintln!("skipped: ffmpeg is not installed");
            return None;
        };
        let out = dir.join("clip.mp4");
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc=duration=1.5:size={size}:rate=25"))
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1.5"])
            .args(["-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test clip");
        Some(out)
    }

    fn strings(a: Vec<OsString>) -> Vec<String> {
        a.into_iter().map(|s| s.into_string().unwrap()).collect()
    }

    #[test]
    fn arguments_never_overwrite_and_pick_codecs() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.mp4"));
        let x264 = strings(args(true, Format::Mp4, None, i, o));
        let mpeg4 = strings(args(false, Format::Mp4, None, i, o));
        let m4a = strings(args(true, Format::M4a, None, i, Path::new("out.m4a")));
        for a in [&x264, &mpeg4, &m4a] {
            assert_eq!(
                a[..7],
                [
                    "-hide_banner",
                    "-nostdin",
                    "-v",
                    "error",
                    "-y",
                    "-i",
                    "in.mkv"
                ]
            );
            assert!(a.windows(2).any(|w| w == ["-progress", "pipe:1"]));
            assert!(a.windows(2).any(|w| w == ["-c:a", "aac"]));
            assert_eq!(a[a.len() - 2], "-nostats");
        }
        assert!(x264.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(x264.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        assert!(mpeg4.windows(2).any(|w| w == ["-c:v", "mpeg4"]));
        assert!(!mpeg4.contains(&"libx264".into()));
        assert!(m4a.contains(&"-vn".into()) && !m4a.contains(&"-c:v".into()));
        let even = ["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2"];
        assert!(x264.windows(2).any(|w| w == even));
        assert!(mpeg4.windows(2).any(|w| w == even));
        assert!(!m4a.contains(&"-vf".into()));
        assert_eq!(m4a.last().unwrap(), "out.m4a");
        let mp3 = strings(args(true, Format::Mp3, None, i, Path::new("out.mp3")));
        let flac = strings(args(true, Format::Flac, None, i, Path::new("out.flac")));
        assert!(mp3.windows(2).any(|w| w == ["-c:a", "libmp3lame"]));
        assert!(flac.windows(2).any(|w| w == ["-c:a", "flac"]));
        for a in [&mp3, &flac] {
            assert!(a.contains(&"-vn".into()) && !a.contains(&"-c:v".into()));
            assert!(a.contains(&"-y".into()) && !a.contains(&"-vf".into()));
        }
        assert_eq!(mp3.last().unwrap(), "out.mp3");
        assert_eq!(flac.last().unwrap(), "out.flac");
    }

    #[test]
    fn mp4_size_choice_scales_down_only() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.mp4"));
        let vf = |a: Vec<OsString>| {
            let a = strings(a);
            a.iter().position(|s| s == "-vf").map(|n| a[n + 1].clone())
        };
        let capped = "scale=-2:'min(720,trunc(ih/2)*2)'";
        assert_eq!(
            vf(args(true, Format::Mp4, Some(720), i, o)).unwrap(),
            capped
        );
        assert_eq!(
            vf(args(false, Format::Mp4, Some(480), i, o)).unwrap(),
            "scale=-2:'min(480,trunc(ih/2)*2)'"
        );
        assert_eq!(
            vf(args(true, Format::Mp4, None, i, o)).unwrap(),
            "scale=trunc(iw/2)*2:trunc(ih/2)*2"
        );
        assert_eq!(vf(args(true, Format::Mp3, Some(720), i, o)), None);
    }

    #[test]
    fn converting_to_720p_makes_a_720p_file() {
        let (Some(ffmpeg), Some(ffprobe)) = (
            keel_core::find_tool("ffmpeg"),
            keel_core::find_tool("ffprobe"),
        ) else {
            eprintln!("skipped: ffmpeg or ffprobe is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        for (size, expected) in [("1920x1080", "1280,720"), ("640x360", "640,360")] {
            let src = dir.path().join(format!("{size}.mkv"));
            let status = Command::new(&ffmpeg)
                .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
                .arg(format!("testsrc=size={size}:rate=10"))
                .args(["-t", "1", "-c:v", "mpeg4"])
                .arg(&src)
                .status()
                .unwrap();
            assert!(status.success(), "ffmpeg could not make the test clip");
            run(
                std::slice::from_ref(&src),
                Format::Mp4,
                Some(720),
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
            let out = Command::new(&ffprobe)
                .args(["-v", "error", "-show_entries", "stream=width,height"])
                .args(["-of", "csv=p=0"])
                .arg(src.with_extension("mp4"))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
        }
    }

    #[test]
    fn output_name_is_reserved_before_ffmpeg_starts() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"video").unwrap();
        std::fs::write(dir.path().join("clip - converted 1.mp4"), b"keep").unwrap();
        let first = reserve_output(&clip, Format::M4a).unwrap();
        let second = reserve_output(&clip, Format::M4a).unwrap();
        assert_eq!(first, dir.path().join("clip.m4a"));
        assert_eq!(second, dir.path().join("clip - converted 1.m4a"));
        assert!(first.exists() && second.exists());
        // The input and an existing output are skipped, never reused.
        assert_eq!(
            reserve_output(&clip, Format::Mp4).unwrap(),
            dir.path().join("clip - converted 2.mp4")
        );
        assert_eq!(std::fs::read(&clip).unwrap(), b"video");
        assert_eq!(
            std::fs::read(dir.path().join("clip - converted 1.mp4")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn supported_extensions_are_local_media() {
        assert!(supported(&VPath::local("movie.MKV")));
        assert!(supported(&VPath::local("song.flac")));
        assert!(supported(&VPath::local("clip.mp4")));
        assert!(!supported(&VPath::local("notes.txt")));
        assert!(!supported(&VPath::local("photo.png")));
        assert!(!supported(&VPath::parse("sftp://host/movie.mp4").unwrap()));
        assert!(!supported(&VPath::join_archive(
            &VPath::local("videos.zip"),
            "movie.mp4"
        )));
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("holiday.mov");
        std::fs::create_dir(&folder).unwrap();
        assert!(!supported(&VPath::local(&folder)));
    }

    #[test]
    fn converts_a_clip_to_mp4_and_m4a_next_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        for format in [Format::Mp4, Format::M4a] {
            let reports = std::cell::RefCell::new(Vec::new());
            run(
                std::slice::from_ref(&clip),
                format,
                None,
                &|p| reports.borrow_mut().push(p),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(reports.borrow().last().unwrap().done_items, 1);
            assert!(reports.borrow().iter().any(|p| p.current.ends_with("%)")));
        }
        for name in ["clip - converted 1.mp4", "clip.m4a"] {
            assert!(std::fs::metadata(dir.path().join(name)).unwrap().len() > 0);
        }
    }

    #[test]
    fn converts_a_clip_to_flac_and_mp3() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let ffmpeg = keel_core::find_tool("ffmpeg").unwrap();
        let mut formats = vec![Format::Flac];
        if has_encoder(&ffmpeg, "libmp3lame") {
            formats.push(Format::Mp3);
        } else {
            eprintln!("skipped MP3: this ffmpeg has no libmp3lame");
        }
        for format in formats {
            run(
                std::slice::from_ref(&clip),
                format,
                None,
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
            let out = dir.path().join(format!("clip.{}", format.extension()));
            assert!(std::fs::metadata(out).unwrap().len() > 0);
        }
    }

    #[test]
    fn keeps_existing_outputs_and_cleans_up_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        std::fs::write(dir.path().join("clip.m4a"), b"keep").unwrap();
        let original = std::fs::read(&clip).unwrap();
        let count = || std::fs::read_dir(dir.path()).unwrap().count();
        // Cancelled before starting: nothing new.
        assert!(run(
            std::slice::from_ref(&clip),
            Format::Mp4,
            None,
            &|_| {},
            &AtomicBool::new(true)
        )
        .is_err());
        assert_eq!(count(), 2);
        // Cancelled while ffmpeg runs: the partial output is removed.
        let cancel = AtomicBool::new(false);
        let error = run(
            std::slice::from_ref(&clip),
            Format::M4a,
            None,
            &|_| cancel.store(true, Ordering::Relaxed),
            &cancel,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("clip.mp4"));
        assert_eq!(count(), 2);
        assert!(!dir.path().join("clip - converted 1.m4a").exists());
        // Uncancelled: the input and the existing output are kept, a numbered one is new.
        run(
            std::slice::from_ref(&clip),
            Format::M4a,
            None,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            std::fs::metadata(dir.path().join("clip - converted 1.m4a"))
                .unwrap()
                .len()
                > 0
        );
        assert_eq!(std::fs::read(dir.path().join("clip.m4a")).unwrap(), b"keep");
        assert_eq!(std::fs::read(&clip).unwrap(), original);
    }

    #[test]
    fn converts_an_odd_sized_clip_to_mp4() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = sized_clip(dir.path(), "161x121") else {
            return;
        };
        run(
            std::slice::from_ref(&clip),
            Format::Mp4,
            None,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = dir.path().join("clip - converted 1.mp4");
        assert!(std::fs::metadata(out).unwrap().len() > 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_an_output() {
        if keel_core::find_tool("ffmpeg").is_none() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("x.mp4");
        match Command::new("mkfifo").arg(&fifo).status() {
            Ok(s) if s.success() => {}
            _ => {
                eprintln!("skipped: mkfifo is not available");
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        let input = fifo.clone();
        std::thread::spawn(move || {
            let r = run(
                &[input],
                Format::M4a,
                None,
                &|_| {},
                &AtomicBool::new(false),
            );
            let _ = tx.send(r.is_err());
        });
        let failed = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("conversion of a named pipe hung");
        assert!(failed);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["x.mp4"]);
    }
}
