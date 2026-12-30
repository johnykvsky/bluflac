//! Opens a disc folder, image or drive and lists its titles and audio tracks.

use crate::cover::{self, Cover};
use crate::dvd;
use crate::ffmpeg::{self, Input, Probe};
use crate::iso;
use crate::mpls::{self, Playlist};
use anyhow::{Context, Result, bail, ensure};
use std::cmp::Reverse;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// All times are in 90 kHz ticks, as in the streams of every disc.
pub const TICKS_PER_SECOND: u64 = 90_000;

pub struct Disc {
    /// The folder, image or drive.
    pub path: PathBuf,
    pub titles: Vec<Title>,
    /// What could not be read, for the user.
    pub warnings: Vec<String>,
    /// The front cover next to the disc, or a picture from the disc.
    pub cover: Option<Cover>,
    name: String,
}

pub struct Title {
    pub kind: Kind,
    pub input: Input,
    pub audio: Vec<Audio>,
    pub video: Option<Video>,
    pub subtitles: Vec<Subtitle>,
    /// Where tracks start, then the end of the last one.
    pub points: Vec<u64>,
    /// Empty, or one for each track. Only MKV files have them.
    pub names: Vec<String>,
    /// Time stamp in the stream at which the title starts.
    pub origin: i64,
    /// Places where one clip follows another.
    pub joins: usize,
    /// Copy protection and menus play the same clip again and again.
    pub repeats: bool,
}

/// The numbers are those on the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bluray { playlist: u32 },
    DvdVideo { title: u32 },
    DvdAudio { set: u32, title: u32 },
    Matroska,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    /// The number ffmpeg gives this stream, unless it cannot read it.
    pub index: Option<u32>,
    pub codec: String,
    pub is_lossless: bool,
    /// Atmos or DTS:X: sounds with a place in the room, besides the channels.
    pub has_objects: bool,
    /// The stereo version inside a TrueHD Atmos stream, for two speakers.
    pub from_atmos: bool,
    pub channels: usize,
    /// "stereo", "5.1", …
    pub layout: String,
    /// The same as ffmpeg writes it, which also says where the speakers stand.
    pub speakers: String,
    pub rate: u32,
    /// Only lossless audio has a bit depth.
    pub bits: Option<u32>,
    pub lang: String,
}

#[derive(Debug, Clone)]
pub struct Video {
    /// The number ffmpeg gives this stream.
    pub index: u32,
    /// "H.264, 1920×1080"
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Subtitle {
    pub index: u32,
    pub lang: String,
}

/// What can be done with an audio track without losing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// One FLAC file per chapter.
    Flac,
    /// The original stream in one file. Objects survive only there, and lossy audio
    /// would get bigger as FLAC, but not better.
    Copy,
}

impl Audio {
    pub fn action(&self) -> Result<Action, &'static str> {
        if self.index.is_none() {
            return Err("cannot be read");
        }
        // MKV files can have more than FLAC can hold.
        let fits = self.channels <= 8 && self.bits.is_some_and(|b| b <= 24);
        if self.has_objects || !self.is_lossless || !fits {
            Ok(Action::Copy)
        } else {
            Ok(Action::Flac)
        }
    }

    /// What the name of the album folder needs so that the FLAC files of the stereo and
    /// the surround version do not get in each other's way.
    pub fn folder_suffix(&self) -> String {
        if self.from_atmos {
            " (Atmos stereo)".into()
        } else if self.channels > 2 && self.action() == Ok(Action::Flac) {
            format!(" ({})", self.layout)
        } else {
            String::new()
        }
    }

    /// Codec, channels, sample rate, bit depth and language.
    pub fn facts(&self) -> [String; 5] {
        [
            self.codec.clone(),
            self.layout.clone(),
            match self.rate {
                0 => String::new(),
                rate => format!("{} kHz", f64::from(rate) / 1000.0),
            },
            self.bits.map(|b| format!("{b}-bit")).unwrap_or_default(),
            self.lang.clone(),
        ]
    }
}

impl Title {
    pub fn duration(&self) -> u64 {
        self.points.last().copied().unwrap_or(0)
    }

    pub fn tracks(&self) -> usize {
        self.points.len().saturating_sub(1)
    }

