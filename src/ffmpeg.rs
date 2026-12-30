//! Runs `ffprobe` and `ffmpeg`. Their `bluray:` input uses libbluray, which also
//! loads libaacs or MakeMKV's libmmbd for protected discs when one is installed.
//! Their `dvdvideo` input uses libdvdread and libdvdcss.

use crate::disc::{Action, Audio, Subtitle, Video};
use crate::iso::Part;
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Enough data to find audio next to high bitrate video.
const PROBE: [&str; 4] = ["-probesize", "100M", "-analyzeduration", "20M"];

/// What ffmpeg reads for one title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Bluray {
        url: OsString,
        playlist: u32,
    },
    Dvd {
        path: PathBuf,
        title: u32,
    },
    /// DVD-Audio, which ffmpeg does not know: it gets the stream through a pipe.
    Pieces(Vec<Part>),
    /// Matroska.
    File(PathBuf),
}

/// The audio streams of a title.
#[derive(Debug, Default)]
pub struct Probe {
    pub audio: Vec<Audio>,
    /// Id and ffmpeg's codec name for each stream in `audio`.
    pub ids: Vec<(u32, String)>,
    pub video: Option<Video>,
    /// With their ids.
    pub subtitles: Vec<(u32, Subtitle)>,
    /// Chapter starts, 90 kHz.
    pub chapters: Vec<u64>,
    /// One for each chapter, empty if it has none.
    pub names: Vec<String>,
    pub duration: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Format {
    pub index: u32,
    pub rate: u32,
    pub channels: usize,
    pub bits: u32,
    /// ffmpeg must know it, or players send the channels to the wrong speakers.
    pub speakers: String,
    from_atmos: bool,
}

impl Format {
    pub fn new(audio: &Audio) -> Result<Self> {
        let format = Self {
            index: audio.index.context("ffmpeg cannot read this stream")?,
            rate: audio.rate,
            channels: audio.channels,
            bits: audio.bits.context("the bit depth is not known")?,
            speakers: audio.speakers.clone(),
            from_atmos: audio.from_atmos,
        };
        ensure!(
            format.rate > 0
                && (1..=8).contains(&format.channels)
                && (1..=24).contains(&format.bits),
            "unsupported audio format: {format:?}"
        );
        Ok(format)
    }
    /// Bytes per sample in the pipe between decoder and encoder.
    pub fn bytes(&self) -> usize {
        if self.bits <= 16 { 2 } else { 3 }
    }
    /// Makes the decoder return the stereo version. Nothing is mixed here.
    fn option(&self) -> Option<[String; 2]> {
        self.from_atmos
            .then(|| [format!("-downmix:{}", self.index), "stereo".into()])
    }
    fn pcm(&self) -> &'static str {
        if self.bits <= 16 { "s16le" } else { "s24le" }
    }
}

pub struct Start {
    /// Time stamp of the first decoded sample, 90 kHz.
    pub pts: i64,
    /// Seconds from the start of ffmpeg's output to the first sample.
    pub delay: f64,
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split('|')
        .find_map(|part| part.strip_prefix(key)?.strip_prefix('='))
}

/// Like `field`, for text that can have anything in it: `\\` stands before special characters.
fn text_field(line: &str, key: &str) -> String {
    let Some((_, rest)) = line.split_once(&format!("|{key}=")) else {
        return String::new();
    };
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '|' => break,
            '\\' => match chars.next() {
                Some(c @ ('|' | '\\')) => out.push(c),
                // A line break or something like it.
                _ => out.push(' '),
            },
            c => out.push(c),
        }
    }
    out.trim().to_owned()
}

impl Input {
    pub fn bluray(disc: &Path, playlist: u32) -> Self {
        let mut url = OsString::from("bluray:");
        url.push(disc);
        Self::Bluray { url, playlist }
    }

