//! Decodes a title once, start to end, and cuts it into tracks by counting samples.
//! Seeking to each chapter instead would lose or repeat samples between tracks.
//! Atmos and lossy streams are copied whole instead, see `copy_stream`.

use crate::cover::Cover;
use crate::disc::TICKS_PER_SECOND;
use crate::disc::{Action, Audio, Kind, Title, clock};
use crate::ffmpeg::{self, Format, Picture, Start, Streams};
use crate::loudness;
use crate::spekinfo;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Tags {
    pub album: Option<String>,
    pub artist: Option<String>,
    pub date: Option<String>,
    /// Empty, or one for each track. An empty name becomes "Track 01".
    pub names: Vec<String>,
}

/// What to rip and where to.
pub struct Job<'a> {
    /// Only named in the info file.
    pub disc: &'a Path,
    pub title: &'a Title,
    /// Not used for a video.
    pub audio: &'a Audio,
    /// Save the picture with these audio tracks instead.
    pub video: Option<&'a [usize]>,
    pub folder: &'a Path,
    pub tags: &'a Tags,
    /// The program that looks at the finished FLAC files.
    pub spekinfo: Option<&'a Path>,
    pub cover: Option<&'a Cover>,
    /// Write ReplayGain tags into FLAC files.
    pub replaygain: bool,
}

/// What happens during a rip.
#[derive(Debug)]
pub enum Event {
    /// Sent at most ten times a second.
    Progress(f32),
    TrackDone {
        number: usize,
        seconds: u64,
        name: String,
    },
    /// The tracks are finished, the loudness of this many is known.
    Measured(usize),
    /// The tracks are finished, spekinfo has checked this many.
    Checked(usize),
    /// Good to know, nothing is wrong.
    Note(String),
    Warning(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Finished tracks are kept.
    Cancelled,
}

/// The part of a rip that talks to the outside.
struct Link<'a> {
    cancel: &'a AtomicBool,
    report: &'a mut dyn FnMut(Event),
    last: Instant,
}

/// What becomes the FLAC files.
struct Tracks<'a> {
    cuts: &'a [u64],
    names: &'a [String],
    paths: &'a [PathBuf],
    tags: &'a Tags,
    cover: Option<Picture<'a>>,
}

/// How far the decoder got, in samples.
struct Count {
    /// Up to the end of the last track.
    used: u64,
    decoded: u64,
}

/// What ffmpeg said on stderr.
#[derive(Default)]
struct Messages {
    problems: usize,
    first: Vec<String>,
    /// Time stamp of the end of the audio, in seconds.
    end: Option<f64>,
}

/// Where tracks start and end, in samples of the decoded stream: the start of each
/// track, then the end of the last one. `lead` is how much later than the title the
/// audio starts, in 90 kHz ticks. It is negative when the decoder also returns audio
/// from before the title.
fn cuts(track_points: &[u64], lead: i64, rate: u32) -> Vec<u64> {
    let to_sample = |ticks: &u64| {
        let from_first = i128::from(*ticks) - i128::from(lead);
        let sample = (from_first * i128::from(rate) + 45_000).div_euclid(90_000);
        u64::try_from(sample).unwrap_or(0)
    };
    track_points.iter().map(to_sample).collect()
}

fn read_messages(from: impl Read) -> Messages {
    let mut found = Messages::default();
    let mut in_report = false;
    for line in BufReader::new(from).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        if let Some(time) = line.strip_prefix("out_time_us=") {
            found.end = time.trim().parse::<f64>().ok().map(|t| t / 1e6);
        }
        // The report is a block of `key=value` lines, from `bitrate` to `progress`.
        in_report |= line.starts_with("bitrate=");
        if !in_report && !ffmpeg::is_chatter(&line) {
            found.problems += 1;
            if found.first.len() < 10 {
                found.first.push(line.into_owned());
            }
        } else if line.starts_with("progress=") {
            in_report = false;
        }
    }
    found
}

/// Difference of two 33-bit time stamps, which may wrap around.
fn pts_difference(a: i64, b: i64) -> i64 {
    const WRAP: i64 = 1 << 33;
    (a - b + WRAP / 2).rem_euclid(WRAP) - WRAP / 2
}

