//! ReplayGain 2.0: how much louder or quieter players should play a track or album. Only
//! tags are written, the sound stays as it is.

use crate::ffmpeg;
use anyhow::{Context, Result, bail, ensure};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::thread;

/// What ReplayGain 2.0 aims at, LUFS.
const TARGET: f64 = -18.0;

/// Names and values for one file.
type Tags = Vec<(&'static str, String)>;

/// Of one track.
#[derive(Clone, Debug, Default)]
pub struct Loudness {
    /// Of 0.4 s each, a new one every 0.1 s, LUFS.
    blocks: Vec<f64>,
    /// 1.0 is the loudest a file can hold.
    peak: f64,
}

/// The loudness of all blocks as ITU-R BS.1770 wants it: silence does not count, and
/// neither do parts that are much quieter than the rest. `None` for silence.
fn integrated<'a>(blocks: impl Iterator<Item = &'a f64> + Clone) -> Option<f64> {
    let mean = |gate: f64| {
        let loud = blocks.clone().filter(|b| **b > gate);
        let (count, sum) = loud.fold((0u32, 0.0), |(n, sum), b| {
            (n + 1, sum + 10f64.powf(b / 10.0))
        });
        (count > 0).then(|| 10.0 * (sum / f64::from(count)).log10())
    };
    mean(mean(-70.0)? - 10.0)
}

/// The tags of each track, and the gain of the album. `None` if everything is silent.
pub fn tags(tracks: &[Loudness]) -> Option<(Vec<Tags>, f64)> {
    let gain = |loudness: f64| TARGET - loudness;
    let album = gain(integrated(tracks.iter().flat_map(|t| &t.blocks))?);
    let album_peak = tracks.iter().map(|t| t.peak).fold(0.0, f64::max);
    let tags = tracks.iter().map(|track| {
        let mut tags = vec![
            ("REPLAYGAIN_ALBUM_GAIN", format!("{album:.2} dB")),
            ("REPLAYGAIN_ALBUM_PEAK", format!("{album_peak:.6}")),
        ];
        // A silent track has none.
        if let Some(loudness) = integrated(track.blocks.iter()) {
            tags.push(("REPLAYGAIN_TRACK_GAIN", format!("{:.2} dB", gain(loudness))));
            tags.push(("REPLAYGAIN_TRACK_PEAK", format!("{:.6}", track.peak)));
        }
        tags
    });
    Some((tags.collect(), album))
}

/// Measures several files at once. `None` if it was cancelled.
pub fn measure(
    files: &[PathBuf],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize),
) -> Result<Option<Vec<Loudness>>> {
    let next = AtomicUsize::new(0);
    let (sender, results) = channel();
    let mut found = vec![Loudness::default(); files.len()];
    progress(0);
    let mut done = 0;
    let mut problem = None;
    thread::scope(|scope| {
        for _ in 0..4 {
            let (sender, next) = (sender.clone(), &next);
            scope.spawn(move || {
                while let Some((i, file)) = {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    files.get(i).map(|file| (i, file))
                } {
                    if sender.send((i, measure_one(file, cancel))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        for (i, result) in results {
            match result {
                Ok(loudness) => {
                    found[i] = loudness;
                    done += 1;
                    progress(done);
                }
                Err(e) => problem = Some(e),
            }
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    match problem {
        Some(e) => Err(e),
        None if done < files.len() => bail!("a track is missing"),
        None => Ok(Some(found)),
    }
}

fn measure_one(file: &Path, cancel: &AtomicBool) -> Result<Loudness> {
    let mut child = ffmpeg::loudness(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run ffmpeg")?;
    let output = child.stdout.take().context("no output")?;
    let found = parse(output, cancel);
    if cancel.load(Ordering::Relaxed) {
        // Best effort: it may have ended by itself.
        let _ = child.kill();
    }
    let status = child.wait().context("ffmpeg was lost")?;
    ensure!(
        status.success() || cancel.load(Ordering::Relaxed),
        "ffmpeg cannot measure {}",
        file.display()
    );
    Ok(found)
}

fn parse(output: impl Read, cancel: &AtomicBool) -> Loudness {
    let mut found = Loudness::default();
    let mut frames = 0;
    for line in BufReader::new(output).lines().map_while(Result::ok) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Ok(value) = value.trim().parse::<f64>() else {
            continue;
        };
        match key {
            "lavfi.r128.M" => {
                frames += 1;
                // The first three blocks are not full yet.
                if frames > 3 {
                    found.blocks.push(value);
                }
            }
            "lavfi.r128.sample_peak" => found.peak = found.peak.max(value),
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_parts_do_not_count() {
        let track = |blocks: &[f64], peak| Loudness {
            blocks: blocks.to_vec(),
            peak,
        };
        assert!((integrated([-20.0, -20.0, -35.0, -90.0].iter()).unwrap() + 20.0).abs() < 1e-9);
        assert_eq!(integrated([-90.0].iter()), None);

        let loud = track(&[-10.0; 50], 0.9);
        let (tags, album) = tags(&[loud, track(&[-13.0; 50], 0.5), track(&[-120.0], 0.0)]).unwrap();
        // Half of the sound is half as strong: -11.25 LUFS together.
        assert!((album + 6.75).abs() < 0.02, "{album}");
        let find = |i: usize, key| tags[i].iter().find(|(k, _)| *k == key).map(|(_, v)| &**v);
        assert_eq!(find(0, "REPLAYGAIN_TRACK_GAIN"), Some("-8.00 dB"));
        assert_eq!(find(1, "REPLAYGAIN_TRACK_GAIN"), Some("-5.00 dB"));
        assert_eq!(find(1, "REPLAYGAIN_ALBUM_PEAK"), Some("0.900000"));
        assert_eq!(find(2, "REPLAYGAIN_TRACK_GAIN"), None);
    }
}