    /// The audio tracks that can go into a video file: the streams of the disc.
    pub fn video_audio(&self) -> impl Iterator<Item = usize> {
        let tracks = self.audio.iter().enumerate();
        tracks
            .filter(|(_, a)| a.index.is_some() && !a.from_atmos)
            .map(|(i, _)| i)
    }

    /// The one of `chosen` that players should play first: the best lossless stereo.
    pub fn main_audio(&self, chosen: &[usize]) -> Option<usize> {
        let best = self.best_stereo().filter(|best| chosen.contains(best));
        best.or(chosen.first().copied())
    }

    /// Logos, menus and other things that are hardly music.
    pub fn is_minor(&self) -> bool {
        self.repeats || self.duration() < 60 * TICKS_PER_SECOND
    }

    /// The lossless stereo track with the best quality, the first one on a tie. A real
    /// one is better than the one inside Atmos, which nobody mixed by ear.
    pub fn best_stereo(&self) -> Option<usize> {
        let tracks = self.audio.iter().enumerate();
        tracks
            .filter(|(_, a)| a.action() == Ok(Action::Flac) && a.channels <= 2)
            .max_by_key(|(i, a)| (!a.from_atmos, a.channels, a.rate, a.bits, Reverse(*i)))
            .map(|(i, _)| i)
    }
}

impl Disc {
    /// Slow: ffprobe looks at every title.
    pub fn open(path: &Path) -> Result<Self> {
        let path =
            fs::canonicalize(path).with_context(|| format!("cannot open {}", path.display()))?;
        let opened = path;
        let path = locate(&opened)?;
        let mut disc = Self {
            name: String::new(),
            cover: None,
            titles: Vec::new(),
            warnings: Vec::new(),
            path,
        };
        // A picture that cannot be read is no reason to complain: there may be another.
        let nearby = cover::find(&opened, &disc.path).and_then(|file| Cover::read(&file).ok());
        if is_matroska(&disc.path) {
            disc.add_matroska()?;
            disc.cover = nearby;
            return Ok(disc);
        }
        disc.add_bluray()?;
        if disc.titles.is_empty() {
            disc.add_dvd_audio();
            disc.add_dvd_video();
        }
        if disc.titles.is_empty() {
            disc.warnings
                .insert(0, format!("no audio found on {}", disc.path.display()));
            bail!("{}", disc.warnings.join("\n"));
        }
        if disc.name.is_empty() {
            disc.name = disc.name_of_file();
        }
        disc.cover = nearby.or(disc.cover);
        Ok(disc)
    }

    #[cfg(test)]
    pub fn for_test(path: &str, titles: Vec<Title>) -> Self {
        Self {
            path: path.into(),
            titles,
            warnings: Vec::new(),
            cover: None,
            name: "DISC".into(),
        }
    }

    fn name_of_file(&self) -> String {
        let name = if self.path.is_dir() {
            self.path.file_name()
        } else {
            self.path.file_stem()
        };
        let name = name.unwrap_or_default().to_string_lossy();
        name.replace('_', " ").trim().to_owned()
    }

    /// MakeMKV, for example, saves each title of a disc as such a file.
    fn add_matroska(&mut self) -> Result<()> {
        let input = Input::File(self.path.clone());
        let probe = ffmpeg::probe(&input)
            .with_context(|| format!("cannot read {}", self.path.display()))?;
        ensure!(
            !probe.audio.is_empty(),
            "no audio found in {}",
            self.path.display()
        );
        ensure!(
            probe.duration > 0,
            "{} is not complete: it does not say how long it is",
            self.path.display()
        );
        let points = points(probe.chapters.iter().copied(), probe.duration);
        self.name = without_title_number(&self.name_of_file()).to_owned();
        self.titles.push(Title {
            kind: Kind::Matroska,
            input,
            audio: with_atmos_stereo(probe.audio),
            video: probe.video,
            subtitles: probe.subtitles.into_iter().map(|(_, s)| s).collect(),
            names: track_names(probe.names, points.len() - 1),
            points,
            origin: 0,
            joins: 0,
            repeats: false,
        });
        Ok(())
    }

