//! Joins several video or audio clips into one file with ffmpeg's concat demuxer and stream
//! copy: no re-encoding, and never replacing an existing path.

use anyhow::{Context, Result};
use keel_vfs::Progress;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The concat list line for `path`; `None` when the line-based list cannot hold it.
fn concat_line(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    if s.contains(['\n', '\r']) {
        return None;
    }
    Some(format!("file '{}'\n", s.replace('\'', r"'\''")))
}

/// What must match between clips for a stream copy: per stream, its kind and codec, plus
/// the picture size for video and the sample rate and channels for audio.
fn streams(v: &serde_json::Value) -> Vec<String> {
    let streams = v["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    streams
        .iter()
        .map(|s| {
            let f = |key: &str| match &s[key] {
                serde_json::Value::String(t) => t.clone(),
                serde_json::Value::Null => "?".into(),
                other => other.to_string(),
            };
            match f("codec_type").as_str() {
                "video" => format!("video {} {}x{}", f("codec_name"), f("width"), f("height")),
                "audio" => format!(
                    "audio {} {} Hz {} channels",
                    f("codec_name"),
                    f("sample_rate"),
                    f("channels")
                ),
                kind => format!("{kind} {}", f("codec_name")),
            }
        })
        .collect()
}

/// Creates the first free `<stem> - joined[ N].<ext>` beside `first` with `create_new`.
fn reserve_output(first: &Path) -> std::io::Result<PathBuf> {
    let stem = first
        .file_stem()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "file has no name"))?;
    for number in 1.. {
        let mut name = stem.to_os_string();
        name.push(" - joined");
        if number > 1 {
            name.push(format!(" {number}"));
        }
        if let Some(ext) = first.extension() {
            name.push(".");
            name.push(ext);
        }
        let p = first.with_file_name(name);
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

/// Joins `src` in this order into a new file beside the first; returns the new file's name.
pub fn run(src: &[PathBuf], report: &dyn Fn(Progress), cancel: &AtomicBool) -> Result<String> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    anyhow::ensure!(!cancelled(), "operation cancelled");
    anyhow::ensure!(src.len() >= 2, "Select two or more files to join");
    let ffmpeg = keel_core::find_tool("ffmpeg")
        .ok_or_else(|| anyhow::anyhow!("ffmpeg was not found; install it to join media"))?;
    anyhow::ensure!(
        keel_core::find_tool("ffprobe").is_some(),
        "ffprobe was not found; install ffmpeg to join media"
    );
    let mut list = String::new();
    for path in src {
        let line = std::path::absolute(path)
            .ok()
            .and_then(|p| concat_line(&p))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} cannot be joined: its path has a line break or is not valid UTF-8",
                    path.display()
                )
            })?;
        list.push_str(&line);
    }
    let name_of = |p: &Path| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let mut progress = Progress {
        total_items: 1,
        ..Progress::default()
    };
    let mut first: Option<Vec<String>> = None;
    let mut total = 0.0;
    for path in src {
        let name = name_of(path);
        // A FIFO or device named like media would block ffprobe and ffmpeg.
        anyhow::ensure!(
            std::fs::metadata(path).is_ok_and(|m| m.is_file()),
            "Unsupported local video or audio file: {}",
            path.display()
        );
        progress.current = format!("Checking {name}");
        report(progress.clone());
        let v = keel_core::ffprobe_json(path).with_context(|| format!("Could not read {name}"))?;
        total += keel_core::parse_probe(&v).duration_ms.unwrap_or(0) as f64 / 1000.0;
        let these = streams(&v);
        anyhow::ensure!(!these.is_empty(), "{name} has no video or audio to join");
        match &first {
            None => first = Some(these),
            Some(want) => anyhow::ensure!(
                *want == these,
                "{name} does not match {}: it has {}, not {}; join only clips with the same \
                 codecs, picture size and sound format",
                name_of(&src[0]),
                these.join(", "),
                want.join(", ")
            ),
        }
        anyhow::ensure!(!cancelled(), "operation cancelled");
    }
    let output = reserve_output(&src[0])
        .with_context(|| format!("Could not create the output for {}", src[0].display()))?;
    let out_name = name_of(&output);
    let list_path = output.with_file_name(format!(".{out_name}.keel-join.txt"));
    let mut made_list = false;
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&list_path)
            .context("Could not write the list of files to join")?;
        made_list = true;
        file.write_all(list.as_bytes())
            .context("Could not write the list of files to join")?;
        drop(file);
        let n = src.len();
        progress.current = format!("Joining {n} files");
        report(progress.clone());
        let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-f", "concat"]
            .into_iter()
            .chain(["-safe", "0", "-i"])
            .map(OsString::from)
            .collect();
        args.push(list_path.clone().into());
        args.extend(
            ["-map", "0", "-c", "copy", "-progress", "pipe:1", "-nostats"].map(OsString::from),
        );
        args.push(output.clone().into());
        crate::video_convert::convert(&ffmpeg, &args, cancel, |us| {
            if total > 0.0 {
                let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                progress.current = format!("Joining {n} files ({percent:.0}%)");
                report(progress.clone());
            }
        })
    })();
    if made_list {
        let _ = std::fs::remove_file(&list_path);
    }
    if let Err(e) = result {
        let _ = std::fs::remove_file(&output);
        return Err(e).with_context(|| format!("Could not join into {out_name}"));
    }
    Ok(out_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A 1 s clip `name` of `size` with a test picture and a tone, when ffmpeg is installed.
    fn clip(dir: &Path, name: &str, size: &str) -> Option<PathBuf> {
        let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
            eprintln!("skipped: ffmpeg is not installed");
            return None;
        };
        let out = dir.join(name);
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc=duration=1:size={size}:rate=25"))
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test clip");
        Some(out)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn concat_line_escapes_quotes() {
        assert_eq!(
            concat_line(Path::new("/m/it's.mp4")).unwrap(),
            "file '/m/it'\\''s.mp4'\n"
        );
        assert!(concat_line(Path::new("/m/a\nb.mp4")).is_none());
        assert!(concat_line(Path::new("/m/a\rb.mp4")).is_none());
    }

    #[test]
    fn joins_two_clips_into_one_with_their_summed_duration() {
        let dir = tempfile::tempdir().unwrap();
        let Some(a) = clip(dir.path(), "a.mp4", "64x48") else {
            return;
        };
        let b = clip(dir.path(), "b.mp4", "64x48").unwrap();
        let name = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, "a - joined.mp4");
        let v = keel_core::ffprobe_json(&dir.path().join(&name)).unwrap();
        let ms = keel_core::parse_probe(&v).duration_ms.unwrap();
        assert!((1700..=2400).contains(&ms), "{ms} ms");
        assert_eq!(names(dir.path()), ["a - joined.mp4", "a.mp4", "b.mp4"]);
    }

    #[test]
    fn join_refuses_clips_that_do_not_match() {
        let dir = tempfile::tempdir().unwrap();
        let Some(a) = clip(dir.path(), "a.mp4", "64x48") else {
            return;
        };
        let b = clip(dir.path(), "b.mp4", "32x24").unwrap();
        let err = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap_err();
        assert!(
            format!("{err:#}").contains("b.mp4 does not match a.mp4"),
            "{err:#}"
        );
        assert_eq!(names(dir.path()), ["a.mp4", "b.mp4"]);
    }

    #[test]
    fn join_never_replaces_an_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let Some(a) = clip(dir.path(), "a.mp4", "64x48") else {
            return;
        };
        let b = clip(dir.path(), "b.mp4", "64x48").unwrap();
        let taken = dir.path().join("a - joined.mp4");
        std::fs::write(&taken, b"keep me").unwrap();
        let name = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, "a - joined 2.mp4");
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
        assert_eq!(
            names(dir.path()),
            ["a - joined 2.mp4", "a - joined.mp4", "a.mp4", "b.mp4"]
        );
    }

    #[test]
    fn join_cancelled_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let src: Vec<_> = ["a.mp4", "b.mp4"]
            .map(|n| {
                let p = dir.path().join(n);
                std::fs::write(&p, b"clip").unwrap();
                p
            })
            .into();
        let err = run(&src, &|_| {}, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.to_string(), "operation cancelled");
        assert_eq!(names(dir.path()), ["a.mp4", "b.mp4"]);
    }
}
