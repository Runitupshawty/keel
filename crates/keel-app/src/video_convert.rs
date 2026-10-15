//! Local video and audio conversion with ffmpeg: new sibling files, never replacing an
//! existing path.

use crate::keys::Action;
use anyhow::{Context, Result};
use keel_vfs::{Progress, VPath};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Mp4,
    M4a,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::M4a => "m4a",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4 video (H.264, AAC)",
            Self::M4a => "M4A audio (AAC)",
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
pub fn args(ffmpeg_has_x264: bool, format: Format, input: &Path, output: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"]
        .map(OsString::from)
        .into();
    a.push(input.into());
    let rest: &[&str] = match format {
        Format::Mp4 if ffmpeg_has_x264 => &[
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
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
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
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

fn has_x264(ffmpeg: &Path) -> bool {
    static X264: OnceLock<bool> = OnceLock::new();
    *X264.get_or_init(|| {
        command(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("libx264"))
    })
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
}

impl ConvertDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            format: Format::Mp4,
        }
    }
}

pub fn ui(ui: &mut egui::Ui, d: &mut ConvertDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong("Convert video or audio");
    ui.label(format!(
        "Convert {} beside the originals",
        crate::jobs::items(d.src.len())
    ));
    for f in [Format::Mp4, Format::M4a] {
        ui.radio_value(&mut d.format, f, f.label());
    }
    ui.weak("Uses ffmpeg. Existing files are kept. M4A keeps only the first audio track.");
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.button("Convert");
        crate::a11y::first_focus(&go);
        if go.clicked() {
            out = Some(Action::ConvertMedia {
                src: d.src.clone(),
                format: d.format,
            });
        }
        *cancel |= ui.button("Cancel").clicked();
    });
    out
}

pub fn run(
    src: &[PathBuf],
    format: Format,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<()> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    anyhow::ensure!(!cancelled(), "operation cancelled");
    let ffmpeg = keel_core::find_tool("ffmpeg")
        .ok_or_else(|| anyhow::anyhow!("ffmpeg was not found; install it to convert media"))?;
    let x264 = has_x264(&ffmpeg);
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
            convert(&ffmpeg, &args(x264, format, path, &output), cancel, |us| {
                if let Some(total) = total {
                    let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                    progress.current = format!("Converting {name} ({percent:.0}%)");
                    report(progress.clone());
                }
            })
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
    let errors = errors.join().unwrap_or_default();
    anyhow::ensure!(
        !stopped && !cancel.load(Ordering::Relaxed),
        "operation cancelled"
    );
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
        let x264 = strings(args(true, Format::Mp4, i, o));
        let mpeg4 = strings(args(false, Format::Mp4, i, o));
        let m4a = strings(args(true, Format::M4a, i, Path::new("out.m4a")));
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
            let r = run(&[input], Format::M4a, &|_| {}, &AtomicBool::new(false));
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
