//! Joins several video or audio clips into one file, never replacing an existing path:
//! matching clips with ffmpeg's concat demuxer and stream copy, others by re-encoding them
//! through the concat filter.

use crate::i18n::tr;
use anyhow::{Context, Result};
use keel_vfs::Progress;
use std::ffi::{OsStr, OsString};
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

/// How many video and audio tracks `streams()` lists.
fn counts(streams: &[String]) -> (usize, usize) {
    let n = |kind: &str| streams.iter().filter(|s| s.starts_with(kind)).count();
    (n("video "), n("audio "))
}

/// The first picture's size rounded down to even numbers (x264 and yuv420p need that) and
/// its frame rate; 30 fps when ffprobe gives no usable rate.
fn picture(v: &serde_json::Value) -> Option<(u64, u64, String)> {
    let s = v["streams"].as_array()?.iter().find(|s| {
        s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1)
    })?;
    let even = |key: &str| s[key].as_u64().map(|n| (n & !1).max(2));
    let rate = s["r_frame_rate"]
        .as_str()
        .filter(|r| {
            let fps = r
                .split_once('/')
                .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?));
            fps.is_some_and(|f| f > 0.0 && f <= 240.0)
        })
        .unwrap_or("30");
    Some((even("width")?, even("height")?, rate.to_string()))
}

/// The `-filter_complex` that scales and pads every clip's picture to `video` (width,
/// height, rate), resamples its sound to 48 kHz stereo, and concatenates the `n` clips.
fn re_encode_filter(n: usize, video: Option<(u64, u64, &str)>, audio: bool) -> String {
    let mut f = String::new();
    let mut pads = String::new();
    for i in 0..n {
        if let Some((w, h, r)) = video {
            f += &format!(
                "[{i}:V:0]scale={w}:{h}:force_original_aspect_ratio=decrease,\
                 pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={r},format=yuv420p[v{i}];"
            );
            pads += &format!("[v{i}]");
        }
        if audio {
            f += &format!(
                "[{i}:a:0]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo[a{i}];"
            );
            pads += &format!("[a{i}]");
        }
    }
    let (v, a) = (u8::from(video.is_some()), u8::from(audio));
    let outs = format!(
        "{}{}",
        if v == 1 { "[v]" } else { "" },
        if a == 1 { "[a]" } else { "" }
    );
    f + &pads + &format!("concat=n={n}:v={v}:a={a}{outs}")
}

/// ffmpeg's arguments to re-encode `src` through `filter` into `output`; `x264` picks libx264
/// over the always-built mpeg4.
fn re_encode_args(
    src: &[PathBuf],
    filter: String,
    video: bool,
    audio: bool,
    x264: bool,
    output: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-y"].map(Into::into).into();
    for path in src {
        args.extend(["-i".into(), path.clone().into()]);
    }
    args.extend(["-filter_complex".into(), filter.into()]);
    let mut rest: Vec<&str> = Vec::new();
    if video {
        rest.extend(["-map", "[v]"]);
        rest.extend(match x264 {
            true => &["-c:v", "libx264", "-crf", "23", "-preset", "medium"][..],
            false => &["-c:v", "mpeg4", "-q:v", "5"],
        });
    }
    if audio {
        rest.extend(["-map", "[a]", "-c:a", "aac", "-b:a", "160k"]);
    }
    rest.extend(["-movflags", "+faststart", "-progress", "pipe:1", "-nostats"]);
    args.extend(rest.into_iter().map(OsString::from));
    args.push(output.into());
    args
}