    fn command(&self, program: &str, before: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.args(before).args(PROBE).stdin(Stdio::null());
        match self {
            Self::Bluray { url, playlist } => {
                command.args(["-playlist", &playlist.to_string(), "-i"]);
                command.arg(url);
            }
            Self::Dvd { path, title } => {
                command.args(["-f", "dvdvideo", "-title", &title.to_string(), "-i"]);
                command.arg(path);
            }
            Self::Pieces(_) => {
                command.args(["-f", "mpeg", "-i", "pipe:0"]);
                command.stdin(Stdio::piped());
            }
            Self::File(path) => {
                // Without "file:" a colon in the name would look like a protocol.
                let mut url = OsString::from("file:");
                url.push(path);
                command.args(["-f", "matroska", "-i"]).arg(url);
            }
        }
        command
    }

    /// Starts the command and gives it the data, if it reads from the pipe.
    fn spawn(&self, command: &mut Command) -> Result<Child> {
        let mut child = command
            .spawn()
            .context("cannot run ffmpeg, is it installed?")?;
        if let (Self::Pieces(parts), Some(mut pipe)) = (self, child.stdin.take()) {
            let parts = parts.clone();
            std::thread::spawn(move || {
                let mut feed = || -> io::Result<()> {
                    for part in &parts {
                        let mut file = File::open(&part.file)?;
                        file.seek(SeekFrom::Start(part.offset))?;
                        io::copy(&mut file.take(part.len), &mut pipe)?;
                    }
                    Ok(())
                };
                // ffprobe closes the pipe early, that is normal. After a read error the
                // audio is too short, which `rip` notices.
                let _ = feed();
            });
        }
        Ok(child)
    }

