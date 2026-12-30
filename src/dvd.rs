//! Reads the tables of DVD-Video and DVD-Audio discs. All numbers are big-endian.

use crate::iso::{self, Part};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;

const SECTOR: u64 = 2048;

/// One title of a DVD-Audio disc.
#[derive(Debug, PartialEq, Eq)]
pub struct AudioTitle {
    /// Track lengths, 90 kHz.
    pub lengths: Vec<u64>,
    /// First and last sector, counted through all AOB files of the title set.
    sectors: (u64, u64),
}

/// The files of `VIDEO_TS` or `AUDIO_TS`, by upper case name, in a folder or an image.
fn files(disc: &Path, folder: &str) -> Result<Vec<(String, Part)>> {
    if !disc.is_dir() {
        return iso::files_in(disc, folder);
    }
    let same = |e: &fs::DirEntry| e.file_name().eq_ignore_ascii_case(folder);
    let Some(folder) = fs::read_dir(disc)?.flatten().find(same) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for entry in fs::read_dir(folder.path())? {
        let entry = entry?;
        found.push((
            entry.file_name().to_string_lossy().to_uppercase(),
            Part {
                file: entry.path(),
                offset: 0,
                len: fs::metadata(entry.path())?.len(),
            },
        ));
    }
    Ok(found)
}

/// Number of DVD-Video titles, 0 if the disc has none.
pub fn video_titles(disc: &Path) -> Result<u32> {
    let files = files(disc, "VIDEO_TS")?;
    let Some((_, table)) = files.iter().find(|(name, _)| name == "VIDEO_TS.IFO") else {
        return Ok(0);
    };
    count_video_titles(&table.read()?).context("VIDEO_TS.IFO is damaged")
}

fn count_video_titles(data: &[u8]) -> Result<u32> {
    ensure!(data.starts_with(b"DVDVIDEO-VMG"), "wrong start");
    let table = u32_at(data, 0xC4)? as usize * SECTOR as usize;
    let count = u32::from(u16_at(data, table)?);
    ensure!(count <= 99, "too many titles");
    Ok(count)
}

pub struct AudioDisc {
    /// Title set, title within it, where its audio is, and the title.
    pub titles: Vec<(u32, u32, Vec<Part>, AudioTitle)>,
    pub is_protected: bool,
}

pub fn audio_disc(disc: &Path) -> Result<AudioDisc> {
    let mut files = files(disc, "AUDIO_TS")?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut titles = Vec::new();
    for set in 1..=9 {
        // Sets without AOB files point to DVD-Video titles, which are found anyway.
        let aobs: Vec<Part> = (1..=9)
            .filter_map(|n| find(&files, &format!("ATS_{set:02}_{n}.AOB")))
            .collect();
        let table = find(&files, &format!("ATS_{set:02}_0.IFO"));
        let (Some(table), false) = (table, aobs.is_empty()) else {
            continue;
        };
        let parsed = parse_audio_titles(&table.read()?)
            .with_context(|| format!("ATS_{set:02}_0.IFO is damaged"))?;
        for (number, title) in (1..).zip(parsed) {
            let (first, last) = title.sectors;
            let range = (first * SECTOR, (last + 1) * SECTOR);
            titles.push((set, number, cut(&aobs, range), title));
        }
    }
    Ok(AudioDisc {
        titles,
        is_protected: find(&files, "DVDAUDIO.MKB").is_some(),
    })
}

fn find(files: &[(String, Part)], name: &str) -> Option<Part> {
    let found = files.iter().find(|(n, _)| n == name);
    found.map(|(_, part)| part.clone())
}

/// The bytes from `range.0` to `range.1` of all parts put together.
fn cut(parts: &[Part], range: (u64, u64)) -> Vec<Part> {
    let mut before = 0;
    let mut out = Vec::new();
    for part in parts {
        let start = range.0.clamp(before, before + part.len) - before;
        let end = range.1.clamp(before, before + part.len) - before;
        if start < end {
            out.push(Part {
                file: part.file.clone(),
                offset: part.offset + start,
                len: end - start,
            });
        }
        before += part.len;
    }
    out
}

