//! Local video and audio conversion with ffmpeg: new sibling files, never replacing an
//! existing path.

use crate::i18n::tr;
use crate::image_convert::Crop;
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
    /// Opus audio in Ogg.
    Opus,
    Flac,
    Wav,
    Webm,
    Gif,
    /// One frame, at the trim's start, as a PNG image.
    Png,
    /// Matroska with every stream copied as is: no re-encoding.
    Mkv,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::M4a => "m4a",
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Webm => "webm",
            Self::Gif => "gif",
            Self::Png => "png",
            Self::Mkv => "mkv",
        }
    }

    /// The dialog's name for the format, in the interface language.
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::Mp4 => "video_convert.mp4",
            Self::M4a => "video_convert.m4a",
            Self::Mp3 => "video_convert.mp3",
            Self::Opus => "video_convert.opus",
            Self::Flac => "video_convert.flac",
            Self::Wav => "video_convert.wav",
            Self::Webm => "video_convert.webm",
            Self::Gif => "video_convert.gif",
            Self::Png => "video_convert.png",
            Self::Mkv => "video_convert.mkv",
        })
    }
}

const EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp",
    "mp3", "wav", "flac", "ogg", "opus", "m4a", "aac", "wma", "aiff",
];

/// Audio-only extensions: nothing to make a GIF or PNG from.
const AUDIO_ONLY: &[&str] = &[
    "mp3", "wav", "flac", "ogg", "opus", "m4a", "aac", "wma", "aiff",
];

fn audio_only(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_ONLY.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn supported(path: &VPath) -> bool {
    path.to_local_path().is_some_and(|p| {
        !p.is_dir()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
    })
}

/// The part of each file to keep, in milliseconds; `None` keeps the start or the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trim {
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
}

impl Trim {
    /// The dialog's two fields; the end must come after the start. The error is in the
    /// interface language (UI thread only; run() checks again in English).
    pub fn parse(start: &str, end: &str) -> Result<Self, String> {
        let trim = Self {
            start_ms: parse_time(start)?,
            end_ms: parse_time(end)?,
        };
        if trim.valid() {
            Ok(trim)
        } else {
            Err(tr("video_convert.bad_order").into())
        }
    }

    fn valid(self) -> bool {
        self.end_ms.is_none_or(|e| e > self.start_ms.unwrap_or(0))
    }
}

/// Milliseconds from `SS`, `MM:SS` or `HH:MM:SS`, the seconds with up to three decimals;
/// blank is `None`. The error is in the interface language.
pub fn parse_time(text: &str) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let bad = || tr("video_convert.bad_time").replace("{text}", text);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let fields: Vec<&str> = text.split(':').collect();
    let (last, rest) = fields.split_last().ok_or_else(bad)?;
    if rest.len() > 2 {
        return Err(bad());
    }
    let (whole, frac) = match last.split_once('.') {
        Some((w, f)) if digits(f) && f.len() <= 3 => (w, f),
        Some(_) => return Err(bad()),
        None => (*last, ""),
    };
    let mut secs: u64 = 0;
    for (i, field) in rest.iter().copied().chain([whole]).enumerate() {
        let n: u64 = field
            .parse()
            .ok()
            .filter(|_| digits(field))
            .ok_or_else(bad)?;
        if i > 0 && n >= 60 {
            return Err(bad());
        }
        secs = secs
            .checked_mul(60)
            .and_then(|s| s.checked_add(n))
            .ok_or_else(bad)?;
    }
    // ffmpeg keeps times as i64 microseconds; anything larger fails every file.
    if secs > i64::MAX as u64 / 1_000_000 {
        return Err(bad());
    }
    let ms: u64 = format!("{frac:0<3}").parse().unwrap_or(0);
    secs.checked_mul(1000)
        .and_then(|s| s.checked_add(ms))
        .map(Some)
        .ok_or_else(bad)
}

/// How to turn the picture: 90° clockwise, 90° counter-clockwise or 180°.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Turn {
    #[default]
    #[value(skip)]
    None,
    Right,
    Left,
    Half,
}

impl Turn {
    /// The dialog's name for the turn, in the interface language.
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::None => "video_convert.turn_none",
            Self::Right => "video_convert.turn_right",
            Self::Left => "video_convert.turn_left",
            Self::Half => "video_convert.turn_half",
        })
    }

    /// The filter put before the scale, with its trailing comma.
    fn filter(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Right => "transpose=1,",
            Self::Left => "transpose=2,",
            Self::Half => "hflip,vflip,",
        }
    }
}

/// File size against picture and sound quality for MP4 and WebM, and against sound for M4A,
/// MP3 and Opus; FLAC, WAV, GIF, PNG and MKV ignore it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Quality {
    Smaller,
    #[default]
    Standard,
    Better,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::Smaller, Self::Standard, Self::Better];

    /// The dialog's name for the quality, in the interface language.
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::Smaller => "video_convert.quality_smaller",
            Self::Standard => "video_convert.quality_standard",
            Self::Better => "video_convert.quality_better",
        })
    }
}

/// How fast the result plays; the sound keeps its pitch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Speed {
    #[default]
    #[value(name = "1")]
    Normal,
    #[value(name = "0.5")]
    Half,
    #[value(name = "1.5")]
    OneAndHalf,
    #[value(name = "2")]
    Double,
}

impl Speed {
    pub const ALL: [Self; 4] = [Self::Half, Self::Normal, Self::OneAndHalf, Self::Double];

    /// How many times faster than the original the result plays.
    pub fn factor(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Half => 0.5,
            Self::OneAndHalf => 1.5,
            Self::Double => 2.0,
        }
    }

    /// The dialog's name for the speed, in the interface language.
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::Normal => "video_convert.speed_normal",
            Self::Half => "video_convert.speed_half",
            Self::OneAndHalf => "video_convert.speed_one_and_half",
            Self::Double => "video_convert.speed_double",
        })
    }
}

/// Whether `format` re-encodes, so the speed applies (MKV only copies, PNG is one frame).
pub fn takes_speed(format: Format) -> bool {
    !matches!(format, Format::Mkv | Format::Png)
}

/// `edit`'s speed as `format` takes it.
fn speed(format: Format, edit: Edit) -> Speed {
    if takes_speed(format) {
        edit.speed
    } else {
        Speed::Normal
    }
}

/// Edits to the picture and sound of MP4, WebM and GIF outputs (MKV takes only the mute);
/// audio formats take only the quality (M4A, MP3 and Opus) and the even volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub turn: Turn,
    pub quality: Quality,
    /// Leave the sound out (GIF never has any).
    pub mute: bool,
    /// Bring the sound to a common loudness; only formats that re-encode sound take it.
    pub even_volume: bool,
    /// A centred cut to a shape; only formats that re-encode the picture take it.
    pub crop: Crop,
    /// Faster or slower playback; formats that re-encode take it.
    pub speed: Speed,
}

/// Whether `format` re-encodes the picture, so the crop applies to it (MKV only copies).
pub fn takes_crop(format: Format) -> bool {
    matches!(
        format,
        Format::Mp4 | Format::Webm | Format::Gif | Format::Png
    )
}

/// The ffmpeg crop put after the turn, with its trailing comma: the largest centred rect of
/// the shape, its long side along the turned picture's long side (as Convert image does).
fn crop_filter(crop: Crop) -> String {
    let (l, s) = match crop {
        Crop::None => return String::new(),
        Crop::Square => (1, 1),
        Crop::FourThree => (4, 3),
        Crop::ThreeTwo => (3, 2),
        Crop::SixteenNine => (16, 9),
    };
    // Quoted so the commas stay inside the expressions; multiply first so whole sizes stay exact.
    format!(
        "crop=w='if(gte(iw,ih),min(iw,ih*{l}/{s}),min(iw,ih*{s}/{l}))':\
         h='if(gte(iw,ih),min(ih,iw*{s}/{l}),min(ih,iw*{l}/{s}))',"
    )
}

/// Whether `format` re-encodes the sound, so "Even out the volume" applies to it.
pub fn takes_even_volume(format: Format) -> bool {
    matches!(
        format,
        Format::Mp4
            | Format::M4a
            | Format::Mp3
            | Format::Opus
            | Format::Flac
            | Format::Wav
            | Format::Webm
    )
}

/// Whether `edit`'s mute takes the sound out of `format` (audio formats ignore it).
fn mutes(format: Format, edit: Edit) -> bool {
    edit.mute && matches!(format, Format::Mp4 | Format::Webm | Format::Mkv)
}

/// `ms` as ffmpeg seconds, `12.345`, the same in every locale.
fn secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// The ffmpeg command line; `-y` writes over `output`, which `reserve_output` created empty.
/// `max_height` caps an MP4's, WebM's or GIF's height (keeping its shape); audio formats ignore it.
/// The trim's start seeks the input (`-ss` before `-i`), its end limits the output's length.
/// The edit's turn comes before the crop and the scale, so sizes stay even after a 90° swap.
/// `remux` is the input's ffprobe stream list, used only by MKV; empty when unknown.
#[allow(clippy::too_many_arguments)]
pub fn args(
    ffmpeg_has_x264: bool,
    format: Format,
    max_height: Option<u32>,
    trim: Trim,
    edit: Edit,
    input: &Path,
    output: &Path,
    remux: &[StreamInfo],
) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-v", "error", "-y"]
        .map(OsString::from)
        .into();
    if let Some(start) = trim.start_ms {
        a.extend(["-ss".into(), secs(start).into()]);
    }
    a.extend(["-i".into(), input.into()]);
    let k = speed(format, edit).factor();
    // A PNG is one frame: the end does not apply.
    if let Some(end) = trim.end_ms.filter(|_| format != Format::Png) {
        let length = end.saturating_sub(trim.start_ms.unwrap_or(0));
        // An output -t counts output time, which the speed shortens or stretches.
        let length = (length as f64 / k).round() as u64;
        a.extend(["-t".into(), secs(length).into()]);
    }
    // Rust formats floats with '.' in every locale: "0.5", "1.5", "2".
    let setpts = if k == 1.0 {
        String::new()
    } else {
        format!("setpts=PTS/{k},")
    };
    if format == Format::Png {
        // PNG takes any size: no even rounding, and no filter at all when nothing changes.
        let scale = max_height.map(|h| format!("scale=-1:'min({h},ih)'"));
        let vf = format!(
            "{}{}{}",
            edit.turn.filter(),
            crop_filter(edit.crop),
            scale.unwrap_or_default()
        );
        let vf = vf.trim_end_matches(',');
        if !vf.is_empty() {
            a.extend(["-vf".into(), vf.into()]);
        }
    } else if matches!(format, Format::Mp4 | Format::Webm | Format::Gif) {
        // Even sizes for yuv420p; -2 keeps the aspect with an even width, min() never upscales.
        let scale = match max_height {
            None => "scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string(),
            Some(h) => format!("scale=-2:'min({h},trunc(ih/2)*2)'"),
        };
        let scale = format!("{}{}{scale}", edit.turn.filter(), crop_filter(edit.crop));
        a.push("-vf".into());
        a.push(if format == Format::Gif {
            // One palette made from the whole clip keeps GIF colours close to the original.
            // The speed goes before fps=10, so a faster GIF keeps 10 frames a second.
            format!(
                "{setpts}fps=10,{scale}:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse"
            )
            .into()
        } else {
            format!("{scale},{setpts}").trim_end_matches(',').into()
        });
    }
    // Encoder levels for libx264 -crf, mpeg4 -q:v and libvpx-vp9 -crf; lower is better.
    let (x264, mpeg4, vp9) = match edit.quality {
        Quality::Smaller => ("28", "6", "38"),
        Quality::Standard => ("23", "3", "32"),
        Quality::Better => ("18", "2", "24"),
    };
    // Sound levels: M4A's AAC bitrate, MP3's libmp3lame -q:a (lower is better), MP4's AAC
    // and WebM's and Opus's Opus bitrate.
    let (m4a, mp3, mp4_sound, opus) = match edit.quality {
        Quality::Smaller => ("128k", "5", "128k", "96k"),
        Quality::Standard => ("192k", "2", "160k", "128k"),
        Quality::Better => ("256k", "0", "256k", "192k"),
    };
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
            x264,
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            mp4_sound,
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
            mpeg4,
            "-c:a",
            "aac",
            "-b:a",
            mp4_sound,
            "-movflags",
            "+faststart",
        ],
        Format::M4a => &["-vn", "-map", "0:a:0", "-c:a", "aac", "-b:a", m4a],
        Format::Mp3 => &["-vn", "-map", "0:a:0", "-c:a", "libmp3lame", "-q:a", mp3],
        Format::Opus => &["-vn", "-map", "0:a:0", "-c:a", "libopus", "-b:a", opus],
        Format::Flac => &["-vn", "-map", "0:a:0", "-c:a", "flac"],
        Format::Wav => &["-vn", "-map", "0:a:0", "-c:a", "pcm_s16le"],
        // An audio-only input maps no video and becomes Opus audio in WebM.
        Format::Webm => &[
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "0",
            "-crf",
            vp9,
            "-row-mt",
            "1",
            "-c:a",
            "libopus",
            "-b:a",
            opus,
        ],
        Format::Gif => &["-an", "-map", "0:v:0", "-loop", "0"],
        Format::Png => &[
            "-an",
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-update",
            "1",
            "-c:v",
            "png",
        ],
        // Every stream as is; Matroska refuses data streams (a MOV's timecode track).
        Format::Mkv if edit.mute => &["-map", "0", "-map", "-0:a", "-map", "-0:d?", "-c", "copy"],
        Format::Mkv => &["-map", "0", "-map", "-0:d?", "-c", "copy"],
    };
    if mutes(format, edit) && format != Format::Mkv {
        // MP4's and WebM's flags all come in pairs: drop the sound's map and codec settings.
        let picture = rest
            .chunks(2)
            .filter(|pair| pair[1] != "0:a:0?" && !pair[0].ends_with(":a"));
        a.extend(picture.flatten().map(OsString::from));
        a.push("-an".into());
    } else {
        a.extend(rest.iter().map(OsString::from));
    }
    // The formats that take the even volume are the ones that re-encode sound.
    if takes_even_volume(format) && !mutes(format, edit) {
        let mut af = Vec::new();
        if k != 1.0 {
            // atempo keeps the first PTS unscaled; scale it like setpts so late sound stays in step.
            af.push(format!("atempo={k},asetpts=PTS-STARTPTS+STARTPTS/{k}"));
        }
        if edit.even_volume {
            // shortcut: single-pass loudnorm, and 44.1 kHz sources become 48 kHz (loudnorm
            // resamples to 192 kHz); a two-pass measure or keeping the source rate is the upgrade.
            // loudnorm emits sound under 3 s as one frame, over FLAC's 65535-sample block limit,
            // so asetnsamples splits it into 4608-sample frames.
            af.push("loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000,asetnsamples=n=4608:p=0".into());
        }
        if !af.is_empty() {
            a.extend(["-af".into(), af.join(",").into()]);
        }
    }
    if format == Format::Mkv {
        a.extend(mkv_stream_fixes(trim, remux));
    }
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
pub(crate) fn has_encoder(ffmpeg: &Path, name: &str) -> bool {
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

/// Whether `format` can be made with this ffmpeg.
fn can_make(ffmpeg: &Path, format: Format) -> bool {
    makes(format, |name| has_encoder(ffmpeg, name))
}

/// The encoders `format` needs beyond those built into every ffmpeg; builds often leave
/// these out.
fn needs(format: Format) -> &'static [&'static str] {
    match format {
        Format::Mp3 => &["libmp3lame"],
        Format::Opus => &["libopus"],
        Format::Webm => &["libvpx-vp9", "libopus"],
        Format::Png => &["png"],
        _ => &[],
    }
}