    fn add_bluray(&mut self) -> Result<()> {
        // Reading playlists needs a folder. Unpacking them takes a moment, they are tiny.
        let unpacked;
        let root = if self.path.is_dir() {
            &self.path
        } else {
            unpacked = unpack_playlists(&self.path)?;
            unpacked.path()
        };
        let folder = root.join("BDMV/PLAYLIST");
        if !folder.is_dir() {
            return Ok(());
        }
        let mut files = fs::read_dir(&folder)
            .and_then(|dir| {
                dir.map(|e| e.map(|e| e.path()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .with_context(|| format!("cannot read {}", folder.display()))?;
        files.sort();
        let mut playlists: Vec<(u32, Playlist)> = Vec::new();
        for file in files {
            let number = file.file_stem().and_then(|s| s.to_str()?.parse().ok());
            let is_mpls = file
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpls"));
            let (true, Some(number)) = (is_mpls, number) else {
                continue;
            };
            let parsed = fs::read(&file)
                .map_err(Into::into)
                .and_then(|data| mpls::parse(&data));
            match parsed {
                // Discs often carry several copies of one playlist.
                Ok(p) if playlists.iter().any(|(_, known)| *known == p) => {}
                // Menus and pictures.
                Ok(p) if p.audio.is_empty() => {}
                Ok(p) => playlists.push((number, p)),
                Err(e) => self
                    .warnings
                    .push(format!("playlist {number} is skipped: {e:#}")),
            }
        }
        self.name = bluray_name(root).unwrap_or_default();
        self.cover = cover::on_bluray(root).and_then(|data| Cover::new(data).ok());

        let inputs: Vec<Input> = playlists
            .iter()
            .map(|(number, _)| Input::bluray(&self.path, *number))
            .collect();
        for ((number, playlist), (input, probe)) in playlists.into_iter().zip(probe_all(inputs)) {
            let probe = probe.unwrap_or_else(|e| {
                self.warnings.push(format!(
                    "playlist {number} cannot be read: {e:#}{}",
                    if root.join("AACS").is_dir() {
                        "\nThis disc is copy protected: use a decrypted copy, or libaacs \
                         with a key for it"
                    } else {
                        ""
                    }
                ));
                Probe::default()
            });
            let audio = with_atmos_stereo(bluray_audio(&playlist, &probe));
            // Only the playlist knows the languages.
            let subtitles = probe.subtitles.into_iter().map(|(id, subtitle)| {
                let known = playlist.subtitles.iter().find(|(p, _)| u32::from(*p) == id);
                Subtitle {
                    lang: known.map_or(subtitle.lang, |(_, lang)| lang.clone()),
                    ..subtitle
                }
            });
            let end = playlist.duration() * 2;
            self.titles.push(Title {
                kind: Kind::Bluray { playlist: number },
                input,
                audio,
                video: probe.video,
                subtitles: subtitles.collect(),
                points: points(playlist.chapters.iter().map(|c| c * 2), end),
                names: Vec::new(),
                origin: playlist
                    .items
                    .first()
                    .map_or(0, |i| i64::from(i.in_time) * 2),
                joins: playlist.items.len().saturating_sub(1),
                repeats: playlist.repeats_clips(),
            });
        }
        Ok(())
    }

    fn add_dvd_audio(&mut self) {
        let found = match dvd::audio_disc(&self.path) {
            Ok(found) => found,
            Err(e) => {
                self.warnings
                    .push(format!("the DVD-Audio part is skipped: {e:#}"));
                return;
            }
        };
        let (kinds, inputs): (Vec<_>, Vec<_>) = found
            .titles
            .into_iter()
            .map(|(set, title, parts, table)| {
                ((Kind::DvdAudio { set, title }, table), Input::Pieces(parts))
            })
            .unzip();
        for ((kind, table), (input, probe)) in kinds.into_iter().zip(probe_all(inputs)) {
            let probe = match probe {
                Ok(probe) if probe.audio.iter().any(|a| a.index.is_some()) => probe,
                other => {
                    let reason = match other {
                        _ if found.is_protected => "the disc is copy protected".into(),
                        Err(e) => format!("{e:#}"),
                        Ok(_) => "ffmpeg does not know this audio. Uncompressed audio (LPCM) \
                                  needs ffmpeg 9.1 or newer, and 20-bit is not supported"
                            .into(),
                    };
                    self.warnings
                        .push(format!("{} cannot be read: {reason}", kind.label()));
                    Probe::default()
                }
            };
            let mut end = 0;
            let starts: Vec<u64> = table
                .lengths
                .iter()
                .map(|length| {
                    end += length;
                    end - length
                })
                .collect();
            self.titles.push(Title {
                kind,
                input,
                audio: probe.audio,
                video: None,
                subtitles: Vec::new(),
                points: points(starts.into_iter(), end),
                names: Vec::new(),
                origin: 0,
                joins: 0,
                repeats: false,
            });
        }
    }

    fn add_dvd_video(&mut self) {
        let count = match dvd::video_titles(&self.path) {
            Ok(count) => count,
            Err(e) => {
                self.warnings
                    .push(format!("the DVD-Video part is skipped: {e:#}"));
                return;
            }
        };
        let inputs = (1..=count)
            .map(|title| Input::Dvd {
                path: self.path.clone(),
                title,
            })
            .collect();
        for (title, (input, probe)) in (1..).zip(probe_all(inputs)) {
            match probe {
                // A slideshow without sound.
                Ok(probe) if probe.audio.is_empty() => {}
                Ok(probe) => self.titles.push(Title {
                    kind: Kind::DvdVideo { title },
                    input,
                    points: points(probe.chapters.iter().copied(), probe.duration),
                    names: Vec::new(),
                    audio: probe.audio,
                    video: probe.video,
                    subtitles: probe.subtitles.into_iter().map(|(_, s)| s).collect(),
                    origin: 0,
                    joins: 0,
                    repeats: false,
                }),
                Err(e) => self
                    .warnings
                    .push(format!("DVD title {title} cannot be read: {e:#}")),
            }
        }
    }

    /// Artist and album. Discs have one name for both, often "Artist - Album", sometimes
    /// "Artist: Album". The user can correct a wrong guess.
    pub fn artist_and_album(&self) -> (String, String) {
        let name = without_notes(&self.name);
        let parts = name.split_once(" - ").or_else(|| name.split_once(": "));
        match parts {
            Some((artist, album)) => (artist.trim().into(), album.trim().into()),
            None => (String::new(), name),
        }
    }

    /// The title to offer first: of the long ones, the one with the best stereo track.
    /// Without lossless stereo it is the longest one.
    pub fn best_title(&self) -> usize {
        let longest = |stereo: bool| {
            let titles = self.titles.iter().filter(|t| !t.repeats);
            let titles = titles.filter(|t| !stereo || t.best_stereo().is_some());
            titles.map(Title::duration).max()
        };
        let stereo = longest(true).is_some();
        let long = longest(stereo).unwrap_or(0) / 5 * 4;
        let titles = self.titles.iter().enumerate();
        titles
            .filter(|(_, t)| !t.repeats && t.duration() >= long)
            .filter(|(_, t)| !stereo || t.best_stereo().is_some())
            .max_by_key(|(i, t)| {
                let audio = t.best_stereo().map(|a| &t.audio[a]);
                let quality = audio.map(|a| (!a.from_atmos, a.rate, a.bits));
                // Some discs have the same title with and without chapters.
                (quality, t.tracks(), t.duration(), Reverse(*i))
            })
            .map_or(0, |(i, _)| i)
    }
}

/// File names of images often end with notes about the copy: "Album [DVD9] {Atmos}".
fn without_notes(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some(start) = rest.find(['[', '{']) {
        let close = if rest[start..].starts_with('[') {
            ']'
        } else {
            '}'
        };
        let Some(len) = rest[start..].find(close) else {
            break;
        };
        out += &rest[..start];
        rest = &rest[start + len + 1..];
    }
    out += rest;
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    // The whole name was in brackets.
    if out.is_empty() { name.into() } else { out }
}

impl Kind {
    pub fn label(self) -> String {
        match self {
            Self::Bluray { playlist } => format!("Blu-ray {playlist:05}"),
            Self::DvdVideo { title } => format!("DVD title {title}"),
            Self::DvdAudio { set, title } => format!("DVD-Audio {set}.{title}"),
            Self::Matroska => "MKV file".into(),
        }
    }
}

/// 1:02:03, or 2:03 below an hour.
pub fn clock(ticks: u64) -> String {
    let seconds = ticks / TICKS_PER_SECOND;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Where tracks start, then the end of the last one. Audio before the first chapter
/// belongs to track 1. Many discs end with a chapter that is a fraction of a second
/// long: it is not a track.
fn points(starts: impl Iterator<Item = u64>, end: u64) -> Vec<u64> {
    let mut points = vec![0];
    points.extend(starts.skip(1).filter(|s| s + TICKS_PER_SECOND < end));
    points.push(end);
    points
}

fn is_matroska(path: &Path) -> bool {
    let mut start = [0; 4];
    let read = File::open(path).and_then(|mut file| file.read_exact(&mut start));
    read.is_ok() && start == [0x1A, 0x45, 0xDF, 0xA3]
}

/// MakeMKV adds a number to the file name: "Album_t00.mkv".
fn without_title_number(name: &str) -> &str {
    match name.rsplit_once(" t") {
        Some((before, number))
            if number.len() == 2 && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            before
        }
        _ => name,
    }
}

/// Chapter names as track names. Nothing if they only count: "Chapter 01", "00:04:31".
fn track_names(mut names: Vec<String>, tracks: usize) -> Vec<String> {
    let counts = |name: &String| {
        let mut words = name.split_whitespace();
        let first = words.next().unwrap_or_default().to_lowercase();
        let is_number = |w: &str| w.bytes().all(|b| b.is_ascii_digit());
        let is_chapter = ["chapter", "kapitel", "chapitre", "rozdział", "track"]
            .contains(&first.as_str())
            && words.next().is_some_and(is_number)
            && words.next().is_none();
        let is_time = name.contains(':') && !name.contains(char::is_alphabetic);
        is_chapter || is_time || name.is_empty()
    };
    if names.iter().all(counts) {
        return Vec::new();
    }
    names.resize(tracks, String::new());
    names
}

/// Adds the stereo version that TrueHD Atmos has inside, below the stream itself.
fn with_atmos_stereo(audio: Vec<Audio>) -> Vec<Audio> {
    let mut out = Vec::new();
    for audio in audio {
        let is_source = audio.has_objects && audio.is_lossless && audio.codec.contains("TrueHD");
        let stereo = is_source.then(|| Audio {
            codec: "From Atmos".into(),
            has_objects: false,
            from_atmos: true,
            channels: 2,
            layout: "stereo".into(),
            speakers: "stereo".into(),
            ..audio.clone()
        });
        out.push(audio);
        out.extend(stereo);
    }
    out
}

/// The streams the playlist names, with what ffprobe knows about them.
fn bluray_audio(playlist: &Playlist, probe: &Probe) -> Vec<Audio> {
    let streams = playlist.audio.iter().map(|known| {
        // The codec matters: a TrueHD PID also carries a lossy AC-3 version, which
        // ffmpeg shows as a second stream.
        let found = probe
            .ids
            .iter()
            .zip(&probe.audio)
            .find(|((id, codec), _)| *id == u32::from(known.pid) && codec == known.decoder());
        match found {
            Some((_, audio)) => Audio {
                lang: known.lang.clone(),
                ..audio.clone()
            },
            None => Audio {
                index: None,
                codec: known.codec().into(),
                is_lossless: matches!(known.coding, 0x80 | 0x83 | 0x86),
                has_objects: false,
                from_atmos: false,
                channels: 0,
                layout: known.channels().into(),
                speakers: String::new(),
                rate: known.max_khz() * 1000,
                bits: None,
                lang: known.lang.clone(),
            },
        }
    });
    streams.collect()
}

/// Asks ffprobe about several titles at once. The order stays.
fn probe_all(inputs: Vec<Input>) -> Vec<(Input, Result<Probe>)> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut found = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(input) = inputs.get(i) else {
                return found;
            };
            found.push((i, ffmpeg::probe(input)));
        }
    };
    let mut found: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4).map(|_| scope.spawn(work)).collect();
        let results = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap_or_default());
        results.collect()
    });
    found.sort_by_key(|(i, _)| *i);
    let probes = found.into_iter().map(|(_, probe)| probe);
    inputs.into_iter().zip(probes).collect()
}