pub fn rip(job: &Job, cancel: &AtomicBool, report: &mut dyn FnMut(Event)) -> Result<Outcome> {
    let &Job {
        title,
        audio,
        folder,
        tags,
        ..
    } = job;
    let action = match job.video {
        Some(_) => Action::Copy,
        None => audio
            .action()
            .map_err(|why| anyhow!("{} {}: {why}", audio.codec, audio.layout))?,
    };
    let count = title.tracks();
    if !tags.names.is_empty() && tags.names.len() != count {
        bail!(
            "{} track names given, but the title has {count} tracks",
            tags.names.len()
        );
    }
    let names: Vec<String> = (1..=count)
        .map(|n| match tags.names.get(n - 1).map(|name| name.trim()) {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => format!("Track {n:02}"),
        })
        .collect();
    // Several copies can share a folder, so each has an info file of its own.
    let info = folder.join(match action {
        Action::Flac => "info.txt".into(),
        Action::Copy => copy_name(job) + ".txt",
    });
    ensure!(!info.exists(), "{} already exists", info.display());
    let mut remarks = Vec::new();
    let mut listen = |event| {
        if let Event::Note(text) | Event::Warning(text) = &event {
            remarks.push(text.clone());
        }
        report(event);
    };
    let cover = match job.cover {
        Some(cover) => {
            let file = tempfile::NamedTempFile::new().context("cannot write the cover")?;
            fs::write(file.path(), &cover.data).context("cannot write the cover")?;
            Some((file, cover))
        }
        None => None,
    };
    let picture = cover.as_ref().map(|(file, cover)| Picture {
        file: file.path(),
        name: cover.file_name(),
        mime: cover.mime(),
    });
    let link = Link {
        cancel,
        report: &mut listen,
        last: Instant::now(),
    };
    let outcome = match action {
        Action::Flac => rip_flac(job, &names, picture, link),
        Action::Copy => copy_stream(job, &names, picture, link),
    }?;
    if outcome == Outcome::Done {
        if let Some(cover) = job.cover {
            save_cover(cover, folder, report);
        }
        let gain = if action == Action::Flac && job.replaygain {
            add_gain(folder, &names, cancel, report)
        } else {
            String::new()
        };
        let mut text = info_text(job, action, &names, &remarks, gain);
        if let (Action::Flac, Some(program)) = (action, job.spekinfo) {
            text += &format!("\n{}", check(program, folder, &names, cancel, report));
        }
        text += concat!("\nMade with bluflac ", env!("CARGO_PKG_VERSION"), "\n");
        if let Err(e) = fs::write(&info, text) {
            // The audio is fine, so this is no reason to fail.
            report(Event::Warning(format!(
                "cannot write {}: {e}",
                info.display()
            )));
        }
    }
    Ok(outcome)
}

/// Next to the audio, where many players look for it. A picture that is there stays.
fn save_cover(cover: &Cover, folder: &Path, report: &mut dyn FnMut(Event)) {
    let path = folder.join(cover.file_name());
    let saved = File::create_new(&path).and_then(|mut file| file.write_all(&cover.data));
    if let Err(e) = saved
        && e.kind() != ErrorKind::AlreadyExists
    {
        report(Event::Warning(format!(
            "cannot save {}: {e}",
            path.display()
        )));
    }
}