/// Creates the first free `<stem> - joined[ N].<ext>` beside `first` with `create_new`.
fn reserve_output(first: &Path, ext: Option<&OsStr>) -> std::io::Result<PathBuf> {
    let stem = first
        .file_stem()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "file has no name"))?;
    for number in 1.. {
        let mut name = stem.to_os_string();
        name.push(" - joined");
        if number > 1 {
            name.push(format!(" {number}"));
        }
        if let Some(ext) = ext {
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
    anyhow::ensure!(src.len() >= 2, "{}", tr("tool_jobs.join_need_two"));
    let ffmpeg = keel_core::find_tool("ffmpeg")
        .ok_or_else(|| anyhow::anyhow!("{}", tr("tool_jobs.ffmpeg_missing_join")))?;
    anyhow::ensure!(
        keel_core::find_tool("ffprobe").is_some(),
        "{}",
        tr("tool_jobs.ffprobe_missing_join")
    );
    let mut list = String::new();
    for path in src {
        let line = std::path::absolute(path)
            .ok()
            .and_then(|p| concat_line(&p))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{}",
                    tr("tool_jobs.join_bad_path").replace("{path}", &path.display().to_string())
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
    let mut clips: Vec<Vec<String>> = Vec::new();
    let mut size = None;
    let mut total = 0.0;
    for path in src {
        let name = name_of(path);
        // A FIFO or device named like media would block ffprobe and ffmpeg.
        anyhow::ensure!(
            std::fs::metadata(path).is_ok_and(|m| m.is_file()),
            "{}",
            tr("tool_jobs.unsupported_media").replace("{path}", &path.display().to_string())
        );
        progress.current = tr("tool_jobs.checking").replace("{name}", &name);
        report(progress.clone());
        let v = keel_core::ffprobe_json(path)
            .with_context(|| tr("tool_jobs.read_failed").replace("{name}", &name))?;
        total += keel_core::parse_probe(&v).duration_ms.unwrap_or(0) as f64 / 1000.0;
        let these = streams(&v);
        anyhow::ensure!(
            counts(&these) != (0, 0),
            "{}",
            tr("tool_jobs.join_nothing").replace("{name}", &name)
        );
        if clips.is_empty() {
            size = picture(&v);
        }
        clips.push(these);
        anyhow::ensure!(!cancelled(), "operation cancelled");
    }
    let copy = clips.iter().all(|c| *c == clips[0]);
    let first = name_of(&src[0]);
    let (video, audio) = counts(&clips[0]);
    let (video, audio) = (video > 0, audio > 0);
    if !copy {
        for (path, c) in src.iter().zip(&clips) {
            let name = name_of(path);
            let (v, a) = counts(c);
            let say = |key: &str| tr(key).replace("{name}", &name).replace("{first}", &first);
            anyhow::ensure!(
                v <= 1 && a <= 1,
                "{}",
                say("tool_jobs.join_tracks")
                    .replace("{video}", &v.to_string())
                    .replace("{audio}", &a.to_string())
            );
            anyhow::ensure!(
                (v > 0) == video,
                "{}",
                say(if video {
                    "tool_jobs.join_picture_missing"
                } else {
                    "tool_jobs.join_picture_extra"
                })
            );
            anyhow::ensure!(
                (a > 0) == audio,
                "{}",
                say(if audio {
                    "tool_jobs.join_sound_missing"
                } else {
                    "tool_jobs.join_sound_extra"
                })
            );
        }
    }
    let ext = match (copy, video) {
        (true, _) => src[0].extension(),
        (false, true) => Some(OsStr::new("mp4")),
        (false, false) => Some(OsStr::new("m4a")),
    };
    let output = reserve_output(&src[0], ext).with_context(|| {
        tr("tool_jobs.output_failed").replace("{path}", &src[0].display().to_string())
    })?;
    let out_name = name_of(&output);
    let result = if copy {
        (|| -> Result<()> {
            let list_path = write_list(&list).context(tr("tool_jobs.join_list_failed"))?;
            let n = src.len();
            progress.current = tr("tool_jobs.joining").replace("{n}", &n.to_string());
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
                    progress.current = tr("tool_jobs.joining_percent")
                        .replace("{n}", &n.to_string())
                        .replace("{percent}", &format!("{percent:.0}"));
                    report(progress.clone());
                }
            });
            let _ = std::fs::remove_file(&list_path);
            joined
        })()
    } else {
        let n = src.len();
        progress.current = tr("tool_jobs.re_encoding").replace("{n}", &n.to_string());
        report(progress.clone());
        let picture = size.as_ref().map(|(w, h, r)| (*w, *h, r.as_str()));
        anyhow::ensure!(
            !video || picture.is_some(),
            "{}",
            tr("tool_jobs.picture_size_failed").replace("{first}", &first)
        );
        let filter = re_encode_filter(n, picture, audio);
        let x264 = crate::video_convert::has_encoder(&ffmpeg, "libx264");
        let args = re_encode_args(src, filter, video, audio, x264, &output);
        crate::video_convert::convert(&ffmpeg, &args, cancel, |us| {
            if total > 0.0 {
                let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                progress.current = tr("tool_jobs.re_encoding_percent")
                    .replace("{n}", &n.to_string())
                    .replace("{percent}", &format!("{percent:.0}"));
                report(progress.clone());
            }
        })
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&output);
        return Err(e).with_context(|| tr("tool_jobs.join_failed").replace("{name}", &out_name));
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

    /// The output's picture size and duration in ms.
    fn size_and_ms(path: &Path) -> (String, u64) {
        let v = keel_core::ffprobe_json(path).unwrap();
        let (w, h, _) = picture(&v).unwrap();
        (
            format!("{w}x{h}"),
            keel_core::parse_probe(&v).duration_ms.unwrap(),
        )
    }

    #[test]
    fn joins_clips_of_different_sizes_by_re_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let Some(a) = clip(dir.path(), "a.mov", "320x240") else {
            return;
        };
        let b = clip(dir.path(), "b.mp4", "160x120").unwrap();
        let name = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, "a - joined.mp4");
        let out = dir.path().join(&name);
        let (size, ms) = size_and_ms(&out);
        assert_eq!(size, "320x240");
        assert!((1700..=2400).contains(&ms), "{ms} ms");
        let v = keel_core::ffprobe_json(&out).unwrap();
        let kinds: Vec<_> = streams(&v).iter().map(|s| s[..5].to_string()).collect();
        assert_eq!(kinds, ["video", "audio"]);
        assert_eq!(names(dir.path()), ["a - joined.mp4", "a.mov", "b.mp4"]);
    }

    #[test]
    fn joins_audio_files_of_different_formats_by_re_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let tone = ["-f", "lavfi", "-i", "sine=frequency=440:duration=1"];
        let Some(mp3) = make(
            dir.path(),
            "a.mp3",
            &[&tone[..], &["-c:a", "libmp3lame"]].concat(),
        ) else {
            return;
        };
        let wav = make(dir.path(), "b.wav", &[&tone[..], &["-ac", "1"]].concat()).unwrap();
        let name = run(&[mp3, wav], &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(name, "a - joined.m4a");
        let v = keel_core::ffprobe_json(&dir.path().join(&name)).unwrap();
        let ms = keel_core::parse_probe(&v).duration_ms.unwrap();
        assert!((1700..=2400).contains(&ms), "{ms} ms");
        assert_eq!(streams(&v), ["audio aac 48000 Hz 2 channels"]);
    }

    #[test]
    fn refuses_a_mix_of_clips_with_and_without_sound() {
        let dir = tempfile::tempdir().unwrap();
        let Some(a) = clip(dir.path(), "a.mp4", "64x48") else {
            return;
        };
        let b = make(
            dir.path(),
            "b.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=64x48:rate=25",
                "-c:v",
                "mpeg4",
            ],
        )
        .unwrap();
        let err = run(&[a, b], &|_| {}, &AtomicBool::new(false)).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "b.mp4 has no sound and a.mp4 has; join clips that all have sound or all have none"
            ),
            "{err:#}"
        );
        assert_eq!(names(dir.path()), ["a.mp4", "b.mp4"]);
    }

    #[test]
    fn re_encode_filter_scales_pads_and_concats_every_clip() {
        let both = re_encode_filter(2, Some((320, 240, "25/1")), true);
        let v = |i: usize| {
            format!(
                "[{i}:V:0]scale=320:240:force_original_aspect_ratio=decrease,\
                 pad=320:240:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=25/1,format=yuv420p[v{i}];"
            )
        };
        let a = |i: usize| {
            format!(
                "[{i}:a:0]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo[a{i}];"
            )
        };
        assert_eq!(
            both,
            format!(
                "{}{}{}{}[v0][a0][v1][a1]concat=n=2:v=1:a=1[v][a]",
                v(0),
                a(0),
                v(1),
                a(1)
            )
        );
        assert_eq!(
            re_encode_filter(2, None, true),
            format!("{}{}[a0][a1]concat=n=2:v=0:a=1[a]", a(0), a(1))
        );
        assert!(re_encode_filter(3, Some((2, 2, "30")), false)
            .ends_with("[v0][v1][v2]concat=n=3:v=1:a=0[v]"));
        let args = re_encode_args(
            &[PathBuf::from("a.mp4"), PathBuf::from("b.mp4")],
            "F".into(),
            true,
            true,
            false,
            Path::new("o.mp4"),
        );
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args.join(" "),
            "-hide_banner -nostdin -y -i a.mp4 -i b.mp4 -filter_complex F -map [v] -c:v mpeg4 \
             -q:v 5 -map [a] -c:a aac -b:a 160k -movflags +faststart -progress pipe:1 -nostats \
             o.mp4"
        );
    }

    #[test]
    fn picture_rounds_to_even_and_falls_back_to_30_fps() {
        let v = serde_json::json!({"streams": [
            {"codec_type": "video", "width": 300, "height": 300, "r_frame_rate": "25/1",
             "disposition": {"attached_pic": 1}},
            {"codec_type": "video", "width": 641, "height": 361, "r_frame_rate": "0/0"},
        ]});
        assert_eq!(picture(&v), Some((640, 360, "30".to_string())));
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

    #[test]
    fn join_errors_follow_the_window_language() {
        let go = || {
            run(&[PathBuf::from("a.mp4")], &|_| {}, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
        };
        crate::i18n::set("es");
        let spanish = go();
        crate::i18n::set("en");
        assert_eq!(spanish, "Selecciona dos o más archivos para unir");
        assert_eq!(go(), "Select two or more files to join");
    }
}