/// Finds the disc for a path: the folder or image itself, a folder inside the disc, or
/// the only disc below the folder.
fn locate(path: &Path) -> Result<PathBuf> {
    if !path.is_dir() {
        ensure!(
            iso::is_disc_image(path) || is_matroska(path),
            "{} is neither a disc image nor an MKV file",
            path.display()
        );
        return Ok(path.to_owned());
    }
    let is_part = |name: &OsStr| {
        ["BDMV", "VIDEO_TS", "AUDIO_TS"]
            .iter()
            .any(|part| name.eq_ignore_ascii_case(part))
    };
    if let (Some(name), Some(parent)) = (path.file_name(), path.parent())
        && is_part(name)
    {
        return Ok(parent.to_owned());
    }
    let mut found = Vec::new();
    search(path, 3, &is_part, &mut found)?;
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("no Blu-ray or DVD in {}", path.display()),
        many => {
            let names: Vec<_> = many.iter().map(|p| p.display().to_string()).collect();
            bail!(
                "several discs in this folder, open one of them:\n{}",
                names.join("\n")
            )
        }
    }
}

fn search(
    folder: &Path,
    depth: u32,
    is_part: &dyn Fn(&OsStr) -> bool,
    found: &mut Vec<PathBuf>,
) -> Result<()> {
    let entries: Vec<_> = fs::read_dir(folder)
        .with_context(|| format!("cannot read {}", folder.display()))?
        .flatten()
        .collect();
    if entries.iter().any(|e| is_part(&e.file_name())) {
        found.push(folder.to_owned());
        return Ok(());
    }
    for entry in entries {
        let path = entry.path();
        // Links are not followed: they could lead in a circle.
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 0 {
                // A folder without permission is not worth stopping for.
                let _ = search(&path, depth - 1, is_part, found);
            }
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("iso"))
            && iso::is_disc_image(&path)
        {
            found.push(path);
        }
    }
    found.sort();
    Ok(())
}