/// Measures the loudness and writes it into the tags. Returns the album's gain for the
/// info file. The rip is complete, so whatever goes wrong here is only a remark.
fn add_gain(
    folder: &Path,
    names: &[String],
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Event),
) -> String {
    let files: Vec<PathBuf> = track_files(names).iter().map(|f| folder.join(f)).collect();
    let mut work = || -> Result<Option<String>> {
        let mut progress = |done| report(Event::Measured(done));
        let Some(tracks) = loudness::measure(&files, cancel, &mut progress)? else {
            return Ok(None);
        };
        let Some((tags, album)) = loudness::tags(&tracks) else {
            return Ok(Some(String::new()));
        };
        for (file, tags) in files.iter().zip(&tags) {
            let part = file.with_added_extension("part");
            if let Err(e) = ffmpeg::add_tags(file, tags, &part).and_then(|()| finish(&part, file)) {
                // Best effort: a useless file, and the error matters more.
                let _ = fs::remove_file(&part);
                return Err(e);
            }
        }
        Ok(Some(format!("{album:.2} dB for the album")))
    };
    match work() {
        Ok(Some(gain)) => gain,
        Ok(None) => {
            report(Event::Note(
                "Stopped while measuring the loudness: there are no ReplayGain tags.".into(),
            ));
            String::new()
        }
        Err(e) => {
            report(Event::Warning(format!(
                "ReplayGain tags are missing: {e:#}"
            )));
            String::new()
        }
    }
}

/// Lets spekinfo look at the tracks. Returns its part of the info file. The rip is
/// complete, so whatever goes wrong here is only a remark.
fn check(
    program: &Path,
    folder: &Path,
    names: &[String],
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Event),
) -> String {
    let mut progress = |done| report(Event::Checked(done));
    match spekinfo::check(program, folder, &track_files(names), cancel, &mut progress) {
        Ok(Some(findings)) => {
            let summary = findings.summary();
            report(if findings.has_damage() {
                Event::Warning(summary)
            } else {
                Event::Note(summary)
            });
            findings.table()
        }
        Ok(None) => {
            report(Event::Note("The check with spekinfo was stopped.".into()));
            "The check with spekinfo was stopped.\n".into()
        }
        Err(e) => {
            let text = format!("spekinfo could not check the files: {e:#}");
            report(Event::Warning(text.clone()));
            text + "\n"
        }
    }
}

fn track_files(names: &[String]) -> Vec<String> {
    let file = |(i, name): (usize, &String)| format!("{:02} - {}.flac", i + 1, file_name(name));
    names.iter().enumerate().map(file).collect()
}

/// What was ripped, from where and how it went.
fn info_text(
    job: &Job,
    action: Action,
    names: &[String],
    remarks: &[String],
    gain: String,
) -> String {
    let &Job {
        disc,
        title,
        audio,
        tags,
        ..
    } = job;
    let known = |tag: &Option<String>| tag.clone().unwrap_or_default();
    let facts = |audio: &Audio| {
        let facts = audio.facts().into_iter().filter(|f| !f.is_empty());
        facts.collect::<Vec<_>>().join(", ")
    };
    // The next lines stand below the first one.
    let lines = |lines: Vec<String>| lines.join("\n").replace('\n', "\n            ");
    let chosen = |chosen: &[usize]| chosen.iter().map(|&i| facts(&title.audio[i])).collect();
    let picture = title.video.as_ref().filter(|_| job.video.is_some());
    let subtitles: Vec<&str> = title
        .subtitles
        .iter()
        .filter(|_| job.video.is_some())
        .map(|s| if s.lang.is_empty() { "?" } else { &s.lang })
        .collect();
    let saved = match action {
        _ if job.video.is_some() => {
            "one .mkv file with chapters, everything as on the disc, only LPCM as FLAC"
        }
        Action::Flac => "FLAC, lossless, one file per track",
        Action::Copy if audio.is_lossless => "untouched copy, one .mka file with chapters",
        Action::Copy => "untouched copy of lossy audio, one .mka file with chapters",
    };
    let check = if remarks.is_empty() {
        "no problems found".into()
    } else {
        lines(remarks.to_vec())
    };
    let mut out = String::new();
    for (name, value) in [
        ("Artist", known(&tags.artist)),
        ("Album", known(&tags.album)),
        ("Year", known(&tags.date)),
        // Not the whole path: people share these files.
        (
            "Disc",
            disc.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ),
        ("Title", title.kind.label()),
        ("Video", picture.map_or(String::new(), |v| v.text.clone())),
        (
            "Audio",
            job.video.map_or_else(|| facts(audio), |v| lines(chosen(v))),
        ),
        ("Subtitles", subtitles.join(", ")),
        (
            "Source",
            if audio.from_atmos && job.video.is_none() {
                "the stereo version inside the TrueHD Atmos track, a fold-down of its channels"
                    .into()
            } else {
                String::new()
            },
        ),
        ("Saved as", saved.into()),
        ("Length", clock(title.duration())),
        ("ReplayGain", gain),
        ("Check", check),
    ] {
        if !value.is_empty() {
            out += &format!("{:<12}{value}\n", format!("{name}:"));
        }
    }
    out += "\nTracks:\n";
    for (i, (name, range)) in names.iter().zip(title.points.windows(2)).enumerate() {
        out += &format!("{:>3}  {:>7}  {name}\n", i + 1, clock(range[1] - range[0]));
    }
    out
}