/// Whether `format` can be made by an ffmpeg that has the encoders `has` says it has.
fn makes(format: Format, has: impl Fn(&str) -> bool) -> bool {
    needs(format).iter().all(|name| has(name))
}

/// Subtitle codecs Matroska holds as they are; mov_text is turned into SRT instead.
const MKV_SUBTITLES: &[&str] = &[
    "subrip",
    "ass",
    "ssa",
    "webvtt",
    "text",
    "hdmv_pgs_subtitle",
    "dvd_subtitle",
    "dvb_subtitle",
];

/// The MKV remux's per-stream exceptions to `-map 0 -c copy`: subtitles Matroska cannot
/// hold are dropped, MP4 text subtitles become SRT, and a trimmed remux drops cover art,
/// whose t=0 packet would sit at -start and shift every other stream by the start.
fn mkv_stream_fixes(trim: Trim, streams: &[StreamInfo]) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    // Position among the output's subtitle streams, which `-c:s:<k>` counts.
    let mut k = 0;
    for s in streams {
        let drop = if s.kind == "subtitle" {
            s.codec != "mov_text" && !MKV_SUBTITLES.contains(&s.codec.as_str())
        } else {
            s.cover && trim.start_ms.is_some()
        };
        if drop {
            a.extend(["-map".into(), format!("-0:{}", s.index).into()]);
        } else if s.kind == "subtitle" {
            if s.codec == "mov_text" {
                a.extend([format!("-c:s:{k}").into(), "srt".into()]);
            }
            k += 1;
        }
    }
    a
}

/// One stream from ffprobe's `streams` list.
#[derive(Clone, Debug, Default)]
pub struct StreamInfo {
    pub index: usize,
    /// ffprobe's codec_type: video, audio, subtitle, data, attachment.
    pub kind: String,
    pub codec: String,
    /// Attached picture (cover art).
    pub cover: bool,
}

/// What one ffprobe run says about a file; the fields are `None` or empty when ffprobe is
/// missing or cannot read it.
struct Probe {
    /// Seconds of media.
    duration: Option<f64>,
    /// Whether any stream is a picture (cover art in a music file is not).
    picture: Option<bool>,
    streams: Vec<StreamInfo>,
}

/// Probes `input` once, when ffprobe is installed and can read it within keel-core's tool
/// timeout (a stalled file must not block the job).
fn probe(input: &Path) -> Probe {
    let Ok(v) = keel_core::ffprobe_json(input) else {
        return Probe {
            duration: None,
            picture: None,
            streams: Vec::new(),
        };
    };
    Probe {
        duration: keel_core::parse_probe(&v)
            .duration_ms
            .map(|ms| ms as f64 / 1000.0)
            .filter(|d| *d > 0.0),
        picture: has_picture(&v),
        streams: stream_infos(&v),
    }
}

/// ffprobe's `streams` list; empty when there is none.
fn stream_infos(v: &serde_json::Value) -> Vec<StreamInfo> {
    let Some(streams) = v.get("streams").and_then(|s| s.as_array()) else {
        return Vec::new();
    };
    let text = |s: &serde_json::Value, key: &str| s[key].as_str().unwrap_or_default().to_string();
    streams
        .iter()
        .enumerate()
        .map(|(i, s)| StreamInfo {
            index: s["index"].as_u64().map_or(i, |n| n as usize),
            kind: text(s, "codec_type"),
            codec: text(s, "codec_name"),
            cover: s["disposition"]["attached_pic"].as_i64() == Some(1),
        })
        .collect()
}

/// Whether ffprobe's `streams` list a video stream that is not attached cover art; `None`
/// when there is no streams list.
fn has_picture(v: &serde_json::Value) -> Option<bool> {
    let streams = v.get("streams")?.as_array()?;
    Some(streams.iter().any(|s| {
        s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1)
    }))
}

pub struct ConvertDialog {
    src: Vec<PathBuf>,
    format: Format,
    max_height: Option<u32>,
    /// The trim fields as typed, applied to every file.
    start: String,
    end: String,
    /// From the encoder cache when the dialog opens; true when ffmpeg is missing or not yet
    /// probed (run() reports a missing encoder).
    mp3: bool,
    /// The same for Opus's libopus.
    opus: bool,
    /// The same for WebM's libvpx-vp9 and libopus.
    webm: bool,
    edit: Edit,
    /// GIF was picked once; only that first pick moves Original size to 480p.
    gif_picked: bool,
}

impl ConvertDialog {
    pub fn new(src: Vec<PathBuf>) -> Self {
        Self {
            src,
            format: Format::Mp4,
            max_height: None,
            start: String::new(),
            end: String::new(),
            mp3: known_or_unknown(Format::Mp3),
            opus: known_or_unknown(Format::Opus),
            webm: known_or_unknown(Format::Webm),
            edit: Edit::default(),
            gif_picked: false,
        }
    }
}

/// False only when the cache says this ffmpeg lacks an encoder `format` needs; never probes
/// on the UI thread, but warms the cache in the background so the next dialog knows.
fn known_or_unknown(format: Format) -> bool {
    let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
        return true;
    };
    let Some(&first) = needs(format).first() else {
        return true;
    };
    // One `-encoders` listing answers every name, so the cache is all or nothing.
    if known_encoder(&ffmpeg, first).is_none() {
        std::thread::spawn(move || has_encoder(&ffmpeg, first));
        return true;
    }
    makes(format, |name| known_encoder(&ffmpeg, name).unwrap_or(true))
}

/// The Quality choice; for audio-only formats (`audio`) it speaks of the sound, not the picture.
fn quality_combo(ui: &mut egui::Ui, quality: &mut Quality, audio: bool) {
    let label = |q: Quality| match q {
        Quality::Better if audio => tr("video_convert.quality_better_sound"),
        q => q.label(),
    };
    let hover = if audio {
        "video_convert.quality_hover_audio"
    } else {
        "video_convert.quality_hover"
    };
    egui::ComboBox::from_label(tr("video_convert.quality"))
        .selected_text(label(*quality))
        .show_ui(ui, |ui| {
            for q in Quality::ALL {
                ui.selectable_value(quality, q, label(q));
            }
        })
        .response
        .on_hover_text(tr(hover));
}