/// Blu-ray images have a file system that few programs can read. 7-Zip is one of them.
fn unpack_playlists(image: &Path) -> Result<tempfile::TempDir> {
    let folder = tempfile::tempdir().context("cannot create a temporary folder")?;
    let mut target = std::ffi::OsString::from("-o");
    target.push(folder.path());
    let output = Command::new("7z")
        .args(["x", "-y", "-bd"])
        .arg(target)
        .arg("--")
        .arg(image)
        .args(["BDMV/PLAYLIST/*.mpls", "BDMV/META/DL/*.xml", "AACS/*.cer"])
        .args(["BDMV/META/DL/*.jpg", "BDMV/META/DL/*.png"])
        .stdin(Stdio::null())
        .output()
        .context("cannot run 7z, is 7-Zip installed?")?;
    // 7z also complains about odd headers of images that are fine.
    ensure!(
        output.status.success() || folder.path().join("BDMV/PLAYLIST").is_dir(),
        "7z cannot read {}: {}",
        image.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(folder)
}

/// The disc's own name, when it has one.
fn bluray_name(root: &Path) -> Option<String> {
    let folder = root.join("BDMV/META/DL");
    let xml = fs::read_to_string(folder.join("bdmt_eng.xml")).ok()?;
    let (_, rest) = xml.split_once("<di:name>")?;
    let (name, _) = rest.split_once("</di:name>")?;
    let name = name
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    Some(name.trim().to_owned()).filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(seconds: u64, tracks: u64, audio: &[(u32, usize, bool)]) -> Title {
        let audio = audio.iter().map(|&(rate, channels, has_objects)| Audio {
            index: Some(1),
            codec: "TrueHD".into(),
            is_lossless: true,
            has_objects,
            from_atmos: false,
            channels,
            layout: String::new(),
            speakers: String::new(),
            rate,
            bits: Some(24),
            lang: String::new(),
        });
        let end = seconds * TICKS_PER_SECOND;
        Title {
            kind: Kind::Bluray { playlist: 1 },
            input: Input::bluray(Path::new("/x"), 1),
            audio: audio.collect(),
            video: None,
            subtitles: Vec::new(),
            points: points((0..tracks).map(|t| t * end / tracks), end),
            names: Vec::new(),
            origin: 0,
            joins: 0,
            repeats: false,
        }
    }

    #[test]
    fn lossless_becomes_flac_and_the_rest_is_copied() {
        let t = title(
            100,
            1,
            &[(48_000, 8, true), (96_000, 6, false), (48_000, 2, false)],
        );
        assert_eq!(t.audio[0].action(), Ok(Action::Copy));
        assert_eq!(t.audio[1].action(), Ok(Action::Flac));
        assert_eq!(t.audio[2].action(), Ok(Action::Flac));
        assert_eq!(t.best_stereo(), Some(2));
        let mut lossy = t.audio[2].clone();
        lossy.is_lossless = false;
        assert_eq!(lossy.action(), Ok(Action::Copy));
        let mut float = t.audio[2].clone();
        float.bits = Some(32);
        assert_eq!(float.action(), Ok(Action::Copy));
        lossy.index = None;
        assert!(lossy.action().is_err());
    }

    #[test]
    fn stereo_from_atmos_is_the_last_choice() {
        let mut t = title(100, 1, &[(96_000, 8, true), (48_000, 2, false)]);
        t.audio[0].codec = "TrueHD Atmos".into();
        t.audio = with_atmos_stereo(t.audio);
        assert_eq!(t.audio.len(), 3);
        assert_eq!(t.audio[1].action(), Ok(Action::Flac));
        assert_eq!(t.audio[1].folder_suffix(), " (Atmos stereo)");
        assert_eq!(t.best_stereo(), Some(2));
        t.audio.pop();
        assert_eq!(t.best_stereo(), Some(1));

        // DTS:X and Atmos in E-AC-3 do not have one.
        t.audio.truncate(1);
        t.audio[0].codec = "DTS-HD MA + DTS:X".into();
        assert_eq!(with_atmos_stereo(t.audio).len(), 1);
    }

    #[test]
    fn the_best_title_has_chapters_and_quality() {
        let best = |titles| Disc::for_test("/x", titles).best_title();
        let stereo = [(48_000, 2, false)];
        // The same title twice, once without chapters.
        assert_eq!(
            best(vec![title(3000, 1, &stereo), title(3000, 9, &stereo)]),
            1
        );
        // A better version that is a little shorter wins, a short clip does not.
        let hd = [(96_000, 2, false)];
        assert_eq!(best(vec![title(3000, 9, &stereo), title(2950, 9, &hd)]), 1);
        assert_eq!(best(vec![title(3000, 9, &stereo), title(200, 9, &hd)]), 0);
        // Nothing to rip: the longest one.
        let surround = [(96_000, 6, false)];
        assert_eq!(
            best(vec![title(90, 1, &surround), title(900, 2, &surround)]),
            1
        );
    }

    #[test]
    fn a_stub_at_the_end_is_not_a_track() {
        assert_eq!(
            points([0, 900_000, 1_799_000].into_iter(), 1_800_000),
            [0, 900_000, 1_800_000]
        );
        assert_eq!(points([].into_iter(), 1_800_000), [0, 1_800_000]);
    }

    #[test]
    fn chapter_names_become_track_names() {
        let names = |list: &[&str], n| track_names(list.iter().map(|s| (*s).into()).collect(), n);
        assert_eq!(names(&["Intro", "1999", "Stub"], 2), ["Intro", "1999"]);
        assert_eq!(names(&["Intro"], 2), ["Intro", ""]);
        assert!(names(&["Chapter 01", "Kapitel 2", "00:04:31.000", ""], 4).is_empty());
        assert_eq!(names(&["Track 01", "Chapter One"], 2).len(), 2);
        assert_eq!(without_title_number("Album t00"), "Album");
        assert_eq!(without_title_number("Mr t"), "Mr t");
    }

    #[test]
    fn names_are_split() {
        let mut disc = Disc::for_test("/x", vec![]);
        disc.name = "George Michael - Symphonica".into();
        assert_eq!(
            disc.artist_and_album(),
            ("George Michael".into(), "Symphonica".into())
        );
        disc.name = "Alphaville: Forever Young".into();
        assert_eq!(
            disc.artist_and_album(),
            ("Alphaville".into(), "Forever Young".into())
        );
        disc.name = "A - B: C (2007) [DVD9] {Dolby Atmos}".into();
        assert_eq!(disc.artist_and_album(), ("A".into(), "B: C (2007)".into()));
        for odd in ["[x]", "a [b", "a ] b"] {
            assert_eq!(without_notes(odd), odd);
        }
        disc.name = "Symphonica".into();
        assert_eq!(
            disc.artist_and_album(),
            (String::new(), "Symphonica".into())
        );
    }

    #[test]
    fn the_disc_is_found_from_inside_and_above() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(locate(root).is_err());
        let one = root.join("a/one");
        fs::create_dir_all(one.join("VIDEO_TS")).unwrap();
        assert_eq!(locate(root).unwrap(), one);
        assert_eq!(locate(&one).unwrap(), one);
        assert_eq!(locate(&one.join("VIDEO_TS")).unwrap(), one);
        fs::create_dir_all(root.join("b/BDMV")).unwrap();
        assert!(locate(root).unwrap_err().to_string().contains("several"));
    }
}