/// There is no public description of this table. The meaning of the fields was
/// checked with real discs: lengths and sectors match the audio.
fn parse_audio_titles(data: &[u8]) -> Result<Vec<AudioTitle>> {
    const TABLE: usize = 0x800;
    ensure!(data.starts_with(b"DVDAUDIO-ATS"), "wrong start");
    let mut titles = Vec::new();
    for i in 0..usize::from(u16_at(data, TABLE)?) {
        let title = TABLE + u32_at(data, TABLE + 8 + i * 8 + 4)? as usize;
        let counts = u16_at(data, title + 2)?.to_be_bytes();
        let (tracks, indexes) = (usize::from(counts[0]), usize::from(counts[1]));
        ensure!(tracks > 0 && indexes > 0, "title {} is empty", i + 1);
        let sectors = title + usize::from(u16_at(data, title + 12)?);
        let lengths = (0..tracks)
            .map(|t| Ok(u64::from(u32_at(data, title + 16 + t * 20 + 10)?)))
            .collect::<Result<Vec<_>>>()?;
        let first = u64::from(u32_at(data, sectors + 4)?);
        let last = u64::from(u32_at(data, sectors + (indexes - 1) * 12 + 8)?);
        ensure!(first <= last, "title {} has no audio", i + 1);
        titles.push(AudioTitle {
            lengths,
            sectors: (first, last),
        });
    }
    Ok(titles)
}

fn u16_at(data: &[u8], at: usize) -> Result<u16> {
    let bytes = data.get(at..at + 2).context("the table is cut short")?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from(u16_at(data, at)?) << 16 | u32::from(u16_at(data, at + 2)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_titles_are_read() {
        let mut data = b"DVDAUDIO-ATS".to_vec();
        data.resize(0x800, 0);
        data.extend([0, 1, 0, 0, 0, 0, 0, 0, 0x81, 0, 0, 0, 0, 0, 0, 16]);
        data.extend([0, 0, 2, 2, 0, 0, 0, 9, 0, 0, 0, 0, 0, 56, 0, 0]);
        for length in [500u32, 400] {
            data.extend([0; 10]);
            data.extend(length.to_be_bytes());
            data.extend([0; 6]);
        }
        for (first, last) in [(3u32, 5u32), (6, 9)] {
            data.extend([1, 0, 0, 0]);
            data.extend(first.to_be_bytes());
            data.extend(last.to_be_bytes());
        }
        let titles = parse_audio_titles(&data).unwrap();
        assert_eq!(
            titles,
            [AudioTitle {
                lengths: vec![500, 400],
                sectors: (3, 9)
            }]
        );
        for len in 0..data.len() {
            assert!(parse_audio_titles(&data[..len]).is_err());
        }
    }

    #[test]
    fn ranges_cross_files() {
        let part = |name: &str, offset, len| Part {
            file: name.into(),
            offset,
            len,
        };
        let parts = [part("a", 100, 10), part("b", 0, 10), part("c", 0, 10)];
        assert_eq!(cut(&parts, (8, 12)), [part("a", 108, 2), part("b", 0, 2)]);
        assert_eq!(cut(&parts, (10, 20)), [part("b", 0, 10)]);
        assert_eq!(cut(&parts, (40, 50)), []);
    }

    #[test]
    fn damaged_video_tables_are_errors() {
        assert!(count_video_titles(b"").is_err());
        let mut data = b"DVDVIDEO-VMG".to_vec();
        data.resize(0x802, 0);
        data[0xC7] = 1;
        data[0x801] = 6;
        assert_eq!(count_video_titles(&data).unwrap(), 6);
        assert!(count_video_titles(&data[..0x801]).is_err());
    }
}