    fn probe(&self, args: &[&str]) -> Result<String> {
        let mut command = self.command("ffprobe", &["-v", "error", "-of", "compact"]);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = self
            .spawn(&mut command)?
            .wait_with_output()
            .context("ffprobe was lost")?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = text.lines().filter(|l| !is_chatter(l)).collect();
            bail!("{}", lines[lines.len().saturating_sub(3)..].join("\n"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Not every stream must have the stereo version. Without it, the decoder returns all
    /// channels, and they would be taken for stereo.
    pub fn check_atmos_stereo(&self, format: &Format) -> Result<()> {
        let Some(option) = format.option() else {
            return Ok(());
        };
        let mut command = self.command("ffprobe", &["-v", "error", "-of", "compact"]);
        command
            .args(option)
            .args(["-select_streams", &format.index.to_string()])
            .args(["-read_intervals", "%+#50"])
            .args(["-show_entries", "frame=channels"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = self
            .spawn(&mut command)?
            .wait_with_output()
            .context("ffprobe was lost")?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut channels = text.lines().filter_map(|l| field(l, "channels")).peekable();
        ensure!(
            channels.peek().is_some() && channels.all(|c| c == "2"),
            "this Atmos track has no stereo version inside"
        );
        Ok(())
    }

    /// `others` are the streams that ffmpeg reads together with `index`.
    pub fn start(&self, index: u32, others: &[u32]) -> Result<Start> {
        let text = self.probe(&[
            "-select_streams",
            &index.to_string(),
            "-read_intervals",
            "%+#50",
            "-show_entries",
            "frame=pts_time:stream=start_time:format=start_time",
        ])?;
        let find = |key| text.lines().find_map(|l| field(l, key));
        let time = |line: &str| field(line, "start_time")?.parse::<f64>().ok();
        // Not `pts`: Matroska counts milliseconds.
        let first: f64 = find("pts_time")
            .and_then(|v| v.parse().ok())
            .context("the audio stream has no time stamps")?;
        let whole = text
            .lines()
            .filter(|l| l.starts_with("format"))
            .find_map(time);
        // On discs, ffmpeg counts from the first of the streams it uses. In files, it counts
        // from the first of all streams.
        let title = if matches!(self, Self::File(_)) {
            whole
        } else {
            let own = text
                .lines()
                .filter(|l| l.starts_with("stream"))
                .find_map(time);
            let more = if others.is_empty() {
                String::new()
            } else {
                self.probe(&["-show_entries", "stream=index,start_time"])?
            };
            let is_used = |line: &&str| {
                let index = field(line, "index").and_then(|v| v.parse().ok());
                index.is_some_and(|i| others.contains(&i))
            };
            let used = more.lines().filter(is_used).filter_map(time);
            used.chain(own).min_by(f64::total_cmp).or(whole)
        };
        let title = title.context("the title has no start time")?;
        Ok(Start {
            pts: (first * 90_000.0).round() as i64,
            delay: first - title,
        })
    }

    /// The last time stamp of the picture, in seconds. Looks only at what follows `from`.
    pub fn last_time(&self, from: f64) -> Result<f64> {
        let text = self.probe(&[
            "-select_streams",
            "v:0",
            "-read_intervals",
            &format!("{from}%"),
            "-show_entries",
            "packet=pts_time",
        ])?;
        let times = text
            .lines()
            .filter_map(|l| field(l, "pts_time")?.parse().ok());
        times.reduce(f64::max).context("no picture")
    }

    pub fn decode(&self, format: &Format) -> Result<Child> {
        // One report at the end, among the messages. `rip` reads the time from it.
        let report = ["-stats_period", "100000", "-progress", "pipe:2"];
        let option = format.option();
        let mut before = [&["-v", "error", "-nostats"][..], &report].concat();
        before.extend(option.iter().flatten().map(String::as_str));
        let mut command = self.command("ffmpeg", &before);
        command
            .args(["-map", &format!("0:{}", format.index)])
            .args(["-f", format.pcm(), "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.spawn(&mut command)
    }

    /// Copies streams as they are into a Matroska file. `chapters` is a metadata file.
    pub fn copy(
        &self,
        streams: &Streams,
        chapters: &Path,
        cover: Option<Picture>,
        output: &Path,
    ) -> Result<Child> {
        let mut before = vec!["-v", "error", "-nostats", "-progress", "pipe:1", "-y"];
        if streams.has_joins {
            // Without this, clocks that differ by less than 10 s leave a hole. Much less
            // than 1 s would take normal differences between streams for a new clock.
            before.extend(["-dts_delta_threshold", "1"]);
        }
        let mut command = self.command("ffmpeg", &before);
        command
            .args(["-f", "ffmetadata", "-i"])
            .arg(chapters)
            .args(["-map_metadata", "1", "-map_chapters", "1", "-c", "copy"]);
        if let Some(video) = streams.video {
            command.args(["-map", &format!("0:{}", video.index)]);
        }
        for (i, audio) in streams.audio.iter().enumerate() {
            let index = audio.index.context("ffmpeg cannot read this stream")?;
            command.args(["-map", &format!("0:{index}")]);
            // Matroska cannot hold the LPCM of discs.
            if audio.codec == "LPCM" && audio.action() == Ok(Action::Flac) {
                command.args([&format!("-c:a:{i}"), "flac"]);
            }
            let default = if i == streams.default { "default" } else { "0" };
            command.args([&format!("-disposition:a:{i}"), default]);
            let name = format!("title={} {}", audio.codec, audio.layout);
            command.args([&format!("-metadata:s:a:{i}"), &name]);
            if !audio.lang.is_empty() {
                let lang = format!("language={}", audio.lang);
                command.args([&format!("-metadata:s:a:{i}"), &lang]);
            }
        }
        for (i, subtitle) in streams.subtitles.iter().enumerate() {
            command.args(["-map", &format!("0:{}", subtitle.index)]);
            command.args([&format!("-disposition:s:{i}"), "0"]);
            if !subtitle.lang.is_empty() {
                let lang = format!("language={}", subtitle.lang);
                command.args([&format!("-metadata:s:s:{i}"), &lang]);
            }
        }
        if let Some(cover) = cover {
            command
                .arg("-attach")
                .arg(cover.file)
                .args(["-metadata:s:t", &format!("mimetype={}", cover.mime)])
                .args(["-metadata:s:t", &format!("filename={}", cover.name)]);
        }
        command
            .args(["-f", "matroska"])
            .arg(output)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.spawn(&mut command)
    }
}

pub fn probe(input: &Input) -> Result<Probe> {
    let text = input.probe(&[
        "-show_entries",
        "stream=index,id,codec_type,codec_name,profile,sample_rate,channels,channel_layout,\
         bits_per_raw_sample,bits_per_sample,width,height:stream_disposition=attached_pic:\
         stream_tags=language:chapter=start_time:\
         chapter_tags=title:format=duration",
    ])?;
    Ok(parse_probe(&text))
}

fn parse_probe(text: &str) -> Probe {
    let mut probe = Probe::default();
    for line in text.lines() {
        let number = |key| field(line, key).and_then(|v| v.parse::<u32>().ok());
        if line.starts_with("chapter|") {
            let start = field(line, "start_time").and_then(|v| v.parse::<f64>().ok());
            if let Some(start) = start {
                probe.chapters.push((start * 90_000.0).round() as u64);
                probe.names.push(text_field(line, "tag:title"));
            }
        } else if line.starts_with("format|") {
            let seconds: f64 = field(line, "duration")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            probe.duration = (seconds * 90_000.0).round() as u64;
        } else if field(line, "codec_type") == Some("video") {
            // Covers are pictures too.
            let is_cover = field(line, "disposition:attached_pic") == Some("1");
            let (width, height) = (number("width"), number("height"));
            if let (None, false, Some(index), Some(width), Some(height)) =
                (&probe.video, is_cover, number("index"), width, height)
            {
                let codec = match field(line, "codec_name").unwrap_or("unknown") {
                    "h264" => "H.264".into(),
                    "hevc" => "H.265".into(),
                    "mpeg2video" => "MPEG-2".into(),
                    "vc1" => "VC-1".into(),
                    other => other.to_uppercase(),
                };
                probe.video = Some(Video {
                    index,
                    text: format!("{codec}, {width}×{height}"),
                });
            }
        } else if field(line, "codec_type") == Some("subtitle") {
            // What Matroska can hold.
            let known = [
                "hdmv_pgs_subtitle",
                "hdmv_text_subtitle",
                "dvd_subtitle",
                "subrip",
                "ass",
                "webvtt",
            ];
            let name = field(line, "codec_name").unwrap_or_default();
            if let (true, Some(index)) = (known.contains(&name), number("index")) {
                let lang = field(line, "tag:language").unwrap_or_default().to_owned();
                probe
                    .subtitles
                    .push((stream_id(line), Subtitle { index, lang }));
            }
        } else if field(line, "codec_type") == Some("audio") {
            let name = field(line, "codec_name").unwrap_or("unknown");
            let profile = field(line, "profile").unwrap_or_default();
            let (codec, is_lossless) = codec(name, profile);
            let channels = number("channels").unwrap_or(0) as usize;
            // "5.1(side)" only says where the speakers stand.
            let layout = match field(line, "channel_layout").unwrap_or("unknown") {
                // MKV files do not say it for LPCM, but it has the usual order.
                "unknown" if name.starts_with("pcm_") && channels == 6 => "5.1",
                "unknown" if name.starts_with("pcm_") && channels == 8 => "7.1",
                layout => layout,
            };
            let speakers = match layout {
                "" | "unknown" => format!("{channels}c"),
                known => known.to_owned(),
            };
            let layout = match layout.split('(').next().unwrap_or_default() {
                "" | "unknown" => match channels {
                    1 => "mono".into(),
                    2 => "stereo".into(),
                    n => format!("{n} channels"),
                },
                known => known.to_owned(),
            };
            let rate = number("sample_rate").unwrap_or(0);
            let bits = number("bits_per_raw_sample").filter(|b| *b > 0);
            let bits = bits.or_else(|| number("bits_per_sample").filter(|b| *b > 0));
            probe.audio.push(Audio {
                // ffmpeg names some formats that it cannot decode.
                index: number("index").filter(|_| channels > 0 && rate > 0),
                codec,
                is_lossless,
                has_objects: profile.contains("Atmos") || profile.contains("DTS:X"),
                from_atmos: false,
                channels,
                layout,
                speakers,
                rate,
                bits: bits.filter(|_| is_lossless),
                lang: field(line, "tag:language").unwrap_or_default().to_owned(),
            });
            probe.ids.push((stream_id(line), name.to_owned()));
        }
    }
    probe
}

fn stream_id(line: &str) -> u32 {
    field(line, "id")
        .and_then(|v| u32::from_str_radix(v.strip_prefix("0x")?, 16).ok())
        .unwrap_or(0)
}

/// The name that people know, and whether the audio is lossless.
fn codec(name: &str, profile: &str) -> (String, bool) {
    let atmos = if profile.contains("Atmos") {
        " Atmos"
    } else {
        ""
    };
    match name {
        "truehd" => (format!("TrueHD{atmos}"), true),
        "mlp" => ("MLP".into(), true),
        "ac3" => ("AC-3".into(), false),
        "eac3" => (format!("E-AC-3{atmos}"), false),
        // "DTS-HD MA + DTS:X" is one of them.
        "dts" if profile.starts_with("DTS") => (profile.into(), profile.starts_with("DTS-HD MA")),
        "dts" => ("DTS".into(), false),
        "mp2" => ("MP2".into(), false),
        name if name.starts_with("pcm_") => ("LPCM".into(), true),
        // Only in MKV files.
        "wavpack" => ("WavPack".into(), true),
        "flac" | "alac" | "tta" => (name.to_uppercase(), true),
        name => (name.to_uppercase(), false),
    }
}

/// Messages that say nothing about the audio: the disc libraries talk a lot, raw samples
/// have no time stamps, and ffmpeg looks at the video too.
/// Lost audio is found by counting samples instead.
pub fn is_chatter(message: &str) -> bool {
    const HARMLESS: [&str; 11] = [
        "non monotonically increasing dts",
        "no timestamp for SPN",
        "Last message repeated",
        "BD-J check",
        "libdvdread:",
        "libdvdnav:",
        "[h264 @",
        "[hevc @",
        "[vc1 @",
        "[mpeg2video @",
        "[mpegvideo @",
    ];
    message.trim().is_empty() || HARMLESS.iter().any(|h| message.contains(h))
}

/// What goes into a Matroska file.
pub struct Streams<'a> {
    pub video: Option<&'a Video>,
    pub audio: Vec<&'a Audio>,
    /// Which one of `audio` players choose.
    pub default: usize,
    pub subtitles: &'a [Subtitle],
    /// The title is made of several clips, and each has a clock of its own.
    pub has_joins: bool,
}

/// The cover as a file.
#[derive(Clone, Copy)]
pub struct Picture<'a> {
    pub file: &'a Path,
    pub name: &'a str,
    pub mime: &'a str,
}

/// Puts more tags into a FLAC file. The audio is copied as it is.
pub fn add_tags(file: &Path, tags: &[(&str, String)], output: &Path) -> Result<()> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-y", "-f", "flac", "-i"])
        .arg(file)
        .args(["-map", "0", "-c", "copy"]);
    for (key, value) in tags {
        command.args(["-metadata", &format!("{key}={value}")]);
    }
    let out = command
        .args(["-f", "flac"])
        .arg(output)
        .stdin(Stdio::null())
        .output()
        .context("cannot run ffmpeg")?;
    ensure!(
        out.status.success(),
        "cannot write tags into {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Prints the loudness of every tenth of a second.
pub fn loudness(file: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-nostats", "-f", "flac", "-i"])
        .arg(file)
        .args(["-map", "0:a", "-af"])
        .arg("ebur128=metadata=1:peak=sample,ametadata=print:file=-")
        .args(["-f", "null", "-"])
        .stdin(Stdio::null());
    command
}

pub fn encode(
    format: &Format,
    tags: &[(&str, String)],
    cover: Option<Picture>,
    output: &Path,
) -> Result<Child> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-y", "-f", format.pcm()])
        .args(["-ar", &format.rate.to_string()])
        .args(["-ch_layout", &format.speakers, "-i", "pipe:0"]);
    if let Some(cover) = cover {
        command
            .arg("-i")
            .arg(cover.file)
            .args(["-map", "0:a", "-map", "1:v", "-c:v", "copy"])
            .args(["-disposition:v", "attached_pic"])
            .args(["-metadata:s:v", "comment=Cover (front)"]);
    }
    for (key, value) in tags {
        command.args(["-metadata", &format!("{key}={value}")]);
    }
    command
        .args(["-c:a", "flac", "-compression_level", "8", "-f", "flac"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("cannot run ffmpeg")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_are_read() {
        let text = "\
stream|index=0|codec_name=h264|profile=High|codec_type=video|id=0x1011|bits_per_raw_sample=8
stream|index=9|codec_name=mjpeg|codec_type=video|width=300|height=300|disposition:attached_pic=1
stream|index=0|codec_name=h264|codec_type=video|width=1920|height=1080|disposition:attached_pic=0
stream|index=8|codec_name=hdmv_pgs_subtitle|codec_type=subtitle|id=0x1200|tag:language=fra
stream|index=1|codec_name=truehd|profile=Dolby TrueHD + Dolby Atmos|codec_type=audio|sample_rate=48000|channels=8|channel_layout=7.1|id=0x1100|bits_per_raw_sample=24
stream|index=2|codec_name=ac3|profile=unknown|codec_type=audio|sample_rate=48000|channels=6|channel_layout=5.1(side)|id=0x1100|bits_per_raw_sample=N/A
stream|index=3|codec_name=dts|profile=DTS-HD MA|codec_type=audio|sample_rate=192000|channels=2|channel_layout=stereo|id=0x1101|bits_per_raw_sample=24|tag:language=eng
stream|index=4|codec_name=dts|profile=DTS-HD HRA|codec_type=audio|sample_rate=96000|channels=6|channel_layout=unknown|id=0x1102|bits_per_raw_sample=24
stream|index=5|codec_name=pcm_s16le|codec_type=audio|sample_rate=48000|channels=2|channel_layout=unknown|bits_per_raw_sample=N/A|bits_per_sample=16
stream|index=6|codec_name=pcm_dvda|codec_type=audio|sample_rate=0|channels=0|bits_per_raw_sample=N/A
chapter|start_time=0.000000
chapter|start_time=24.600000|tag:title=A\\|B \\\\ C
format|duration=24.6
";
        let probe = parse_probe(text);
        let facts: Vec<_> = probe.audio.iter().map(|a| a.facts().join(" ")).collect();
        assert_eq!(
            facts,
            [
                "TrueHD Atmos 7.1 48 kHz 24-bit ",
                "AC-3 5.1 48 kHz  ",
                "DTS-HD MA stereo 192 kHz 24-bit eng",
                "DTS-HD HRA 6 channels 96 kHz  ",
                "LPCM stereo 48 kHz 16-bit ",
                "LPCM 0 channels   ",
            ]
        );
        assert!(probe.audio[0].has_objects && !probe.audio[3].is_lossless);
        assert_eq!(probe.ids[1], (0x1100, "ac3".into()));
        assert_eq!(probe.audio[5].index, None);
        assert_eq!(probe.video.unwrap().text, "H.264, 1920×1080");
        assert_eq!(
            (probe.subtitles[0].0, &*probe.subtitles[0].1.lang),
            (0x1200, "fra")
        );
        assert_eq!(probe.chapters, [0, 2_214_000]);
        assert_eq!(probe.names, ["", "A|B \\ C"]);
        assert_eq!(probe.duration, 2_214_000);
    }

    #[test]
    fn audio_problems_are_not_chatter() {
        assert!(is_chatter("[h264 @ 0x56122a802bc0] no frame!"));
        assert!(!is_chatter("[truehd @ 0x5612] Lossless check failed"));
        assert!(!is_chatter("[dca @ 0x5612] XLL packet is damaged"));
    }
}
