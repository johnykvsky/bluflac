//! Reads Blu-ray playlists (`BDMV/PLAYLIST/*.mpls`). They are never encrypted.
//! All numbers are big-endian, all times are 45 kHz ticks.

use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub items: Vec<PlayItem>,
    /// Audio streams of the first item. Later items use the same set on normal discs.
    pub audio: Vec<AudioStream>,
    /// Stream id and language of the subtitles.
    pub subtitles: Vec<(u16, String)>,
    /// Chapter starts, counted from the start of the playlist.
    pub chapters: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayItem {
    pub clip: String,
    pub in_time: u32,
    pub out_time: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    pub pid: u16,
    pub coding: u8,
    /// 1 mono, 3 stereo, 6 multichannel, 12 stereo + multichannel.
    pub format: u8,
    pub rate: u8,
    pub lang: String,
}

impl Playlist {
    pub fn duration(&self) -> u64 {
        self.items.iter().map(PlayItem::duration).sum()
    }

    /// Copy protection and menus use playlists that play the same clip again and again.
    pub fn repeats_clips(&self) -> bool {
        self.items
            .iter()
            .enumerate()
            .any(|(i, a)| self.items[..i].contains(a))
    }
}

impl PlayItem {
    fn duration(&self) -> u64 {
        u64::from(self.out_time.saturating_sub(self.in_time))
    }
}

impl AudioStream {
    pub fn codec(&self) -> &'static str {
        match self.coding {
            0x80 => "LPCM",
            0x81 => "AC-3",
            0x82 => "DTS",
            0x83 => "TrueHD",
            0x84 | 0xA1 => "E-AC-3",
            0x85 => "DTS-HD HR",
            0x86 => "DTS-HD MA",
            0xA2 => "DTS Express",
            _ => "unknown",
        }
    }

    /// The name ffprobe uses.
    pub fn decoder(&self) -> &'static str {
        match self.coding {
            0x80 => "pcm_bluray",
            0x81 => "ac3",
            0x82 | 0x85 | 0x86 | 0xA2 => "dts",
            0x83 => "truehd",
            0x84 | 0xA1 => "eac3",
            _ => "unknown",
        }
    }

    pub fn channels(&self) -> &'static str {
        match self.format {
            1 => "mono",
            3 => "stereo",
            6 => "surround",
            12 => "stereo+surround",
            _ => "?",
        }
    }

    pub fn max_khz(&self) -> u32 {
        match self.rate {
            1 => 48,
            4 | 14 => 96,
            5 | 12 => 192,
            _ => 0,
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).context("file is cut short")?;
        self.0 = tail;
        Ok(head)
    }
    fn uint(&mut self, n: usize) -> Result<u32> {
        Ok(self
            .take(n)?
            .iter()
            .fold(0, |v, b| (v << 8) | u32::from(*b)))
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        self.uint(4)
    }
    /// A block that starts with its own length in `n` bytes.
    fn block(&mut self, n: usize) -> Result<Reader<'a>> {
        let len = self.uint(n)? as usize;
        Ok(Reader(self.take(len)?))
    }
}

pub fn parse(data: &[u8]) -> Result<Playlist> {
    let mut head = Reader(data);
    ensure!(head.take(4)? == b"MPLS", "not a playlist file");
    head.take(4)?;
    let section = |start: u32| data.get(start as usize..).context("bad section address");
    let mut list = Reader(section(head.u32()?)?).block(4)?;
    let mut marks = Reader(section(head.u32()?)?).block(4)?;

    list.take(2)?;
    let item_count = list.u16()?;
    list.take(2)?;
    let mut items = Vec::new();
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    for i in 0..item_count {
        let (item, streams, texts) =
            parse_item(list.block(2)?).with_context(|| format!("item {i}"))?;
        if i == 0 {
            audio = streams;
            subtitles = texts;
        }
        items.push(item);
    }

    let mut chapters = Vec::new();
    for _ in 0..marks.u16()? {
        let mut mark = Reader(marks.take(14)?);
        mark.take(1)?;
        let kind = mark.u8()?;
        let index = usize::from(mark.u16()?);
        let time = mark.u32()?;
        // Kind 1 is a chapter, kind 2 is a link point that players do not show.
        if let (1, Some(item)) = (kind, items.get(index)) {
            let before: u64 = items[..index].iter().map(PlayItem::duration).sum();
            chapters.push(before + u64::from(time.saturating_sub(item.in_time)));
        }
    }
    chapters.sort_unstable();
    chapters.dedup();
    Ok(Playlist {
        items,
        audio,
        subtitles,
        chapters,
    })
}

type Item = (PlayItem, Vec<AudioStream>, Vec<(u16, String)>);

fn parse_item(mut r: Reader) -> Result<Item> {
    let clip = String::from_utf8_lossy(r.take(5)?).into_owned();
    r.take(4)?;
    let multi_angle = r.u16()? & 0x10 != 0;
    r.take(1)?;
    let item = PlayItem {
        clip,
        in_time: r.u32()?,
        out_time: r.u32()?,
    };
    r.take(12)?; // forbidden user actions, still mode
    if multi_angle {
        let angles = usize::from(r.u8()?);
        r.take(1 + 10 * angles.saturating_sub(1))?;
    }

    let mut table = r.block(2)?;
    table.take(2)?;
    let video_count = table.u8()?;
    let audio_count = table.u8()?;
    let subtitle_count = table.u8()?;
    table.take(9)?; // counts of other stream kinds
    for _ in 0..video_count {
        table.block(1)?;
        table.block(1)?;
    }
    let lang = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_owned()
    };
    let mut audio = Vec::new();
    for _ in 0..audio_count {
        let mut entry = table.block(1)?;
        let mut attributes = table.block(1)?;
        // Other kinds live in a separate file that plays along; ffmpeg cannot see them.
        if entry.u8()? != 1 {
            continue;
        }
        let pid = entry.u16()?;
        let coding = attributes.u8()?;
        let packed = attributes.u8()?;
        audio.push(AudioStream {
            pid,
            coding,
            format: packed >> 4,
            rate: packed & 15,
            lang: lang(attributes.take(3)?),
        });
    }
    let mut subtitles = Vec::new();
    for _ in 0..subtitle_count {
        let mut entry = table.block(1)?;
        let mut attributes = table.block(1)?;
        // 0x90 are pictures, the usual kind.
        if entry.u8()? == 1 && attributes.u8()? == 0x90 {
            subtitles.push((entry.u16()?, lang(attributes.take(3)?)));
        }
    }
    Ok((item, audio, subtitles))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_files_are_errors_not_panics() {
        assert!(parse(b"").is_err());
        assert!(parse(b"MPLS0200\xff\xff\xff\xff\0\0\0\0").is_err());
        let mut data = b"MPLS0200\0\0\0\x14\0\0\0\x14".to_vec();
        data.extend([0; 4]);
        data.extend([0, 0, 0, 9, 0, 0, 0, 1, 0, 0]);
        assert!(parse(&data).is_err());
    }

    #[test]
    fn repeated_clips_are_noticed() {
        let item = |clip: &str| PlayItem {
            clip: clip.into(),
            in_time: 0,
            out_time: 45_000,
        };
        let mut list = Playlist {
            items: vec![item("00001"), item("00002")],
            audio: vec![],
            subtitles: vec![],
            chapters: vec![],
        };
        assert!(!list.repeats_clips());
        assert_eq!(list.duration(), 90_000);
        list.items.push(item("00001"));
        assert!(list.repeats_clips());
    }
}