/// The name of a video or a copied stream, without extension. A disc can have several
/// streams.
fn copy_name(job: &Job) -> String {
    let (audio, tags) = (job.audio, job.tags);
    let album = folder_name(
        tags.artist.as_deref().unwrap_or_default(),
        tags.album.as_deref().unwrap_or_default(),
    );
    if job.video.is_some() {
        return album;
    }
    let kind = file_name(&format!("{} {}", audio.codec, audio.layout));
    format!("{album} ({kind})")
}

fn create(folder: &Path) -> Result<()> {
    fs::create_dir_all(folder).with_context(|| format!("cannot create {}", folder.display()))
}

/// Puts a finished file in its place.
fn finish(part: &Path, path: &Path) -> Result<()> {
    File::open(part)
        .and_then(|f| f.sync_all())
        .and_then(|()| fs::rename(part, path))
        .with_context(|| format!("cannot save {}", path.display()))
}

fn rip_flac(
    job: &Job,
    names: &[String],
    cover: Option<Picture>,
    mut link: Link,
) -> Result<Outcome> {
    let &Job {
        title,
        audio,
        folder,
        ..
    } = job;
    let paths: Vec<PathBuf> = track_files(names).iter().map(|f| folder.join(f)).collect();
    for path in &paths {
        ensure!(!path.exists(), "{} already exists", path.display());
    }
    let format = Format::new(audio)?;
    title.input.check_atmos_stereo(&format)?;
    // DVD-Audio counts its own samples: the first one belongs to the first track, and
    // the time may start again at each track.
    let start = match title.kind {
        Kind::DvdAudio { .. } => None,
        _ => Some(title.input.start(format.index, &[])?),
    };
    let cuts = plan(title, start.as_ref(), &format)?;
    create(folder)?;

    let mut decoder = title.input.decode(&format)?;
    let mut pcm = decoder.stdout.take().context("no decoder output")?;
    let messages = decoder.stderr.take().context("no decoder messages")?;
    // Read messages on a thread: a full pipe would stop the decoder.
    let messages = thread::spawn(move || read_messages(messages));

    let tracks = Tracks {
        cuts: &cuts,
        names,
        paths: &paths,
        tags: job.tags,
        cover,
    };
    let result = write_tracks(&mut pcm, &format, &tracks, &mut link);
    if !matches!(result, Ok(Some(_))) {
        // Best effort: it may have ended by itself.
        let _ = decoder.kill();
    }
    drop(pcm);
    let status = decoder.wait().context("the decoder was lost")?;
    let messages = messages.join().unwrap_or_default();
    if matches!(result, Ok(None)) {
        return Ok(Outcome::Cancelled);
    }
    warn(&messages, &mut link);
    let Some(samples) = result? else {
        return Ok(Outcome::Cancelled);
    };
    ensure!(status.success(), "the decoder failed: {status}");
    let end = cuts.last().copied().unwrap_or(0);
    let length = match start {
        Some(start) => messages.end.map(|end| end - start.delay),
        None => Some(end as f64 / f64::from(format.rate)),
    };
    let goes_on = || picture_reaches_end(title);
    if let Some(note) = check_length(&samples, end, length, format.rate, title.joins, goes_on)? {
        (link.report)(Event::Note(note));
    }
    Ok(Outcome::Done)
}

