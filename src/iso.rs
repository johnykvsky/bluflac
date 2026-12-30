//! Finds files inside an image or drive with an ISO 9660 file system. All DVDs have one.
//! Blu-ray discs do not (they are UDF only), see `disc.rs` for those.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SECTOR: u64 = 2048;

/// A piece of a file on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub file: PathBuf,
    pub offset: u64,
    pub len: u64,
}

impl Part {
    pub fn read(&self) -> Result<Vec<u8>> {
        // Only for small tables. A damaged directory must not fill the memory.
        ensure!(self.len <= 64 << 20, "{} is too big", self.file.display());
        let mut data = Vec::new();
        let mut file = File::open(&self.file)
            .with_context(|| format!("cannot open {}", self.file.display()))?;
        file.seek(SeekFrom::Start(self.offset))?;
        file.take(self.len).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 == self.len,
            "{} is cut short",
            self.file.display()
        );
        Ok(data)
    }
}

/// True for UDF and ISO 9660, so for every kind of disc.
pub fn is_disc_image(path: &Path) -> bool {
    let magic = Part {
        file: path.to_owned(),
        offset: 16 * SECTOR,
        len: 6,
    };
    magic
        .read()
        .is_ok_and(|m| &m[1..] == b"CD001" || &m[1..] == b"BEA01")
}

/// The files in a folder at the top of the image, by upper case name.
/// Empty if there is no such folder.
pub fn files_in(image: &Path, folder: &str) -> Result<Vec<(String, Part)>> {
    let volume = Part {
        file: image.to_owned(),
        offset: 16 * SECTOR,
        len: SECTOR,
    }
    .read()?;
    if &volume[1..6] != b"CD001" {
        return Ok(Vec::new());
    }
    let root = entry_part(image, &volume[156..190]).context("bad root folder")?;
    let folder = directory(image, &root.read()?)
        .into_iter()
        .find(|(name, is_folder, _)| *is_folder && name == folder);
    let Some((_, _, folder)) = folder else {
        return Ok(Vec::new());
    };
    Ok(directory(image, &folder.read()?)
        .into_iter()
        .filter(|(_, is_folder, _)| !is_folder)
        .map(|(name, _, part)| (name, part))
        .collect())
}

/// Position and size are stored twice; the first copy is little-endian.
fn entry_part(image: &Path, entry: &[u8]) -> Option<Part> {
    let number = |at: usize| {
        let bytes = entry.get(at..at + 4)?.try_into().ok()?;
        Some(u64::from(u32::from_le_bytes(bytes)))
    };
    Some(Part {
        file: image.to_owned(),
        offset: number(2)? * SECTOR,
        len: number(10)?,
    })
}

fn directory(image: &Path, data: &[u8]) -> Vec<(String, bool, Part)> {
    let mut found = Vec::new();
    // Entries never cross a sector border, the rest of a sector is zero.
    for mut sector in data.chunks(SECTOR as usize) {
        while let Some((entry, rest)) = sector
            .first()
            .and_then(|len| sector.split_at_checked(usize::from(*len)))
            .filter(|(entry, _)| entry.len() > 33)
        {
            sector = rest;
            let name = entry.get(33..33 + usize::from(entry[32]));
            if let (Some(name), Some(part)) = (name, entry_part(image, entry)) {
                let name = String::from_utf8_lossy(name).to_uppercase();
                let name = name.split(';').next().unwrap_or_default().to_owned();
                found.push((name, entry[25] & 2 != 0, part));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, folder: bool, sector: u32, len: u32) -> Vec<u8> {
        let mut e = vec![0; 33];
        e[2..6].copy_from_slice(&sector.to_le_bytes());
        e[10..14].copy_from_slice(&len.to_le_bytes());
        e[25] = u8::from(folder) * 2;
        e[32] = name.len() as u8;
        e.extend(name.bytes());
        e.resize(e.len() + e.len() % 2, 0);
        e[0] = e.len() as u8;
        e
    }

    #[test]
    fn files_are_found_and_damage_is_no_panic() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut image = vec![0; 20 * 2048];
        let mut put = |at: usize, data: &[u8]| image[at..at + data.len()].copy_from_slice(data);
        put(16 * 2048, b"\x01CD001");
        put(16 * 2048 + 156, &entry("\0", true, 17, 2048));
        put(17 * 2048, &entry("AUDIO_TS", true, 18, 2048));
        put(18 * 2048, &entry("ats_01_0.ifo;1", false, 19, 5));
        put(19 * 2048, b"hello");
        std::fs::write(tmp.path(), &image).unwrap();
        assert!(is_disc_image(tmp.path()));
        let files = files_in(tmp.path(), "AUDIO_TS").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "ATS_01_0.IFO");
        assert_eq!(files[0].1.read().unwrap(), b"hello");
        assert!(files_in(tmp.path(), "VIDEO_TS").unwrap().is_empty());

        std::fs::write(tmp.path(), &image[..18 * 2048]).unwrap();
        assert!(files_in(tmp.path(), "AUDIO_TS").is_err());
        std::fs::write(tmp.path(), b"short").unwrap();
        assert!(!is_disc_image(tmp.path()));
    }
}
