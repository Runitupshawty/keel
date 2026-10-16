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
/// the picture size for video and the sample rate and channels for audio. Cover art and data
/// tracks (camera timecode) are left out: the join does not copy them.
fn streams(v: &serde_json::Value) -> Vec<String> {
    let streams = v["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    streams
        .iter()
        .filter(|s| {
            s["codec_type"] != "data" && s["disposition"]["attached_pic"].as_i64() != Some(1)
        })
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

/// Writes the concat `list` to a new file in the temp folder: it holds absolute paths, so its
/// place does not matter, and a long output name cannot make its name too long.
fn write_list(list: &str) -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir();
    for n in 0.. {
        let p = dir.join(format!("keel-join-{}-{n}.txt", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
        {
            Ok(mut f) => {
                return match f.write_all(list.as_bytes()) {
                    Ok(()) => Ok(p),
                    Err(e) => {
                        let _ = std::fs::remove_file(&p);
                        Err(e)
                    }
                };
            }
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
    let result = (|| -> Result<()> {
        let list_path = write_list(&list).context("Could not write the list of files to join")?;
        let n = src.len();
        progress.current = format!("Joining {n} files");
        report(progress.clone());
        let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-y", "-f", "concat"]
            .into_iter()
            .chain(["-safe", "0", "-i"])
            .map(OsString::from)
            .collect();
        args.push(list_path.clone().into());
        // `V` is video that is not cover art; data tracks such as timecode are not mapped.
        let maps = ["-map", "0:V?", "-map", "0:a?", "-map", "0:s?"];
        let rest = [
            "-c",
            "copy",
            "-ignore_unknown",
            "-progress",
            "pipe:1",
            "-nostats",
        ];
        args.extend(maps.into_iter().chain(rest).map(OsString::from));
        args.push(output.clone().into());
        let joined = crate::video_convert::convert(&ffmpeg, &args, cancel, |us| {
            if total > 0.0 {
                let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                progress.current = format!("Joining {n} files ({percent:.0}%)");
                report(progress.clone());
            }
        });
        let _ = std::fs::remove_file(&list_path);
        joined
    })();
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
        let kinds: Vec<_> = streams(&v).iter().map(|s| s[..5].to_string()).collect();
        assert_eq!(kinds, ["video", "audio"]);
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

    /// Runs ffmpeg with `args`, making `dir/name`, when ffmpeg is installed.
    fn make(dir: &Path, name: &str, args: &[&str]) -> Option<PathBuf> {
        let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
            eprintln!("skipped: ffmpeg is not installed");
            return None;
        };
        let out = dir.join(name);
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y"])
            .args(args)
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make {name}");
        Some(out)
    }

    #[test]
    fn streams_skip_cover_art_and_data() {
        let v = serde_json::json!({"streams": [
            {"codec_type": "audio", "codec_name": "mp3", "sample_rate": "44100", "channels": 2},
            {"codec_type": "video", "codec_name": "mjpeg", "width": 300, "height": 300,
             "disposition": {"attached_pic": 1}},
            {"codec_type": "video", "codec_name": "h264", "width": 64, "height": 48,
             "disposition": {"attached_pic": 0}},
            {"codec_type": "data", "codec_name": "none", "codec_tag_string": "tmcd"},
        ]});
        assert_eq!(
            streams(&v),
            ["audio mp3 44100 Hz 2 channels", "video h264 64x48"]
        );
    }

    #[test]
    fn join_keeps_going_past_a_timecode_track() {
        let dir = tempfile::tempdir().unwrap();
        let mov = [
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x48:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-shortest",
            "-timecode",
            "00:00:00:00",
        ];
        let Some(a) = make(dir.path(), "a.mov", &mov) else {
            return;
        };
        let b = make(dir.path(), "b.mov", &mov).unwrap();
        let v = keel_core::ffprobe_json(&a).unwrap();
        assert!(
            v["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["codec_type"] == "data"),
            "the test clip has no timecode track"
        );
        let name = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap();
        let v = keel_core::ffprobe_json(&dir.path().join(&name)).unwrap();
        let ms = keel_core::parse_probe(&v).duration_ms.unwrap();
        assert!((1700..=2400).contains(&ms), "{ms} ms");
    }

    #[test]
    fn join_accepts_audio_with_and_without_cover_art() {
        let dir = tempfile::tempdir().unwrap();
        let tone = ["-f", "lavfi", "-i", "sine=frequency=440:duration=1"];
        let Some(plain) = make(
            dir.path(),
            "b.mp3",
            &[&tone[..], &["-c:a", "libmp3lame"]].concat(),
        ) else {
            return;
        };
        let cover = make(
            dir.path(),
            "cover.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=red:size=32x32",
                "-frames:v",
                "1",
            ],
        )
        .unwrap();
        let cover_arg = cover.to_str().unwrap();
        let with_cover = make(
            dir.path(),
            "a.mp3",
            &[
                &tone[..],
                &[
                    "-i",
                    cover_arg,
                    "-map",
                    "0:a",
                    "-map",
                    "1:v",
                    "-c:a",
                    "libmp3lame",
                ],
                &["-c:v", "png", "-disposition:v", "attached_pic"],
            ]
            .concat(),
        )
        .unwrap();
        std::fs::remove_file(&cover).unwrap();
        let name = run(&[with_cover, plain], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, "a - joined.mp3");
        assert_eq!(names(dir.path()), ["a - joined.mp3", "a.mp3", "b.mp3"]);
    }

    #[test]
    fn join_long_first_name_leaves_no_list_file() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}.mp4", "x".repeat(235));
        let Some(a) = clip(dir.path(), &long, "64x48") else {
            return;
        };
        let b = clip(dir.path(), "b.mp4", "64x48").unwrap();
        let name = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, format!("{} - joined.mp4", "x".repeat(235)));
        let mut want = vec![name, long, "b.mp4".to_string()];
        want.sort();
        assert_eq!(names(dir.path()), want);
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