fn warn(messages: &Messages, link: &mut Link) {
    if messages.problems > 0 {
        (link.report)(Event::Warning(format!(
            "ffmpeg reported {} problem(s), the audio may be damaged:\n{}",
            messages.problems,
            messages.first.join("\n")
        )));
    }
}

/// How much later than the title the audio starts, 90 kHz.
fn lead(title: &Title, start: &Start) -> Result<i64> {
    let lead = pts_difference(start.pts, title.origin);
    // libbluray starts at a video key frame, at most a few seconds away.
    ensure!(
        lead.abs() < 30 * 90_000,
        "audio starts {} s away from the title start, cannot place the tracks",
        lead / 90_000
    );
    Ok(lead)
}

fn plan(title: &Title, start: Option<&Start>, format: &Format) -> Result<Vec<u64>> {
    let lead = start.map_or(Ok(0), |start| lead(title, start))?;
    let mut cuts = cuts(&title.points, lead, format.rate);
    // Clips end on whole audio frames, so each join can add up to one frame (11 ms).
    if let Some(end) = cuts.last_mut() {
        *end += title.joins as u64 * u64::from(format.rate) * 11 / 1000;
    }
    ensure!(
        cuts.is_sorted_by(|a, b| a < b),
        "the title has an empty track"
    );
    Ok(cuts)
}

/// Copies the whole title into one Matroska file with chapters. Cutting it into tracks
/// is not possible without harm: the stream can only be entered at certain points.
fn copy_stream(
    job: &Job,
    names: &[String],
    cover: Option<Picture>,
    mut link: Link,
) -> Result<Outcome> {
    let &Job {
        title,
        audio,
        folder,
        tags,
        ..
    } = job;
    let (streams, extension) = match job.video {
        Some(chosen) => {
            let main = title.main_audio(chosen).context("no audio is chosen")?;
            let streams = Streams {
                video: Some(title.video.as_ref().context("this title has no picture")?),
                audio: chosen.iter().map(|&i| &title.audio[i]).collect(),
                default: chosen.iter().position(|i| *i == main).unwrap_or(0),
                subtitles: &title.subtitles,
                has_joins: title.joins > 0,
            };
            (streams, ".mkv")
        }
        None => {
            let streams = Streams {
                video: None,
                audio: vec![audio],
                default: 0,
                subtitles: &[],
                has_joins: title.joins > 0,
            };
            (streams, ".mka")
        }
    };
    let index = streams.audio.first().and_then(|a| a.index);
    let index = index.context("ffmpeg cannot read this stream")?;
    let path = folder.join(copy_name(job) + extension);
    ensure!(!path.exists(), "{} already exists", path.display());
    let audio = streams.audio.iter().filter_map(|a| a.index);
    let subtitles = streams.subtitles.iter().map(|s| s.index);
    let others: Vec<u32> = audio
        .skip(1)
        .chain(streams.video.map(|v| v.index))
        .chain(subtitles)
        .collect();
    let start = title.input.start(index, &others)?;
    // The file starts with the first stream in it.
    let before = start.delay - lead(title, &start)? as f64 / 90_000.0;
    let chapters = tempfile::NamedTempFile::new().context("cannot write chapters")?;
    fs::write(chapters.path(), metadata(title, tags, names, before))
        .context("cannot write chapters")?;
    create(folder)?;

    let part = path.with_added_extension("part");
    let mut copier = title.input.copy(&streams, chapters.path(), cover, &part)?;
    let progress = copier.stdout.take().context("no progress")?;
    let messages = copier.stderr.take().context("no messages")?;
    let messages = thread::spawn(move || read_messages(messages));
    let total = title.duration() as f64 / TICKS_PER_SECOND as f64;
    let mut end = 0.0;
    let mut cancelled = false;
    // ffmpeg reports twice a second, so this also notices "Stop" quickly.
    for line in BufReader::new(progress).lines().map_while(Result::ok) {
        if link.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            // Best effort: it may have ended by itself.
            let _ = copier.kill();
            break;
        }
        let time = line.strip_prefix("out_time_us=");
        if let Some(time) = time.and_then(|t| t.parse::<f64>().ok()) {
            end = time / 1e6;
            (link.report)(Event::Progress((end / total).clamp(0.0, 1.0) as f32));
        }
    }
    let status = copier.wait().context("ffmpeg was lost")?;
    let messages = messages.join().unwrap_or_default();
    if cancelled || !status.success() {
        // Best effort: a useless file, and the error matters more.
        let _ = fs::remove_file(&part);
    }
    if cancelled {
        return Ok(Outcome::Cancelled);
    }
    ensure!(
        status.success(),
        "ffmpeg failed: {}",
        messages.first.join("\n")
    );
    finish(&part, &path)?;
    warn(&messages, &mut link);
    let missing = total + before - end;
    if missing < -3.0 {
        (link.report)(Event::Warning(format!(
            "The file is {:.1} s longer than the title. There may be a gap where two clips of \
             the disc meet.",
            -missing
        )));
    }
    ensure!(
        missing <= 3.0 || (job.video.is_none() && picture_reaches_end(title)),
        "{} stops {missing:.1} s before the end of the title. The file was written, \
         but the end is missing: the disc or the copy may be damaged",
        if job.video.is_some() {
            "the video"
        } else {
            "the audio"
        }
    );
    Ok(Outcome::Done)
}