pub fn ui(ui: &mut egui::Ui, d: &mut ConvertDialog, cancel: &mut bool) -> Option<Action> {
    ui.strong(tr("video_convert.title"));
    ui.label(
        tr("video_convert.convert_items").replace("{items}", &crate::i18n::items(d.src.len())),
    );
    for f in [
        Format::Mp4,
        Format::Gif,
        Format::Png,
        Format::M4a,
        Format::Mp3,
        Format::Opus,
        Format::Flac,
        Format::Wav,
        Format::Webm,
        Format::Mkv,
    ] {
        let ok = match f {
            Format::Mp3 => d.mp3,
            Format::Opus => d.opus,
            Format::Webm => d.webm,
            _ => true,
        };
        let radio = ui.add_enabled(ok, egui::RadioButton::new(d.format == f, f.label()));
        // shortcut: WebM has no translated "missing encoder" hint yet; add a no_webm key.
        let radio = match f {
            Format::Mp3 => radio.on_disabled_hover_text(tr("video_convert.no_mp3")),
            Format::Opus => radio.on_disabled_hover_text(tr("tool_jobs.no_opus_encoder")),
            Format::Mkv => radio.on_hover_text(tr("video_convert.mkv_hover")),
            _ => radio,
        };
        if radio.clicked() {
            d.format = f;
            // Full-size GIFs are huge.
            if f == Format::Gif && !std::mem::replace(&mut d.gif_picked, true) {
                d.max_height = d.max_height.or(Some(480));
            }
        }
    }
    // MKV copies the streams: size, turn and quality would need re-encoding.
    if d.format == Format::Mkv {
        ui.checkbox(&mut d.edit.mute, tr("video_convert.mute"));
    } else if takes_crop(d.format) {
        let size = |h: Option<u32>| {
            h.map_or(tr("video_convert.original_size").into(), |h| {
                format!("{h}p")
            })
        };
        egui::ComboBox::from_label(tr("video_convert.size"))
            .selected_text(size(d.max_height))
            .show_ui(ui, |ui| {
                for h in [None, Some(1080), Some(720), Some(480)] {
                    ui.selectable_value(&mut d.max_height, h, size(h));
                }
            })
            .response
            .on_hover_text(tr("video_convert.size_hover"));
        egui::ComboBox::from_label(tr("video_convert.turn"))
            .selected_text(d.edit.turn.label())
            .show_ui(ui, |ui| {
                for t in [Turn::None, Turn::Right, Turn::Left, Turn::Half] {
                    ui.selectable_value(&mut d.edit.turn, t, t.label());
                }
            });
        let crop_label = |c: Crop| {
            tr(match c {
                Crop::None => "image_convert.crop_none",
                Crop::Square => "image_convert.crop_square",
                Crop::FourThree => "image_convert.crop_4_3",
                Crop::ThreeTwo => "image_convert.crop_3_2",
                Crop::SixteenNine => "image_convert.crop_16_9",
            })
        };
        egui::ComboBox::from_label(tr("image_convert.crop"))
            .selected_text(crop_label(d.edit.crop))
            .show_ui(ui, |ui| {
                for c in [
                    Crop::None,
                    Crop::Square,
                    Crop::FourThree,
                    Crop::ThreeTwo,
                    Crop::SixteenNine,
                ] {
                    ui.selectable_value(&mut d.edit.crop, c, crop_label(c));
                }
            });
        let encodes = !matches!(d.format, Format::Gif | Format::Png);
        ui.add_enabled_ui(encodes, |ui| quality_combo(ui, &mut d.edit.quality, false));
        if d.format != Format::Gif {
            ui.add_enabled(
                encodes,
                egui::Checkbox::new(&mut d.edit.mute, tr("video_convert.mute")),
            );
        }
    } else if matches!(d.format, Format::M4a | Format::Mp3 | Format::Opus) {
        quality_combo(ui, &mut d.edit.quality, true);
    }
    if takes_even_volume(d.format) {
        ui.add_enabled(
            !mutes(d.format, d.edit),
            egui::Checkbox::new(&mut d.edit.even_volume, tr("video_convert.even_volume")),
        )
        .on_hover_text(tr("video_convert.even_volume_hover"));
    }
    if takes_speed(d.format) {
        egui::ComboBox::from_label(tr("video_convert.speed"))
            .selected_text(d.edit.speed.label())
            .show_ui(ui, |ui| {
                for s in Speed::ALL {
                    ui.selectable_value(&mut d.edit.speed, s, s.label());
                }
            })
            .response
            .on_hover_text(tr("video_convert.speed_hover"));
    }
    let hover = match d.format {
        Format::Mkv => format!(
            "{}\n{}",
            tr("video_convert.trim_hover"),
            tr("video_convert.mkv_hover")
        ),
        _ => tr("video_convert.trim_hover").to_string(),
    };
    let png = d.format == Format::Png;
    egui::Grid::new("convert_media_trim")
        .num_columns(2)
        .show(ui, |ui| {
            for (label, text, hint, on) in [
                (tr("video_convert.start"), &mut d.start, "0:00", true),
                (
                    tr("video_convert.end"),
                    &mut d.end,
                    tr("video_convert.end_hint"),
                    !png,
                ),
            ] {
                let label = ui.label(label);
                ui.add_enabled(
                    on,
                    egui::TextEdit::singleline(text)
                        .hint_text(hint)
                        .desired_width(100.0),
                )
                .labelled_by(label.id)
                .on_hover_text(&hover);
                ui.end_row();
            }
        });
    let trim = Trim::parse(&d.start, if png { "" } else { &d.end });
    if let Err(e) = &trim {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    ui.weak(tr("video_convert.note"));
    let mut out = None;
    ui.horizontal(|ui| {
        let go = ui.add_enabled(trim.is_ok(), egui::Button::new(tr("video_convert.convert")));
        crate::a11y::first_focus(&go);
        if let (true, Ok(trim)) = (go.clicked(), trim) {
            out = Some(Action::ConvertMedia {
                src: d.src.clone(),
                format: d.format,
                max_height: d.max_height,
                trim,
                edit: Edit {
                    crop: if takes_crop(d.format) {
                        d.edit.crop
                    } else {
                        Crop::None
                    },
                    ..d.edit
                },
            });
        }
        *cancel |= ui.button(tr("video_convert.cancel")).clicked();
    });
    out
}

/// Converts each of `src`; returns the files written, in order.
pub fn run(
    src: &[PathBuf],
    format: Format,
    max_height: Option<u32>,
    trim: Trim,
    edit: Edit,
    report: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    anyhow::ensure!(!cancelled(), "operation cancelled");
    // A PNG is the one frame at the start; the end does not apply.
    let trim = match format {
        Format::Png => Trim {
            end_ms: None,
            ..trim
        },
        _ => trim,
    };
    anyhow::ensure!(trim.valid(), "{}", tr("tool_jobs.trim_order"));
    let ffmpeg = keel_core::find_tool("ffmpeg")
        .ok_or_else(|| anyhow::anyhow!("{}", tr("tool_jobs.ffmpeg_missing_convert")))?;
    if !can_make(&ffmpeg, format) {
        anyhow::bail!(
            "{}",
            tr(match format {
                Format::Webm => "tool_jobs.no_webm_encoder",
                Format::Png => "tool_jobs.no_png_encoder",
                Format::Opus => "tool_jobs.no_opus_encoder",
                _ => "tool_jobs.no_mp3_encoder",
            })
        );
    }
    let x264 = has_encoder(&ffmpeg, "libx264");
    let mut progress = Progress {
        total_items: src.len(),
        ..Progress::default()
    };
    let (mut failures, mut written) = (Vec::new(), Vec::new());
    for path in src {
        anyhow::ensure!(!cancelled(), "operation cancelled");
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut output = None;
        let result = (|| -> Result<()> {
            anyhow::ensure!(
                supported(&VPath::local(path)),
                "{}",
                tr("tool_jobs.unsupported_media").replace("{path}", &path.display().to_string())
            );
            // A FIFO or device named like media would block ffprobe and ffmpeg.
            anyhow::ensure!(
                std::fs::metadata(path).is_ok_and(|m| m.is_file()),
                "{}",
                tr("tool_jobs.unsupported_media").replace("{path}", &path.display().to_string())
            );
            let probed = probe(path);
            // Cancel pressed while ffprobe ran: skip ffmpeg, clean up like any other failure.
            anyhow::ensure!(!cancelled(), "operation cancelled");
            // An audio rip in a video container has no picture either; the extension is
            // only the fallback when ffprobe cannot tell.
            let no_picture = match probed.picture {
                Some(p) => !p,
                None => audio_only(path),
            };
            anyhow::ensure!(
                !(matches!(format, Format::Gif | Format::Png) && no_picture),
                "{}",
                tr("tool_jobs.no_picture_for")
                    .replace("{name}", &name)
                    .replace("{format}", &format.extension().to_uppercase())
            );
            anyhow::ensure!(
                !(edit.mute
                    && matches!(format, Format::Mp4 | Format::Webm | Format::Mkv)
                    && no_picture),
                "{}",
                tr("tool_jobs.empty_without_sound").replace("{name}", &name)
            );
            let out = output.insert(reserve_output(path, format).with_context(|| {
                tr("tool_jobs.output_failed").replace("{path}", &path.display().to_string())
            })?);
            progress.current = tr("tool_jobs.converting").replace("{name}", &name);
            report(progress.clone());
            let streams = probed.streams;
            let probed = probed.duration;
            let start = trim.start_ms.unwrap_or(0) as f64 / 1000.0;
            // The trimmed length at the chosen speed, which ffmpeg's out_time counts up to.
            let total = probed.map(|d| {
                let end = trim.end_ms.map_or(d, |e| d.min(e as f64 / 1000.0));
                (end - start).max(0.001) / speed(format, edit).factor()
            });
            let late = || anyhow::anyhow!("{}", tr("tool_jobs.trim_after_end"));
            if probed.is_some_and(|d| start >= d) {
                return Err(late());
            }
            let mut reached = 0u64;
            convert(
                &ffmpeg,
                &args(x264, format, max_height, trim, edit, path, out, &streams),
                cancel,
                |us| {
                    reached = reached.max(us);
                    if let Some(total) = total {
                        let percent = (us as f64 / 1e6 / total * 100.0).clamp(0.0, 100.0);
                        progress.current = tr("tool_jobs.converting_percent")
                            .replace("{name}", &name)
                            .replace("{percent}", &format!("{percent:.0}"));
                        report(progress.clone());
                    }
                },
            )?;
            // Without ffprobe the duration is unknown, and ffmpeg exits 0 with an empty file.
            // One frame may report out_time 0 even when written, so a PNG is judged by its file.
            let empty = match format {
                Format::Png => std::fs::metadata(out.as_path()).is_ok_and(|m| m.len() == 0),
                _ => trimmed_nothing(trim, reached),
            };
            if empty {
                return Err(late());
            }
            Ok(())
        })();
        if let Err(e) = result {
            if let Some(out) = &output {
                let _ = std::fs::remove_file(out);
            }
            if cancelled() {
                return Err(e).with_context(|| {
                    tr("tool_jobs.convert_failed").replace("{path}", &path.display().to_string())
                });
            }
            failures.push(format!("{name}: {e:#}"));
            continue;
        }
        written.extend(output);
        progress.done_items += 1;
        progress.current = tr("tool_jobs.converted").replace("{name}", &name);
        report(progress.clone());
    }
    if !failures.is_empty() {
        let mut shown = failures[..failures.len().min(5)].join("; ");
        if failures.len() > 5 {
            shown += &tr("tool_jobs.and_more").replace("{n}", &(failures.len() - 5).to_string());
        }
        anyhow::bail!(
            "{}",
            tr("tool_jobs.convert_some_failed")
                .replace("{failed}", &failures.len().to_string())
                .replace("{total}", &src.len().to_string())
                .replace("{list}", &shown)
        );
    }
    Ok(written)
}

/// A trim that starts somewhere ffmpeg never got to: it wrote no media at all.
fn trimmed_nothing(trim: Trim, reached_us: u64) -> bool {
    trim.start_ms.is_some() && reached_us == 0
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
pub(crate) fn convert(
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
        .context(tr("tool_jobs.ffmpeg_start_failed"))?;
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
    let status = child.wait().context(tr("tool_jobs.ffmpeg_unfinished"))?;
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
            "{}{}",
            tr("tool_jobs.ffmpeg_failed").replace("{status}", &status.to_string()),
            last.map(|l| format!(": {}", l.trim())).unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_video_dialog_speaks_spanish() {
        use egui_kittest::kittest::Queryable;
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let mut d = ConvertDialog::new(vec![PathBuf::from("a.mov")]);
            d.start = "x".into();
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut ConvertDialog| {
                    super::ui(ui, d, &mut false);
                },
                d,
            );
            let found = |label| h.query_by_label_contains(label).is_some();
            (
                found("Convertir vídeo o audio"),
                found("GIF animado (sin sonido)"),
                found("no es un tiempo"),
                found("Convert video or audio"),
                found("Quitar el sonido"),
                found("Imagen PNG (un fotograma)"),
            )
        };
        assert_eq!(shows("es"), (true, true, true, false, true, true));
        assert_eq!(shows("en"), (false, false, false, true, false, false));
        // The dialog's own order check too; run()'s ensure stays English.
        crate::i18n::set("es");
        assert!(Trim::parse("10", "5").unwrap_err().contains("posterior"));
        crate::i18n::set("en");
    }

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
        let x264 = strings(args(
            true,
            Format::Mp4,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        let mpeg4 = strings(args(
            false,
            Format::Mp4,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        let m4a = strings(args(
            true,
            Format::M4a,
            None,
            Trim::default(),
            Edit::default(),
            i,
            Path::new("out.m4a"),
            &[],
        ));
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
        let mp3 = strings(args(
            true,
            Format::Mp3,
            None,
            Trim::default(),
            Edit::default(),
            i,
            Path::new("out.mp3"),
            &[],
        ));
        let flac = strings(args(
            true,
            Format::Flac,
            None,
            Trim::default(),
            Edit::default(),
            i,
            Path::new("out.flac"),
            &[],
        ));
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
            vf(args(
                true,
                Format::Mp4,
                Some(720),
                Trim::default(),
                Edit::default(),
                i,
                o,
                &[]
            ))
            .unwrap(),
            capped
        );
        assert_eq!(
            vf(args(
                false,
                Format::Mp4,
                Some(480),
                Trim::default(),
                Edit::default(),
                i,
                o,
                &[]
            ))
            .unwrap(),
            "scale=-2:'min(480,trunc(ih/2)*2)'"
        );
        assert_eq!(
            vf(args(
                true,
                Format::Mp4,
                None,
                Trim::default(),
                Edit::default(),
                i,
                o,
                &[]
            ))
            .unwrap(),
            "scale=trunc(iw/2)*2:trunc(ih/2)*2"
        );
        assert_eq!(
            vf(args(
                true,
                Format::Mp3,
                Some(720),
                Trim::default(),
                Edit::default(),
                i,
                o,
                &[]
            )),
            None
        );
    }

    #[test]
    fn gif_arguments_make_a_palette_and_drop_sound() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.gif"));
        let a = strings(args(
            true,
            Format::Gif,
            Some(480),
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert!(a.contains(&"-an".into()));
        assert!(a.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(a.windows(2).any(|w| w == ["-loop", "0"]));
        assert!(a.windows(2).any(|w| w == ["-progress", "pipe:1"]));
        assert!(!a.contains(&"-c:a".into()) && !a.contains(&"-c:v".into()));
        let vf = &a[a.iter().position(|s| s == "-vf").unwrap() + 1];
        for part in ["fps=10", "min(480,", "palettegen", "paletteuse"] {
            assert!(vf.contains(part), "{vf} lacks {part}");
        }
        assert_eq!(a.last().unwrap(), "out.gif");
        let original = strings(args(
            true,
            Format::Gif,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        let vf = &original[original.iter().position(|s| s == "-vf").unwrap() + 1];
        assert!(vf.contains("scale=trunc(iw/2)*2:trunc(ih/2)*2") && !vf.contains("min("));
        assert_eq!(Format::Gif.extension(), "gif");
    }

    #[test]
    fn gif_keeps_the_trim() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.gif"));
        let trim = Trim {
            start_ms: Some(2_000),
            end_ms: Some(5_500),
        };
        let a = strings(args(
            true,
            Format::Gif,
            Some(480),
            trim,
            Edit::default(),
            i,
            o,
            &[],
        ));
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert_eq!(a[at("-ss") + 1], "2.000");
        assert_eq!(a[at("-t") + 1], "3.500");
        assert!(at("-ss") < at("-i") && at("-i") < at("-t"));
    }

    #[test]
    fn gif_skips_audio_only_files() {
        assert!(audio_only(Path::new("song.MP3")));
        assert!(audio_only(Path::new("take.wav")));
        assert!(!audio_only(Path::new("clip.mp4")));
        assert!(!audio_only(Path::new("movie.mkv")));
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let song = dir.path().join("song.mp3");
        std::fs::write(&song, b"not really audio").unwrap();
        let err = run(
            &[song, clip],
            Format::Gif,
            Some(480),
            Trim::default(),
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("song.mp3 has no picture to make a GIF from"),
            "{err}"
        );
        assert!(err.contains("1 of 2"), "{err}");
        assert!(!dir.path().join("song.gif").exists());
        assert!(dir.path().join("clip.gif").exists());
    }

    #[test]
    fn parse_time_reads_seconds_minutes_and_hours() {
        assert_eq!(parse_time("90"), Ok(Some(90_000)));
        assert_eq!(parse_time(" 1:30 "), Ok(Some(90_000)));
        assert_eq!(parse_time("1:02:03.5"), Ok(Some(3_723_500)));
        assert_eq!(parse_time("0.125"), Ok(Some(125)));
        assert_eq!(parse_time(""), Ok(None));
        assert_eq!(parse_time("  "), Ok(None));
        for bad in [
            "99999999999999",
            "1:75",
            "abc",
            "-3",
            "1:2:3:4",
            "1.2345",
            "1:",
            ":5",
            "5.",
            "1.5:00",
        ] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Trim::parse("1:00", ""),
            Ok(Trim {
                start_ms: Some(60_000),
                end_ms: None
            })
        );
        assert!(Trim::parse("10", "5").is_err());
        assert!(Trim::parse("10", "10").is_err());
        assert!(Trim::parse("", "0").is_err());
        assert!(Trim::parse("x", "").is_err());
    }

    #[test]
    fn trim_puts_seek_before_input_and_length_after() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.mp4"));
        let plain = strings(args(
            true,
            Format::Mp4,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert!(!plain.contains(&"-ss".into()) && !plain.contains(&"-t".into()));
        let both = Trim {
            start_ms: Some(1_500),
            end_ms: Some(4_000),
        };
        let a = strings(args(
            true,
            Format::Mp4,
            None,
            both,
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert_eq!(
            a[..9],
            [
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-ss",
                "1.500",
                "-i",
                "in.mkv"
            ]
        );
        assert_eq!(a[9..11], ["-t", "2.500"]);
        let end_only = Trim {
            start_ms: None,
            end_ms: Some(62_005),
        };
        let a = strings(args(
            true,
            Format::M4a,
            None,
            end_only,
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert!(!a.contains(&"-ss".into()));
        assert_eq!(a[5..9], ["-i", "in.mkv", "-t", "62.005"]);
        let start_only = Trim {
            start_ms: Some(30_000),
            end_ms: None,
        };
        let a = strings(args(
            true,
            Format::Flac,
            None,
            start_only,
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert_eq!(a[5..9], ["-ss", "30.000", "-i", "in.mkv"]);
        assert!(!a.contains(&"-t".into()));
    }

    #[test]
    fn png_frame_arguments_take_one_frame_at_the_start() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.png"));
        let trim = Trim {
            start_ms: Some(2_000),
            end_ms: Some(5_500),
        };
        let turned = Edit {
            turn: Turn::Right,
            ..Edit::default()
        };
        let a = strings(args(true, Format::Png, None, trim, turned, i, o, &[]));
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        assert_eq!(a[at("-ss") + 1], "2.000");
        assert!(at("-ss") < at("-i"));
        assert!(!a.contains(&"-t".into()), "{a:?}");
        assert!(a.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert!(a.windows(2).any(|w| w == ["-c:v", "png"]));
        assert!(a.contains(&"-an".into()));
        assert_eq!(a[at("-vf") + 1], "transpose=1");
        assert_eq!(a.last().unwrap(), "out.png");
        let plain = strings(args(
            true,
            Format::Png,
            None,
            trim,
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert!(!plain.contains(&"-vf".into()), "{plain:?}");
        let small = strings(args(true, Format::Png, Some(480), trim, turned, i, o, &[]));
        let vf = &small[small.iter().position(|s| s == "-vf").unwrap() + 1];
        assert_eq!(vf, "transpose=1,scale=-1:'min(480,ih)'");
        assert_eq!(Format::Png.extension(), "png");
        assert_eq!(needs(Format::Png), ["png"]);
    }

    #[test]
    fn png_frame_skips_audio_only_files() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let song = dir.path().join("song.mp3");
        std::fs::write(&song, b"not really audio").unwrap();
        let err = run(
            &[song, clip],
            Format::Png,
            None,
            Trim::default(),
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("song.mp3 has no picture to make a PNG from"),
            "{err}"
        );
        assert!(err.contains("1 of 2"), "{err}");
        assert!(!dir.path().join("song.png").exists());
        assert!(dir.path().join("clip.png").exists());
    }

    #[test]
    fn saves_a_frame_of_a_clip_as_png() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = sized_clip(dir.path(), "160x120") else {
            return;
        };
        let at_start = Trim {
            start_ms: Some(500),
            // Ignored: a PNG is one frame, even an end before the start is fine.
            end_ms: Some(100),
        };
        let reports = std::cell::RefCell::new(Vec::new());
        run(
            std::slice::from_ref(&clip),
            Format::Png,
            None,
            at_start,
            Edit::default(),
            &|p| reports.borrow_mut().push(p),
            &AtomicBool::new(false),
        )
        .unwrap();
        let png = image::open(dir.path().join("clip.png")).unwrap();
        assert_eq!((png.width(), png.height()), (160, 120));
        assert!(reports
            .borrow()
            .iter()
            .all(|p| !p.current.contains("NaN") && !p.current.contains("inf")));
        let turned = Edit {
            turn: Turn::Right,
            ..Edit::default()
        };
        run(
            std::slice::from_ref(&clip),
            Format::Png,
            None,
            Trim::default(),
            turned,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let png = image::open(dir.path().join("clip - converted 1.png")).unwrap();
        assert_eq!((png.width(), png.height()), (120, 160));
    }

    #[test]
    fn a_frame_past_the_end_fails_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let late = Trim {
            start_ms: Some(5_000),
            end_ms: None,
        };
        let error = run(
            std::slice::from_ref(&clip),
            Format::Png,
            None,
            late,
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("starts after the end of the file"),
            "{error:#}"
        );
        assert!(!dir.path().join("clip.png").exists());
        // Without ffprobe's duration: ffmpeg exits 0 and the empty file decides.
        let ffmpeg = keel_core::find_tool("ffmpeg").unwrap();
        let out = reserve_output(&clip, Format::Png).unwrap();
        let a = args(
            false,
            Format::Png,
            None,
            late,
            Edit::default(),
            &clip,
            &out,
            &[],
        );
        convert(&ffmpeg, &a, &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
    }

    #[test]
    fn trimming_makes_a_shorter_file() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        if keel_core::find_tool("ffprobe").is_none() {
            eprintln!("skipped: ffprobe is not installed");
            return;
        }
        let trim = Trim {
            start_ms: Some(400),
            end_ms: Some(1_200),
        };
        let reports = std::cell::RefCell::new(Vec::new());
        run(
            std::slice::from_ref(&clip),
            Format::Mp4,
            None,
            trim,
            Edit::default(),
            &|p| reports.borrow_mut().push(p),
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = dir.path().join("clip - converted 1.mp4");
        let length = probe(&out).duration.unwrap();
        assert!((length - 0.8).abs() < 0.15, "{length}");
        assert!(reports.borrow().iter().any(|p| p.current.ends_with("%)")));
        // A start past the end fails that file and leaves no output behind.
        let late = Trim {
            start_ms: Some(5_000),
            end_ms: None,
        };
        let error = run(
            std::slice::from_ref(&clip),
            Format::M4a,
            None,
            late,
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("starts after the end of the file"));
        assert!(!dir.path().join("clip.m4a").exists());
    }

    #[test]
    fn a_start_past_the_end_fails_even_without_a_duration() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let ffmpeg = keel_core::find_tool("ffmpeg").unwrap();
        // What run() sees when ffprobe gives no duration: ffmpeg's own progress only.
        let reached = |start_ms| {
            let trim = Trim {
                start_ms: Some(start_ms),
                end_ms: None,
            };
            let out = reserve_output(&clip, Format::M4a).unwrap();
            let mut reached = 0u64;
            let a = args(
                false,
                Format::M4a,
                None,
                trim,
                Edit::default(),
                &clip,
                &out,
                &[],
            );
            convert(&ffmpeg, &a, &AtomicBool::new(false), |us| {
                reached = reached.max(us)
            })
            .unwrap();
            std::fs::remove_file(out).unwrap();
            trimmed_nothing(trim, reached)
        };
        assert!(reached(5_000));
        assert!(!reached(400));
        assert!(!trimmed_nothing(Trim::default(), 0));
    }

    #[test]
    fn one_failed_file_does_not_stop_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let broken = dir.path().join("broken.mp4");
        std::fs::write(&broken, b"not a video").unwrap();
        let mut src = vec![broken];
        for i in 0..6 {
            let folder = dir.path().join(format!("folder {i}.mp4"));
            std::fs::create_dir(&folder).unwrap();
            src.push(folder);
        }
        src.push(clip);
        let reports = std::cell::RefCell::new(Vec::new());
        let error = run(
            &src,
            Format::M4a,
            None,
            Trim::default(),
            Edit::default(),
            &|p| reports.borrow_mut().push(p),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.starts_with("Could not convert 7 of 8 files: broken.mp4: "),
            "{message}"
        );
        assert!(message.ends_with("; and 2 more"), "{message}");
        assert_eq!(reports.borrow().last().unwrap().done_items, 1);
        assert!(
            std::fs::metadata(dir.path().join("clip.m4a"))
                .unwrap()
                .len()
                > 0
        );
        assert!(!dir.path().join("broken.m4a").exists());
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
            let written = run(
                std::slice::from_ref(&src),
                Format::Mp4,
                Some(720),
                Trim::default(),
                Edit::default(),
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(written, [src.with_extension("mp4")]);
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
    fn turn_goes_before_scale_in_the_filter() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let vf = |format, turn| {
            let edit = Edit {
                turn,
                ..Edit::default()
            };
            let a = strings(args(true, format, None, Trim::default(), edit, i, o, &[]));
            a[a.iter().position(|s| s == "-vf").unwrap() + 1].clone()
        };
        assert!(vf(Format::Mp4, Turn::Right).starts_with("transpose=1,scale="));
        assert!(vf(Format::Webm, Turn::Half).contains("hflip,vflip,scale="));
        assert!(vf(Format::Gif, Turn::Left).starts_with("fps=10,transpose=2,scale="));
        assert!(vf(Format::Mp4, Turn::None).starts_with("scale="));
    }

    #[test]
    fn mute_drops_the_sound_map() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let mute = Edit {
            mute: true,
            ..Edit::default()
        };
        for (x264, format) in [
            (true, Format::Mp4),
            (false, Format::Mp4),
            (true, Format::Webm),
        ] {
            let a = strings(args(x264, format, None, Trim::default(), mute, i, o, &[]));
            assert!(a.contains(&"-an".to_string()), "{a:?}");
            assert!(a.contains(&"0:v:0?".to_string()), "{a:?}");
            assert!(
                !a.iter()
                    .any(|s| s == "0:a:0?" || s == "-c:a" || s == "-b:a"),
                "{a:?}"
            );
        }
    }

    #[test]
    fn even_volume_adds_loudnorm_for_reencoded_sound() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let even = Edit {
            even_volume: true,
            ..Edit::default()
        };
        for (x264, format) in [
            (true, Format::Mp4),
            (false, Format::Mp4),
            (true, Format::M4a),
            (true, Format::Mp3),
            (true, Format::Flac),
            (true, Format::Wav),
            (true, Format::Webm),
        ] {
            let a = strings(args(x264, format, None, Trim::default(), even, i, o, &[]));
            let at = |flag: &str| a.iter().position(|s| s == flag).expect(flag);
            let chain = &a[at("-af") + 1];
            assert!(chain.starts_with("loudnorm="), "{a:?}");
            assert!(chain.contains("aresample=48000"), "{a:?}");
            assert!(chain.contains("asetnsamples="), "{a:?}");
            let out = a.len() - 1;
            assert_eq!(a[out], "out");
            assert!(at("-af") < out, "{a:?}");
        }
    }

    /// Converts `clip` to FLAC with "Even out the volume" on and checks it worked.
    fn even_volume_flac(clip: &Path, trim: Trim) {
        let edit = Edit {
            even_volume: true,
            ..Edit::default()
        };
        run(
            &[clip.to_path_buf()],
            Format::Flac,
            None,
            trim,
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = clip.with_extension("flac");
        assert!(std::fs::metadata(out).unwrap().len() > 0);
    }

    #[test]
    fn even_volume_makes_flac_from_a_short_clip() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        even_volume_flac(&clip, Trim::default());
    }

    #[test]
    fn even_volume_makes_flac_when_the_trim_start_leaves_under_3_seconds() {
        let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("tone.wav");
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=4")
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test tone");
        let late_start = Trim {
            start_ms: Some(2500),
            end_ms: None,
        };
        even_volume_flac(&clip, late_start);
    }

    #[test]
    fn even_volume_is_ignored_for_gif_png_mkv_and_mute() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let even = Edit {
            even_volume: true,
            ..Edit::default()
        };
        let muted = Edit { mute: true, ..even };
        for (format, edit) in [
            (Format::Gif, even),
            (Format::Png, even),
            (Format::Mkv, even),
            (Format::Mkv, muted),
            (Format::Mp4, muted),
            (Format::Webm, muted),
        ] {
            let plain = Edit {
                even_volume: false,
                ..edit
            };
            let a = args(true, format, None, Trim::default(), edit, i, o, &[]);
            assert!(!a.iter().any(|s| s == "-af"), "{format:?} {a:?}");
            assert_eq!(
                a,
                args(true, format, None, Trim::default(), plain, i, o, &[]),
                "{format:?}"
            );
        }
        // Audio formats ignore the mute, so it does not switch the volume off for them.
        let a = strings(args(
            true,
            Format::Mp3,
            None,
            Trim::default(),
            muted,
            i,
            o,
            &[],
        ));
        assert!(a.contains(&"-af".to_string()), "{a:?}");
    }

    #[test]
    fn even_volume_converts_a_clip() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let Some(ffprobe) = keel_core::find_tool("ffprobe") else {
            eprintln!("skipped: ffprobe is not installed");
            return;
        };
        let edit = Edit {
            even_volume: true,
            ..Edit::default()
        };
        let one_second = Trim {
            start_ms: None,
            end_ms: Some(1000),
        };
        run(
            std::slice::from_ref(&clip),
            Format::Flac,
            None,
            one_second,
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=sample_rate:format=duration",
            ])
            .args(["-of", "default=nw=1"])
            .arg(dir.path().join("clip.flac"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("sample_rate=48000"), "{text}");
        let duration: f64 = text
            .lines()
            .find_map(|l| l.strip_prefix("duration="))
            .and_then(|d| d.parse().ok())
            .unwrap_or_else(|| panic!("no duration: {text}"));
        assert!((duration - 1.0).abs() < 0.1, "{duration}");
    }

    #[test]
    fn speed_adds_setpts_and_atempo() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let double = Edit {
            speed: Speed::Double,
            ..Edit::default()
        };
        let value = |a: &[String], flag: &str| {
            a.iter()
                .position(|s| s == flag)
                .map(|n| a[n + 1].clone())
                .unwrap_or_else(|| panic!("no {flag} in {a:?}"))
        };
        let mp4 = strings(args(
            true,
            Format::Mp4,
            Some(720),
            Trim::default(),
            double,
            i,
            o,
            &[],
        ));
        assert_eq!(
            value(&mp4, "-vf"),
            "scale=-2:'min(720,trunc(ih/2)*2)',setpts=PTS/2"
        );
        assert_eq!(
            value(&mp4, "-af"),
            "atempo=2,asetpts=PTS-STARTPTS+STARTPTS/2"
        );
        let half = Edit {
            speed: Speed::Half,
            ..Edit::default()
        };
        let webm = strings(args(
            true,
            Format::Webm,
            None,
            Trim::default(),
            half,
            i,
            o,
            &[],
        ));
        assert!(value(&webm, "-vf").ends_with(",setpts=PTS/0.5"), "{webm:?}");
        assert_eq!(
            value(&webm, "-af"),
            "atempo=0.5,asetpts=PTS-STARTPTS+STARTPTS/0.5"
        );
        let faster = Edit {
            speed: Speed::OneAndHalf,
            ..Edit::default()
        };
        let mp3 = strings(args(
            true,
            Format::Mp3,
            None,
            Trim::default(),
            faster,
            i,
            o,
            &[],
        ));
        assert_eq!(
            value(&mp3, "-af"),
            "atempo=1.5,asetpts=PTS-STARTPTS+STARTPTS/1.5"
        );
        assert!(!mp3.contains(&"-vf".into()), "{mp3:?}");
        // GIF has no sound; the speed comes before the palette steps.
        let gif = strings(args(
            true,
            Format::Gif,
            None,
            Trim::default(),
            double,
            i,
            o,
            &[],
        ));
        let vf = value(&gif, "-vf");
        assert!(vf.starts_with("setpts=PTS/2,fps=10,"), "{vf}");
        assert!(
            vf.find("setpts").unwrap() < vf.find("palettegen").unwrap(),
            "{vf}"
        );
        assert!(!gif.contains(&"-af".into()), "{gif:?}");
        // The mute drops the sound filter but keeps the picture's.
        let muted = Edit {
            mute: true,
            ..double
        };
        let quiet = strings(args(
            true,
            Format::Mp4,
            None,
            Trim::default(),
            muted,
            i,
            o,
            &[],
        ));
        assert!(value(&quiet, "-vf").ends_with("setpts=PTS/2"), "{quiet:?}");
        assert!(!quiet.contains(&"-af".into()), "{quiet:?}");
        // The trim is in source time: 1 s to 5 s at double speed writes 2 s.
        let trim = Trim {
            start_ms: Some(1000),
            end_ms: Some(5000),
        };
        let trimmed = strings(args(true, Format::Mp4, None, trim, double, i, o, &[]));
        assert_eq!(value(&trimmed, "-ss"), "1.000");
        assert_eq!(value(&trimmed, "-t"), "2.000");
    }

    #[test]
    fn speed_is_ignored_for_mkv_and_png() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let double = Edit {
            speed: Speed::Double,
            ..Edit::default()
        };
        for format in [Format::Mkv, Format::Png] {
            assert!(!takes_speed(format));
            let a = args(true, format, None, Trim::default(), double, i, o, &[]);
            assert!(!a.iter().any(|s| s == "-af"), "{format:?} {a:?}");
            assert_eq!(
                a,
                args(
                    true,
                    format,
                    None,
                    Trim::default(),
                    Edit::default(),
                    i,
                    o,
                    &[]
                ),
                "{format:?}"
            );
        }
        for format in [
            Format::Mp4,
            Format::Webm,
            Format::Gif,
            Format::M4a,
            Format::Mp3,
            Format::Opus,
            Format::Flac,
            Format::Wav,
        ] {
            assert!(takes_speed(format), "{format:?}");
        }
    }

    #[test]
    fn speed_comes_before_loudnorm() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let edit = Edit {
            speed: Speed::OneAndHalf,
            even_volume: true,
            ..Edit::default()
        };
        let a = strings(args(
            true,
            Format::Flac,
            None,
            Trim::default(),
            edit,
            i,
            o,
            &[],
        ));
        let chain = &a[a.iter().position(|s| s == "-af").unwrap() + 1];
        assert!(
            chain.starts_with("atempo=1.5,asetpts=PTS-STARTPTS+STARTPTS/1.5,loudnorm="),
            "{chain}"
        );
        assert_eq!(a.iter().filter(|s| *s == "-af").count(), 1, "{a:?}");
    }

    #[test]
    fn speed_keeps_a_late_audio_start_in_step() {
        let (Some(ffmpeg), Some(ffprobe)) = (
            keel_core::find_tool("ffmpeg"),
            keel_core::find_tool("ffprobe"),
        ) else {
            eprintln!("skipped: ffmpeg or ffprobe is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("late.mkv");
        // Sound starts 2 s after the picture, as in TS camcorder files.
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=4:size=64x48:rate=10")
            .args(["-itsoffset", "2", "-f", "lavfi", "-i", "sine=duration=2"])
            .args(["-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test clip");
        let edit = Edit {
            speed: Speed::Double,
            ..Edit::default()
        };
        let written = run(
            std::slice::from_ref(&clip),
            Format::Mp4,
            None,
            Trim::default(),
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let start = |stream: &str| -> f64 {
            let out = Command::new(&ffprobe)
                .args(["-v", "error", "-select_streams", stream])
                .args(["-show_entries", "stream=start_time"])
                .args(["-of", "default=nw=1:nk=1"])
                .arg(&written[0])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            text.trim()
                .parse()
                .unwrap_or_else(|_| panic!("{stream}: {text}"))
        };
        let (video, audio) = (start("v:0"), start("a:0"));
        assert!(video.abs() < 0.15, "video starts at {video}");
        assert!((audio - 1.0).abs() < 0.15, "audio starts at {audio}");
    }

    #[test]
    fn double_speed_halves_the_length() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let Some(ffprobe) = keel_core::find_tool("ffprobe") else {
            eprintln!("skipped: ffprobe is not installed");
            return;
        };
        let edit = Edit {
            speed: Speed::Double,
            ..Edit::default()
        };
        let percents = std::cell::RefCell::new(Vec::new());
        let written = run(
            std::slice::from_ref(&clip),
            Format::Mp4,
            None,
            Trim::default(),
            edit,
            &|p| percents.borrow_mut().push(p.current),
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = Command::new(&ffprobe)
            .args(["-v", "error", "-show_entries", "format=duration"])
            .args(["-of", "default=nw=1:nk=1"])
            .arg(&written[0])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let duration: f64 = text.trim().parse().unwrap_or_else(|_| panic!("{text}"));
        assert!((duration - 0.75).abs() < 0.1, "{duration}");
        // The percent counts the halved length, so it nears 100 rather than stopping at 50.
        let percents = percents.into_inner();
        let top = percents
            .iter()
            .filter_map(|p| {
                p.rsplit('(')
                    .next()?
                    .strip_suffix("%)")?
                    .parse::<u32>()
                    .ok()
            })
            .max();
        assert!(top.is_some_and(|t| t > 75), "{percents:?}");
    }

    #[test]
    fn even_volume_shows_only_for_formats_that_reencode_sound() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let shown = |format, mute| {
            let mut d = ConvertDialog::new(vec![PathBuf::from("a.mov")]);
            d.format = format;
            d.edit.mute = mute;
            let h = egui_kittest::Harness::new_ui_state(
                |ui, d: &mut ConvertDialog| {
                    super::ui(ui, d, &mut false);
                },
                d,
            );
            h.query_by_label("Even out the volume")
                .map(|n| !n.is_disabled())
        };
        for format in [
            Format::Mp4,
            Format::M4a,
            Format::Mp3,
            Format::Opus,
            Format::Flac,
            Format::Wav,
            Format::Webm,
        ] {
            assert_eq!(shown(format, false), Some(true), "{format:?}");
        }
        for format in [Format::Gif, Format::Png, Format::Mkv] {
            assert_eq!(shown(format, false), None, "{format:?}");
        }
        // Greyed while the sound is left out.
        assert_eq!(shown(Format::Mp4, true), Some(false));
        assert_eq!(shown(Format::Webm, true), Some(false));
    }

    #[test]
    fn audio_formats_ignore_edits() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let edit = Edit {
            turn: Turn::Right,
            mute: true,
            ..Edit::default()
        };
        for format in [
            Format::M4a,
            Format::Mp3,
            Format::Opus,
            Format::Flac,
            Format::Wav,
        ] {
            assert_eq!(
                args(true, format, None, Trim::default(), edit, i, o, &[]),
                args(
                    true,
                    format,
                    None,
                    Trim::default(),
                    Edit::default(),
                    i,
                    o,
                    &[]
                )
            );
        }
    }

    #[test]
    fn turning_a_clip_swaps_its_size() {
        let Some(ffprobe) = keel_core::find_tool("ffprobe") else {
            eprintln!("skipped: ffprobe is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = sized_clip(dir.path(), "160x120") else {
            return;
        };
        let edit = Edit {
            turn: Turn::Right,
            mute: true,
            ..Edit::default()
        };
        let src = dir.path().join("clip.mkv");
        std::fs::rename(&clip, &src).unwrap();
        run(
            std::slice::from_ref(&src),
            Format::Mp4,
            None,
            Trim::default(),
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,width,height",
            ])
            .args(["-of", "csv=p=0"])
            .arg(src.with_extension("mp4"))
            .output()
            .unwrap();
        // One stream only: the sound was left out.
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "video,120,160");
    }

    #[test]
    fn muting_an_audio_only_file_to_mp4_fails_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let song = dir.path().join("song.mp3");
        std::fs::write(&song, b"not checked before the mute refusal").unwrap();
        let mute = Edit {
            mute: true,
            ..Edit::default()
        };
        let reports = std::cell::RefCell::new(Vec::new());
        let error = run(
            &[song, clip],
            Format::Mp4,
            None,
            Trim::default(),
            mute,
            &|p| reports.borrow_mut().push(p),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "Could not convert 1 of 2 files: song.mp3: song.mp3 has no picture; it would be empty without its sound"
        );
        assert_eq!(reports.borrow().last().unwrap().done_items, 1);
        assert!(!dir.path().join("song.mp4").exists());
    }

    #[test]
    fn has_picture_reads_streams() {
        let audio = serde_json::json!({"streams": [{"codec_type": "audio"}]});
        assert_eq!(has_picture(&audio), Some(false));
        let video = serde_json::json!({"streams": [
            {"codec_type": "audio"},
            {"codec_type": "video", "disposition": {"attached_pic": 0}}
        ]});
        assert_eq!(has_picture(&video), Some(true));
        let cover = serde_json::json!({"streams": [
            {"codec_type": "audio"},
            {"codec_type": "video", "disposition": {"attached_pic": 1}}
        ]});
        assert_eq!(has_picture(&cover), Some(false));
        assert_eq!(has_picture(&serde_json::json!({"format": {}})), None);
    }

    #[test]
    fn mute_refuses_an_audio_only_mp4_by_its_streams() {
        let Some(ffmpeg) = keel_core::find_tool("ffmpeg") else {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        };
        if keel_core::find_tool("ffprobe").is_none() {
            eprintln!("skipped: ffprobe is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let rip = dir.path().join("rip.mp4");
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg("sine=duration=1")
            .args(["-c:a", "aac"])
            .arg(&rip)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the audio-only mp4");
        let mute = Edit {
            mute: true,
            ..Edit::default()
        };
        let error = run(
            std::slice::from_ref(&rip),
            Format::Mp4,
            None,
            Trim::default(),
            mute,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("has no picture"), "{error:#}");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left, vec![rip]);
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
                Trim::default(),
                Edit::default(),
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
    fn wav_arguments_drop_video_and_write_pcm() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.wav"));
        let a = strings(args(
            true,
            Format::Wav,
            Some(720),
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert!(a.windows(2).any(|w| w == ["-c:a", "pcm_s16le"]));
        assert!(a.windows(2).any(|w| w == ["-map", "0:a:0"]));
        assert!(a.contains(&"-vn".into()) && !a.contains(&"-c:v".into()));
        assert!(!a.contains(&"-vf".into()));
        assert_eq!(a.last().unwrap(), "out.wav");
    }

    #[test]
    fn webm_arguments_pick_vp9_and_opus_and_keep_even_sizes() {
        let (i, o) = (Path::new("in.mkv"), Path::new("out.webm"));
        let vf = |a: &[String]| a[a.iter().position(|s| s == "-vf").unwrap() + 1].clone();
        let a = strings(args(
            false,
            Format::Webm,
            Some(720),
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert_eq!(vf(&a), "scale=-2:'min(720,trunc(ih/2)*2)'");
        for pair in [
            ["-map", "0:v:0?"],
            ["-map", "0:a:0?"],
            ["-c:v", "libvpx-vp9"],
            ["-b:v", "0"],
            ["-crf", "32"],
            ["-row-mt", "1"],
            ["-c:a", "libopus"],
            ["-b:a", "128k"],
        ] {
            assert!(a.windows(2).any(|w| w == pair), "{a:?} lacks {pair:?}");
        }
        assert!(!a.contains(&"-vn".into()) && !a.contains(&"libx264".into()));
        assert_eq!(a.last().unwrap(), "out.webm");
        let original = strings(args(
            true,
            Format::Webm,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert_eq!(vf(&original), "scale=trunc(iw/2)*2:trunc(ih/2)*2");
    }

    #[test]
    fn quality_sets_the_encoder_level() {
        let level = |x264: bool, format: Format, quality: Quality, flag: &str| {
            let edit = Edit {
                quality,
                ..Edit::default()
            };
            let (i, o) = (Path::new("in.mov"), Path::new("out"));
            let a = strings(args(x264, format, None, Trim::default(), edit, i, o, &[]));
            let at = a.iter().position(|s| s == flag).unwrap();
            assert_eq!(a.iter().filter(|s| *s == flag).count(), 1, "{a:?}");
            a[at + 1].clone()
        };
        for (x264, format, flag, levels) in [
            (true, Format::Mp4, "-crf", ["28", "23", "18"]),
            (false, Format::Mp4, "-q:v", ["6", "3", "2"]),
            (false, Format::Webm, "-crf", ["38", "32", "24"]),
        ] {
            for (q, want) in Quality::ALL.into_iter().zip(levels) {
                assert_eq!(level(x264, format, q, flag), want, "{format:?} {q:?}");
            }
        }
        // Standard is today's output, flag for flag.
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        for (x264, format) in [
            (true, Format::Mp4),
            (false, Format::Mp4),
            (true, Format::Webm),
        ] {
            let standard = Edit {
                quality: Quality::Standard,
                ..Edit::default()
            };
            assert_eq!(
                args(x264, format, None, Trim::default(), standard, i, o, &[]),
                args(
                    x264,
                    format,
                    None,
                    Trim::default(),
                    Edit::default(),
                    i,
                    o,
                    &[]
                )
            );
        }
        crate::i18n::set("en");
        assert_eq!(Quality::Better.label(), "Better picture");
        crate::i18n::set("es");
        assert_eq!(Quality::Smaller.label(), "Archivo más pequeño");
        crate::i18n::set("en");
    }

    #[test]
    fn quality_is_ignored_for_lossless_audio_gif_png_and_mkv() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        for format in [
            Format::Flac,
            Format::Wav,
            Format::Gif,
            Format::Png,
            Format::Mkv,
        ] {
            let standard = args(
                true,
                format,
                None,
                Trim::default(),
                Edit::default(),
                i,
                o,
                &[],
            );
            for quality in Quality::ALL {
                let edit = Edit {
                    quality,
                    ..Edit::default()
                };
                let a = args(true, format, None, Trim::default(), edit, i, o, &[]);
                assert_eq!(a, standard, "{format:?} {quality:?}");
            }
        }
    }

    #[test]
    fn quality_sets_the_sound_bitrate() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let level = |x264: bool, format: Format, edit: Edit, flag: &str| {
            let a = strings(args(x264, format, None, Trim::default(), edit, i, o, &[]));
            assert!(a.iter().filter(|s| *s == flag).count() <= 1, "{a:?}");
            let at = a.iter().position(|s| s == flag)?;
            Some(a[at + 1].clone())
        };
        for (x264, format, flag, levels) in [
            (true, Format::M4a, "-b:a", ["128k", "192k", "256k"]),
            (true, Format::Mp3, "-q:a", ["5", "2", "0"]),
            (true, Format::Mp4, "-b:a", ["128k", "160k", "256k"]),
            (false, Format::Mp4, "-b:a", ["128k", "160k", "256k"]),
            (true, Format::Webm, "-b:a", ["96k", "128k", "192k"]),
        ] {
            for (quality, want) in Quality::ALL.into_iter().zip(levels) {
                let edit = Edit {
                    quality,
                    ..Edit::default()
                };
                let got = level(x264, format, edit, flag);
                assert_eq!(got.as_deref(), Some(want), "{format:?} {quality:?}");
                if matches!(format, Format::Mp4 | Format::Webm) {
                    let muted = Edit { mute: true, ..edit };
                    assert_eq!(level(x264, format, muted, "-b:a"), None, "{format:?}");
                    assert_eq!(level(x264, format, muted, "-c:a"), None, "{format:?}");
                }
            }
        }
    }

    #[test]
    fn audio_formats_show_the_quality_choice() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let mut d = ConvertDialog::new(vec![PathBuf::from("a.wav")]);
        d.format = Format::Mp3;
        d.mp3 = true;
        let mut h = egui_kittest::Harness::new_ui_state(
            |ui, d: &mut ConvertDialog| {
                super::ui(ui, d, &mut false);
            },
            d,
        );
        let combo = |h: &egui_kittest::Harness<'_, ConvertDialog>| {
            h.query_all(egui_kittest::kittest::by().role(egui::accesskit::Role::ComboBox))
                .any(|n| n.label().as_deref() == Some("Quality"))
        };
        assert!(combo(&h), "MP3 shows Quality");
        h.query_all(egui_kittest::kittest::by().role(egui::accesskit::Role::ComboBox))
            .find(|n| n.label().as_deref() == Some("Quality"))
            .unwrap()
            .click();
        h.run();
        h.get_by_label("Better sound").click();
        h.run();
        assert_eq!(h.state().edit.quality, Quality::Better);
        h.state_mut().format = Format::Flac;
        h.run();
        assert!(!combo(&h), "FLAC hides Quality");
    }

    #[test]
    fn quality_choice_lands_in_the_action() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let mut h = egui_kittest::Harness::new_ui_state(
            |ui, (d, out): &mut (ConvertDialog, Option<Action>)| {
                if let Some(a) = super::ui(ui, d, &mut false) {
                    *out = Some(a);
                }
            },
            (ConvertDialog::new(vec![PathBuf::from("a.mov")]), None),
        );
        h.query_all(egui_kittest::kittest::by().role(egui::accesskit::Role::ComboBox))
            .find(|n| n.label().as_deref() == Some("Quality"))
            .expect("quality combo box")
            .click();
        h.run();
        h.get_by_label("Better picture").click();
        h.run();
        h.get_by_label("Convert").click();
        h.run();
        let Some(Action::ConvertMedia { edit, .. }) = &h.state().1 else {
            panic!("no convert action");
        };
        assert_eq!(edit.quality, Quality::Better);
    }

    #[test]
    fn webm_needs_both_encoders() {
        let only = |names: &'static [&'static str]| move |n: &str| names.contains(&n);
        assert!(makes(Format::Webm, only(&["libvpx-vp9", "libopus"])));
        assert!(!makes(Format::Webm, only(&["libvpx-vp9"])));
        assert!(!makes(Format::Webm, only(&["libopus", "libmp3lame"])));
        assert!(!makes(Format::Mp3, only(&["libvpx-vp9", "libopus"])));
        assert!(makes(Format::Mp3, only(&["libmp3lame"])));
        for always in [
            Format::Wav,
            Format::Flac,
            Format::M4a,
            Format::Mp4,
            Format::Gif,
        ] {
            assert!(makes(always, only(&[])), "{always:?}");
        }
    }

    #[test]
    fn opus_arguments_drop_video_and_use_libopus() {
        let (i, o) = (Path::new("in.mov"), Path::new("out.opus"));
        for (quality, rate) in Quality::ALL.into_iter().zip(["96k", "128k", "192k"]) {
            let edit = Edit {
                quality,
                ..Edit::default()
            };
            let a = strings(args(
                true,
                Format::Opus,
                None,
                Trim::default(),
                edit,
                i,
                o,
                &[],
            ));
            assert!(
                a.contains(&"-vn".into()) && !a.contains(&"-c:v".into()),
                "{a:?}"
            );
            assert!(a.windows(2).any(|w| w == ["-map", "0:a:0"]), "{a:?}");
            assert!(a.windows(2).any(|w| w == ["-c:a", "libopus"]), "{a:?}");
            assert!(
                a.windows(2).any(|w| w == ["-b:a", rate]),
                "{quality:?} {a:?}"
            );
            assert!(!a.contains(&"-vf".into()), "{a:?}");
            assert_eq!(a.last().unwrap(), "out.opus");
        }
        assert!(!takes_crop(Format::Opus));
        assert!(takes_even_volume(Format::Opus));
    }

    #[test]
    fn makes_opus_only_with_libopus() {
        let only = |names: &'static [&'static str]| move |n: &str| names.contains(&n);
        assert_eq!(needs(Format::Opus), ["libopus"]);
        assert!(makes(Format::Opus, only(&["libopus"])));
        assert!(!makes(Format::Opus, only(&[])));
        assert!(!makes(Format::Opus, only(&["libmp3lame", "libvpx-vp9"])));
    }

    #[test]
    fn opus_extension_and_labels() {
        assert_eq!(Format::Opus.extension(), "opus");
        crate::i18n::set("en");
        assert_eq!(Format::Opus.label(), "Opus (audio)");
        assert!(tr("tool_jobs.no_opus_encoder").contains("libopus"));
        crate::i18n::set("es");
        assert_eq!(Format::Opus.label(), "Opus (audio)");
        assert!(tr("tool_jobs.no_opus_encoder").starts_with("Este ffmpeg"));
        crate::i18n::set("en");
    }

    /// The Opus output's codec and sample rate by ffprobe, or None when ffmpeg cannot make Opus.
    fn to_opus(edit: Edit) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = keel_core::find_tool("ffmpeg")?;
        if !can_make(&ffmpeg, Format::Opus) {
            eprintln!("skipped Opus: this ffmpeg has no libopus");
            return None;
        }
        let Some(ffprobe) = keel_core::find_tool("ffprobe") else {
            eprintln!("skipped: ffprobe is not installed");
            return None;
        };
        let song = dir.path().join("tone.wav");
        let made = Command::new(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=1")
            .arg(&song)
            .status()
            .unwrap();
        assert!(made.success(), "ffmpeg could not make the test tone");
        run(
            std::slice::from_ref(&song),
            Format::Opus,
            None,
            Trim::default(),
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = dir.path().join("tone.opus");
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
        let probe = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,sample_rate",
            ])
            .args(["-of", "default=nw=1"])
            .arg(&out)
            .output()
            .unwrap();
        Some(String::from_utf8_lossy(&probe.stdout).into_owned())
    }

    #[test]
    fn converts_a_clip_to_opus() {
        if let Some(text) = to_opus(Edit::default()) {
            assert!(text.contains("codec_name=opus"), "{text}");
        }
    }

    #[test]
    fn even_volume_converts_to_opus() {
        let edit = Edit {
            even_volume: true,
            ..Edit::default()
        };
        if let Some(text) = to_opus(edit) {
            assert!(text.contains("codec_name=opus"), "{text}");
            assert!(text.contains("sample_rate=48000"), "{text}");
        }
    }

    #[test]
    fn converts_a_video_with_sound_to_opus() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        if !can_make(&keel_core::find_tool("ffmpeg").unwrap(), Format::Opus) {
            eprintln!("skipped Opus: this ffmpeg has no libopus");
            return;
        }
        run(
            std::slice::from_ref(&clip),
            Format::Opus,
            None,
            Trim::default(),
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let head = std::fs::read(dir.path().join("clip.opus")).unwrap();
        assert!(head.starts_with(b"OggS"));
    }

    #[test]
    fn wav_and_webm_names_and_labels() {
        assert_eq!(Format::Wav.extension(), "wav");
        assert_eq!(Format::Webm.extension(), "webm");
        crate::i18n::set("en");
        assert_eq!(Format::Wav.label(), "WAV (uncompressed audio)");
        assert_eq!(Format::Webm.label(), "WebM (VP9 video)");
        crate::i18n::set("es");
        assert_eq!(Format::Wav.label(), "WAV (audio sin comprimir)");
        assert_eq!(Format::Webm.label(), "WebM (vídeo VP9)");
        crate::i18n::set("en");
    }

    #[test]
    fn converts_a_clip_and_its_sound_to_wav_and_webm() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let ffmpeg = keel_core::find_tool("ffmpeg").unwrap();
        let song = dir.path().join("song.m4a");
        let made = Command::new(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-i"])
            .arg(&clip)
            .args(["-vn", "-c:a", "copy"])
            .arg(&song)
            .status()
            .unwrap();
        assert!(made.success());
        let mut formats = vec![Format::Wav];
        if can_make(&ffmpeg, Format::Webm) {
            formats.push(Format::Webm);
        } else {
            eprintln!("skipped WebM: this ffmpeg has no libvpx-vp9 or libopus");
        }
        for format in formats {
            run(
                &[clip.clone(), song.clone()],
                format,
                Some(480),
                Trim::default(),
                Edit::default(),
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
            for stem in ["clip", "song"] {
                let out = dir.path().join(format!("{stem}.{}", format.extension()));
                let head = std::fs::read(&out).unwrap();
                let magic: &[u8] = if format == Format::Wav {
                    b"RIFF"
                } else {
                    &[0x1A, 0x45, 0xDF, 0xA3]
                };
                assert!(
                    head.starts_with(magic),
                    "{} is not {format:?}",
                    out.display()
                );
            }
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
                Trim::default(),
                Edit::default(),
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
            let out = dir.path().join(format!("clip.{}", format.extension()));
            assert!(std::fs::metadata(out).unwrap().len() > 0);
        }
    }

    #[test]
    fn converts_a_clip_to_gif_when_ffmpeg_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        run(
            std::slice::from_ref(&clip),
            Format::Gif,
            Some(480),
            Trim::default(),
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let gif = std::fs::read(dir.path().join("clip.gif")).unwrap();
        assert!(gif.starts_with(b"GIF8"));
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
            Trim::default(),
            Edit::default(),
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
            Trim::default(),
            Edit::default(),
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
            Trim::default(),
            Edit::default(),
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
            Trim::default(),
            Edit::default(),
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
                Trim::default(),
                Edit::default(),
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

    #[test]
    fn mkv_copies_every_stream_without_reencoding() {
        let (i, o) = (Path::new("in.mov"), Path::new("out.mkv"));
        let edit = Edit {
            turn: Turn::Right,
            quality: Quality::Better,
            mute: false,
            even_volume: true,
            crop: Crop::Square,
            speed: Speed::Double,
        };
        let a = strings(args(
            true,
            Format::Mkv,
            Some(480),
            Trim::default(),
            edit,
            i,
            o,
            &[],
        ));
        let at = |flag: &str, value: &str| a.windows(2).any(|w| w[0] == flag && w[1] == value);
        assert!(at("-map", "0") && at("-c", "copy"), "{a:?}");
        assert!(at("-map", "-0:d?"), "{a:?}");
        for encoding in [
            "-vf", "-c:v", "-c:a", "-crf", "-b:v", "-q:v", "-an", "-af", "-ar",
        ] {
            assert!(!a.iter().any(|s| s == encoding), "{encoding} in {a:?}");
        }
        assert_eq!(Format::Mkv.extension(), "mkv");
        assert!(needs(Format::Mkv).is_empty());
    }

    #[test]
    fn mkv_mute_drops_only_the_audio() {
        let (i, o) = (Path::new("in.mov"), Path::new("out.mkv"));
        let mute = Edit {
            mute: true,
            ..Edit::default()
        };
        let a = strings(args(
            true,
            Format::Mkv,
            None,
            Trim::default(),
            mute,
            i,
            o,
            &[],
        ));
        let all = a.windows(2).position(|w| w == ["-map", "0"]).unwrap();
        let audio = a.windows(2).position(|w| w == ["-map", "-0:a"]).unwrap();
        assert!(all < audio, "{a:?}");
        assert!(a.windows(2).any(|w| w == ["-c", "copy"]), "{a:?}");
        assert!(!a.iter().any(|s| s == "-an" || s == "-c:a"), "{a:?}");
    }

    #[test]
    fn mkv_keeps_the_trim() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let trim = Trim {
            start_ms: Some(1_500),
            end_ms: Some(4_000),
        };
        let a = strings(args(
            true,
            Format::Mkv,
            None,
            trim,
            Edit::default(),
            i,
            o,
            &[],
        ));
        let mp4 = strings(args(
            true,
            Format::Mp4,
            None,
            trim,
            Edit::default(),
            i,
            o,
            &[],
        ));
        let timing = |a: &[String]| {
            let t = a.iter().position(|s| s == "-t").unwrap();
            (a[..9].to_vec(), a[t..t + 2].to_vec())
        };
        assert_eq!(timing(&a), timing(&mp4));
        assert_eq!(timing(&a).1, ["-t", "2.500"]);
    }

    fn stream(index: usize, kind: &str, codec: &str, cover: bool) -> StreamInfo {
        StreamInfo {
            index,
            kind: kind.into(),
            codec: codec.into(),
            cover,
        }
    }

    #[test]
    fn mkv_args_turn_mov_text_into_srt_and_drop_608() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mkv"));
        let streams = [
            stream(0, "video", "h264", false),
            stream(1, "audio", "aac", false),
            stream(2, "subtitle", "mov_text", false),
            stream(3, "subtitle", "eia_608", false),
            stream(4, "subtitle", "mov_text", false),
        ];
        for edit in [
            Edit::default(),
            Edit {
                mute: true,
                ..Edit::default()
            },
        ] {
            let a = strings(args(
                true,
                Format::Mkv,
                None,
                Trim::default(),
                edit,
                i,
                o,
                &streams,
            ));
            let at = |flag: &str, value: &str| a.windows(2).any(|w| w[0] == flag && w[1] == value);
            assert!(
                at("-map", "-0:3") && at("-c:s:0", "srt") && at("-c:s:1", "srt"),
                "{a:?}"
            );
            assert!(!a.iter().any(|s| s == "-c:s:2"), "{a:?}");
            assert!(at("-c", "copy") && at("-map", "0"), "{a:?}");
            assert_eq!(at("-map", "-0:a"), edit.mute, "{a:?}");
        }
        // Other formats ignore the stream list.
        let mp4 = strings(args(
            true,
            Format::Mp4,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &streams,
        ));
        let plain = strings(args(
            true,
            Format::Mp4,
            None,
            Trim::default(),
            Edit::default(),
            i,
            o,
            &[],
        ));
        assert_eq!(mp4, plain);
    }

    #[test]
    fn mkv_trim_args_drop_cover_art() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mkv"));
        let streams = [
            stream(0, "video", "h264", false),
            stream(1, "audio", "aac", false),
            stream(2, "video", "mjpeg", true),
        ];
        let trimmed = Trim {
            start_ms: Some(3_000),
            end_ms: None,
        };
        let drops = |trim: Trim| {
            let a = strings(args(
                true,
                Format::Mkv,
                None,
                trim,
                Edit::default(),
                i,
                o,
                &streams,
            ));
            a.windows(2).any(|w| w == ["-map", "-0:2"])
        };
        assert!(drops(trimmed));
        assert!(!drops(Trim::default()));
    }

    #[test]
    fn mkv_args_without_a_probe_are_unchanged() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mkv"));
        let trim = Trim {
            start_ms: Some(3_000),
            end_ms: Some(5_000),
        };
        let a = strings(args(
            true,
            Format::Mkv,
            None,
            trim,
            Edit::default(),
            i,
            o,
            &[],
        ));
        let rest = a.iter().position(|s| s == "-map").unwrap();
        let progress = a.iter().position(|s| s == "-progress").unwrap();
        assert_eq!(
            a[rest..progress],
            ["-map", "0", "-map", "-0:d?", "-c", "copy"]
        );
        // Copied subtitles need no option.
        let copied = [
            stream(0, "subtitle", "hdmv_pgs_subtitle", false),
            stream(1, "subtitle", "subrip", false),
            stream(2, "subtitle", "ass", false),
            stream(3, "subtitle", "dvd_subtitle", false),
        ];
        let b = strings(args(
            true,
            Format::Mkv,
            None,
            trim,
            Edit::default(),
            i,
            o,
            &copied,
        ));
        assert_eq!(a, b);
    }

    #[test]
    fn stream_infos_reads_ffprobe() {
        let v = serde_json::json!({"streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "disposition": {"attached_pic": 0}},
            {"index": 1, "codec_type": "video", "codec_name": "png", "disposition": {"attached_pic": 1}},
            {"index": 2, "codec_type": "subtitle", "codec_name": "mov_text"}
        ]});
        let s = stream_infos(&v);
        assert_eq!(s.len(), 3);
        assert!(!s[0].cover && s[1].cover && s[2].kind == "subtitle" && s[2].codec == "mov_text");
        assert!(stream_infos(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn converting_to_mkv_keeps_the_codec() {
        let Some(ffprobe) = keel_core::find_tool("ffprobe") else {
            eprintln!("skipped: ffprobe is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let streams = |path: &Path| {
            let out = Command::new(&ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name",
                ])
                .args(["-of", "csv=p=0"])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let convert = |src: &Path, edit: Edit| {
            run(
                &[src.to_path_buf()],
                Format::Mkv,
                None,
                Trim::default(),
                edit,
                &|_| {},
                &AtomicBool::new(false),
            )
        };
        convert(&clip, Edit::default()).unwrap();
        let mkv = dir.path().join("clip.mkv");
        assert_eq!(streams(&mkv), streams(&clip));
        let (a, b) = (
            probe(&clip).duration.unwrap(),
            probe(&mkv).duration.unwrap(),
        );
        assert!((a - b).abs() <= 0.04, "{a} against {b}");
        // An .mkv input gets a new name, and the mute leaves the picture alone.
        let mute = Edit {
            mute: true,
            ..Edit::default()
        };
        convert(&mkv, mute).unwrap();
        let quiet = dir.path().join("clip - converted 1.mkv");
        assert_eq!(streams(&quiet).trim(), "mpeg4,video");
        assert_eq!(streams(&mkv), streams(&clip));
        // Audio-only: copied as is, but muted it would be empty.
        let song = dir.path().join("song.m4a");
        run(
            std::slice::from_ref(&clip),
            Format::M4a,
            None,
            Trim::default(),
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        std::fs::rename(dir.path().join("clip.m4a"), &song).unwrap();
        convert(&song, Edit::default()).unwrap();
        assert_eq!(streams(&dir.path().join("song.mkv")).trim(), "aac,audio");
        let error = convert(&song, mute).unwrap_err();
        assert!(
            format!("{error:#}").contains("has no picture; it would be empty without its sound"),
            "{error:#}"
        );
        assert!(!dir.path().join("song - converted 1.mkv").exists());
    }

    /// ffmpeg and ffprobe, or None (and a skip note) when either is missing.
    fn tools() -> Option<(PathBuf, PathBuf)> {
        let (Some(ffmpeg), Some(ffprobe)) = (
            keel_core::find_tool("ffmpeg"),
            keel_core::find_tool("ffprobe"),
        ) else {
            eprintln!("skipped: ffmpeg or ffprobe is not installed");
            return None;
        };
        Some((ffmpeg, ffprobe))
    }

    fn to_mkv(src: &Path, trim: Trim) -> Result<()> {
        run(
            &[src.to_path_buf()],
            Format::Mkv,
            None,
            trim,
            Edit::default(),
            &|_| {},
            &AtomicBool::new(false),
        )
        .map(drop)
    }

    #[test]
    fn mkv_remux_keeps_mp4_soft_subtitles_as_srt() {
        let Some((ffmpeg, ffprobe)) = tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let Some(clip) = test_clip(dir.path()) else {
            return;
        };
        let srt = dir.path().join("subs.srt");
        std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nhello\n").unwrap();
        let subbed = dir.path().join("subbed.mp4");
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-y", "-i"])
            .arg(&clip)
            .arg("-i")
            .arg(&srt)
            .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s", "mov_text"])
            .arg(&subbed)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the subtitled clip");
        to_mkv(&subbed, Trim::default()).unwrap();
        let out = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "csv=p=0",
            ])
            .arg(dir.path().join("subbed.mkv"))
            .output()
            .unwrap();
        let codecs = String::from_utf8(out.stdout).unwrap();
        assert!(codecs.lines().any(|l| l.trim() == "subrip"), "{codecs}");
    }

    #[test]
    fn a_trimmed_mkv_remux_of_a_clip_with_cover_art_keeps_the_trim() {
        let Some((ffmpeg, _)) = tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (clip, cover, covered) = (
            dir.path().join("clip.mp4"),
            dir.path().join("cover.png"),
            dir.path().join("covered.mp4"),
        );
        let make = |args: &[&str], out: &Path| {
            let status = Command::new(&ffmpeg)
                .args(["-v", "error", "-nostdin", "-y"])
                .args(args)
                .arg(out)
                .status()
                .unwrap();
            assert!(status.success(), "ffmpeg could not make {}", out.display());
        };
        make(
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=10:size=160x120:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=10",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-shortest",
            ],
            &clip,
        );
        make(
            &["-f", "lavfi", "-i", "color=c=red:s=64x64", "-frames:v", "1"],
            &cover,
        );
        make(
            &[
                "-i",
                clip.to_str().unwrap(),
                "-i",
                cover.to_str().unwrap(),
                "-map",
                "0",
                "-map",
                "1",
                "-c",
                "copy",
                "-disposition:v:1",
                "attached_pic",
            ],
            &covered,
        );
        let trim = Trim {
            start_ms: Some(3_000),
            end_ms: None,
        };
        to_mkv(&covered, trim).unwrap();
        let length = probe(&dir.path().join("covered.mkv")).duration.unwrap();
        assert!(length < 8.0, "{length}");
    }

    #[test]
    fn convert_errors_follow_the_window_language() {
        let trim = Trim {
            start_ms: Some(2000),
            end_ms: Some(1000),
        };
        let go = || {
            run(
                &[PathBuf::from("clip.mp4")],
                Format::Mp4,
                None,
                trim,
                Edit::default(),
                &|_| {},
                &AtomicBool::new(false),
            )
            .unwrap_err()
            .to_string()
        };
        crate::i18n::set("es");
        let spanish = go();
        crate::i18n::set("en");
        assert_eq!(spanish, "El fin debe ser posterior al inicio");
        assert_eq!(go(), "The end must be after the start");
    }

    #[test]
    fn crop_filter_comes_after_the_turn_and_before_the_scale() {
        let (i, o) = (Path::new("in.mov"), Path::new("out.mp4"));
        let vf = |edit| {
            let a = strings(args(
                true,
                Format::Mp4,
                None,
                Trim::default(),
                edit,
                i,
                o,
                &[],
            ));
            a[a.iter().position(|s| s == "-vf").unwrap() + 1].clone()
        };
        let square = Edit {
            turn: Turn::Right,
            crop: Crop::Square,
            ..Edit::default()
        };
        assert_eq!(
            vf(square),
            "transpose=1,crop=w='if(gte(iw,ih),min(iw,ih*1/1),min(iw,ih*1/1))':\
             h='if(gte(iw,ih),min(ih,iw*1/1),min(ih,iw*1/1))',\
             scale=trunc(iw/2)*2:trunc(ih/2)*2"
        );
        assert_eq!(vf(Edit::default()), "scale=trunc(iw/2)*2:trunc(ih/2)*2");
    }

    #[test]
    fn mkv_and_audio_formats_never_crop() {
        let (i, o) = (Path::new("in.mov"), Path::new("out"));
        let edit = Edit {
            crop: Crop::SixteenNine,
            ..Edit::default()
        };
        for format in [
            Format::Mkv,
            Format::Mp3,
            Format::M4a,
            Format::Flac,
            Format::Wav,
        ] {
            let a = strings(args(true, format, None, Trim::default(), edit, i, o, &[]));
            assert!(!a.iter().any(|s| s.contains("crop=")), "{format:?}: {a:?}");
            assert!(!takes_crop(format));
        }
        for format in [Format::Mp4, Format::Webm, Format::Gif, Format::Png] {
            let a = strings(args(true, format, None, Trim::default(), edit, i, o, &[]));
            assert!(a.iter().any(|s| s.contains("crop=")), "{format:?}: {a:?}");
        }
    }

    /// Converts a `size` test clip with `crop` to `format`; the output's picture size.
    fn cropped_size(size: &str, crop: Crop, format: Format) -> Option<(u32, u32)> {
        let ffprobe = keel_core::find_tool("ffprobe")?;
        let dir = tempfile::tempdir().unwrap();
        let clip = sized_clip(dir.path(), size)?;
        let src = dir.path().join("clip.mkv");
        std::fs::rename(&clip, &src).unwrap();
        let edit = Edit {
            crop,
            ..Edit::default()
        };
        run(
            std::slice::from_ref(&src),
            format,
            None,
            Trim::default(),
            edit,
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let out = Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=width,height", "-of", "csv=p=0"])
            .arg(src.with_extension(format.extension()))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let (w, h) = text.trim().split_once(',').unwrap();
        Some((w.parse().unwrap(), h.parse().unwrap()))
    }

    #[test]
    fn crops_a_clip_to_a_square_and_to_16_9() {
        let Some(square) = cropped_size("320x240", Crop::Square, Format::Mp4) else {
            eprintln!("skipped: ffmpeg or ffprobe is not installed");
            return;
        };
        assert_eq!(square, (240, 240));
        assert_eq!(
            cropped_size("320x240", Crop::SixteenNine, Format::Mp4),
            Some((320, 180))
        );
        assert_eq!(
            cropped_size("240x320", Crop::SixteenNine, Format::Mp4),
            Some((180, 320))
        );
    }

    #[test]
    fn png_frame_takes_the_crop() {
        let Some(size) = cropped_size("320x240", Crop::FourThree, Format::Png) else {
            eprintln!("skipped: ffmpeg or ffprobe is not installed");
            return;
        };
        // Already 4:3: unchanged; a square cut shows the crop reached the PNG chain.
        assert_eq!(size, (320, 240));
        assert_eq!(
            cropped_size("320x240", Crop::Square, Format::Png),
            Some((240, 240))
        );
    }

    #[test]
    fn dialog_action_carries_the_crop() {
        use egui_kittest::kittest::Queryable;
        crate::i18n::set("en");
        let mut h = egui_kittest::Harness::new_ui_state(
            |ui, (d, out): &mut (ConvertDialog, Option<Action>)| {
                if let Some(a) = super::ui(ui, d, &mut false) {
                    *out = Some(a);
                }
            },
            (ConvertDialog::new(vec![PathBuf::from("a.mov")]), None),
        );
        h.query_all(egui_kittest::kittest::by().role(egui::accesskit::Role::ComboBox))
            .find(|n| n.label().as_deref() == Some("Crop"))
            .expect("crop combo box")
            .click();
        h.run();
        h.get_by_label("Square").click();
        h.run();
        h.get_by_label("Convert").click();
        h.run();
        let crop = |h: &egui_kittest::Harness<'_, (ConvertDialog, Option<Action>)>| {
            let Some(Action::ConvertMedia { edit, .. }) = &h.state().1 else {
                panic!("no convert action");
            };
            edit.crop
        };
        assert_eq!(crop(&h), Crop::Square);
        // MKV only copies the streams: the kept choice is not sent.
        h.state_mut().0.format = Format::Mkv;
        h.state_mut().1 = None;
        h.run();
        h.get_by_label("Convert").click();
        h.run();
        assert_eq!(crop(&h), Crop::None);
    }
}