/// Tags and chapters for ffmpeg. `before` is how many seconds the file starts before
/// the title.
fn metadata(title: &Title, tags: &Tags, names: &[String], before: f64) -> String {
    let escape = |text: &str| {
        let mut out = String::new();
        for c in text.chars() {
            if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    let mut out = String::from(";FFMETADATA1\n");
    // Matroska calls the name of the whole file its title.
    for (key, value) in [
        ("title", &tags.album),
        ("artist", &tags.artist),
        ("date", &tags.date),
    ] {
        if let Some(value) = value {
            out += &format!("{key}={}\n", escape(value));
        }
    }
    let time = |ticks: u64| ((ticks as f64 / 90.0 + before * 1000.0).round() as i64).max(0);
    for (name, range) in names.iter().zip(title.points.windows(2)) {
        out += &format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            time(range[0]),
            time(range[1]),
            escape(name)
        );
    }
    out
}

/// `None` means cancelled.
fn write_tracks(
    pcm: &mut impl Read,
    format: &Format,
    tracks: &Tracks,
    link: &mut Link,
) -> Result<Option<Count>> {
    let &Tracks {
        cuts,
        names,
        paths,
        tags,
        cover,
    } = tracks;
    let frame = (format.bytes() * format.channels) as u64;
    let total = cuts.last().copied().unwrap_or(0) * frame;
    let mut sink = std::io::sink();
    let Some(skipped) = copy(pcm, &mut sink, cuts[0] * frame, 0, total, link)? else {
        return Ok(None);
    };
    let mut used = skipped / frame;
    for (i, path) in paths.iter().enumerate() {
        let want = cuts[i + 1] - cuts[i];
        let mut list = vec![
            ("title", names[i].clone()),
            ("track", format!("{}/{}", i + 1, paths.len())),
        ];
        for (key, value) in [
            ("album", &tags.album),
            ("artist", &tags.artist),
            ("date", &tags.date),
        ] {
            list.extend(value.clone().map(|v| (key, v)));
        }

        let part = path.with_added_extension("part");
        let mut encoder = ffmpeg::encode(format, &list, cover, &part)?;
        let mut input = encoder.stdin.take().context("no encoder input")?;
        let copied = copy(pcm, &mut input, want * frame, used * frame, total, link);
        drop(input);
        let status = encoder.wait().context("the encoder was lost")?;
        let samples = match copied {
            Ok(Some(bytes)) if status.success() && bytes >= frame => bytes / frame,
            other => {
                // Best effort: a useless file, and the error matters more.
                let _ = fs::remove_file(&part);
                if matches!(other, Ok(None)) {
                    return Ok(None);
                }
                ensure!(status.success(), "the encoder failed on {}", part.display());
                other?;
                bail!("the audio ended before track {}", i + 1);
            }
        };
        finish(&part, path)?;
        used += samples;
        (link.report)(Event::TrackDone {
            number: i + 1,
            seconds: samples / u64::from(format.rate),
            name: names[i].clone(),
        });
    }
    // Let the decoder finish: its exit status and the full length are checked later.
    let rest = copy(pcm, &mut sink, u64::MAX, total, total, link)?;
    Ok(rest.map(|rest| Count {
        used,
        decoded: used + rest / frame,
    }))
}

/// Copies up to `bytes`. `before` and `total` are for the progress. `None` means cancelled.
fn copy(
    from: &mut impl Read,
    to: &mut impl Write,
    bytes: u64,
    before: u64,
    total: u64,
    link: &mut Link,
) -> Result<Option<u64>> {
    let mut buffer = vec![0; 1 << 16];
    let mut done = 0;
    while done < bytes {
        if link.cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let want = usize::try_from(bytes - done).map_or(buffer.len(), |n| n.min(buffer.len()));
        let got = match from.read(&mut buffer[..want]) {
            Ok(0) => break,
            Ok(got) => got,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("cannot read from the decoder"),
        };
        to.write_all(&buffer[..got])
            .context("cannot pass audio to the encoder")?;
        done += got as u64;
        if link.last.elapsed() >= Duration::from_millis(100) {
            link.last = Instant::now();
            let part = (before + done) as f64 / total.max(1) as f64;
            (link.report)(Event::Progress(part.min(1.0) as f32));
        }
    }
    Ok(Some(done))
}

/// Tells audio that is shorter than its title from a file that is cut off.
fn picture_reaches_end(title: &Title) -> bool {
    // With several clips, the time stamps say nothing about the whole title.
    if title.joins > 0 {
        return false;
    }
    let end = (title.origin as f64 + title.duration() as f64) / TICKS_PER_SECOND as f64;
    let last = title.input.last_time(end - 20.0);
    last.is_ok_and(|last| (last - end).abs() < 2.0)
}

/// Compares the number of samples with the time stamps. `length` is the time from the
/// first sample to the last one.
fn check_length(
    samples: &Count,
    end: u64,
    length: Option<f64>,
    rate: u32,
    joins: usize,
    picture_reaches_end: impl FnOnce() -> bool,
) -> Result<Option<String>> {
    let seconds = |n: u64| n as f64 / f64::from(rate);
    // Rounding, and up to two frames at each join.
    let allowed = 0.05 + 0.022 * joins as f64;
    let length = length.context("ffmpeg did not report the length, cannot check for lost audio")?;
    let hole = length - seconds(samples.decoded);
    ensure!(
        hole <= allowed,
        "{hole:.2} s of audio is missing. The files were written, but do not trust them: \
         the disc may have read errors"
    );
    // Often the picture goes on for some seconds after the music. If it does not, the
    // file may be cut off.
    let short = seconds(end.saturating_sub(samples.used));
    ensure!(
        short <= 3.0 + allowed || picture_reaches_end(),
        "the audio stops {short:.2} s before the end of the title. The files were written, \
         but the end is missing: the disc or the copy may be damaged"
    );
    Ok((short > allowed).then(|| {
        format!(
            "The audio on the disc ends {short:.2} s before the title does. Nothing is missing."
        )
    }))
}

/// The folder of an album: "Artist - Album".
pub fn folder_name(artist: &str, album: &str) -> String {
    file_name(&match (artist.trim(), album.trim()) {
        ("", "") => "Disc audio".into(),
        ("", one) | (one, "") => one.to_owned(),
        (artist, album) => format!("{artist} - {album}"),
    })
}

/// Makes a name safe as part of a file name, also on Windows, phones and network drives.
/// The tags keep the name as it is.
pub fn file_name(name: &str) -> String {
    let mut clean = String::new();
    for c in name.replace(": ", " - ").chars() {
        match c {
            '/' | '\\' | '|' | ':' => clean.push('-'),
            '"' => clean.push('\''),
            '*' | '?' | '<' | '>' => {}
            c if c.is_control() => clean.push(' '),
            c => clean.push(c),
        }
    }
    let mut clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    // Linux allows 255 bytes, the number and the extension need some of them.
    while clean.len() > 200 {
        clean.pop();
    }
    // A dot in front hides a file, Windows cannot open names that end with one.
    let clean = clean.trim_start_matches('.').trim_end_matches(['.', ' ']);
    if clean.is_empty() {
        "_".into()
    } else {
        clean.trim_start().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cuts_follow_chapters_and_the_audio_start() {
        // Chapters at 0, 10 and 20 s.
        let points = [0, 900_000, 1_800_000, 2_700_000];
        assert_eq!(cuts(&points, 0, 48_000), [0, 480_000, 960_000, 1_440_000]);
        // Audio starts 0.5 s before the title: that part is dropped.
        let early = cuts(&points, -45_000, 48_000);
        assert_eq!(early, [24_000, 504_000, 984_000, 1_464_000]);
        // Audio starts late: the first track is shorter.
        let late = cuts(&points, 45_000, 48_000);
        assert_eq!(late, [0, 456_000, 936_000, 1_416_000]);
    }

    #[test]
    fn no_chapters_is_one_track() {
        assert_eq!(cuts(&[0, 2_700_000], 0, 96_000), [0, 2_880_000]);
    }

    #[test]
    fn chapters_are_shifted_and_escaped() {
        let title = Title {
            kind: Kind::Bluray { playlist: 0 },
            input: ffmpeg::Input::bluray(Path::new("/x"), 0),
            audio: vec![],
            video: None,
            subtitles: Vec::new(),
            names: Vec::new(),
            points: vec![0, 900_000, 1_800_000],
            origin: 0,
            joins: 0,
            repeats: false,
        };
        let names = ["A=B".into(), "Two".into()];
        let text = metadata(&title, &Tags::default(), &names, 0.5);
        assert!(
            text.contains("START=500\nEND=10500\ntitle=A\\=B\n"),
            "{text}"
        );
        assert!(
            text.ends_with("START=10500\nEND=20500\ntitle=Two\n"),
            "{text}"
        );
    }

    #[test]
    fn time_stamps_wrap() {
        assert_eq!(pts_difference(5, (1 << 33) - 5), 10);
        assert_eq!(pts_difference((1 << 33) - 5, 5), -10);
    }

    #[test]
    fn only_real_losses_are_errors() {
        let count = |n| Count {
            used: n,
            decoded: n,
        };
        let check = |n, length| check_length(&count(n), 480_000, Some(length), 48_000, 0, || false);
        assert!(check(480_000, 10.0).unwrap().is_none());
        // Ends early, without a hole: a note.
        assert!(check(435_360, 9.07).unwrap().is_some());
        assert!(check(435_360, 10.0).is_err());
        assert!(check(240_000, 5.0).is_err());
        // Ends much earlier, but the picture shows that the file is complete.
        let short = check_length(&count(240_000), 480_000, Some(5.0), 48_000, 0, || true);
        assert!(short.unwrap().is_some());
    }

    #[test]
    fn messages_are_told_apart_from_the_report() {
        let text = "bad data\nbitrate=1\nout_time_us=2500000\nspeed=9x\nprogress=end\nworse\n";
        let found = read_messages(text.as_bytes());
        assert_eq!((found.problems, found.end), (2, Some(2.5)));
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(file_name("AC/DC"), "AC-DC");
        assert_eq!(file_name("Live: At  Last"), "Live - At Last");
        assert_eq!(file_name("Who? \"Me\" <3 *"), "Who 'Me' 3");
        assert_eq!(
            file_name("...And Justice for All..."),
            "And Justice for All"
        );
        assert_eq!(file_name("Żółć (2024) & Co"), "Żółć (2024) & Co");
        assert_eq!(folder_name("Yes", " Fragile"), "Yes - Fragile");
        assert_eq!(folder_name("", "Fragile"), "Fragile");
        assert_eq!(folder_name("", ""), "Disc audio");
        assert_eq!(file_name(".."), "_");
        assert!(file_name(&"ż".repeat(300)).len() <= 200);
    }
}
