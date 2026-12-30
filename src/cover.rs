//! Finds and prepares the picture of an album.

use anyhow::{Context, Result, ensure};
use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Width and height of the small picture for the window.
pub const THUMB: usize = 160;

#[derive(Clone)]
pub struct Cover {
    /// JPEG or PNG.
    pub data: Vec<u8>,
    pub is_png: bool,
    /// RGBA, `THUMB` by `THUMB`.
    pub thumb: Vec<u8>,
}

impl Cover {
    /// Every track carries the picture, so big scans are made smaller. Others stay as they are.
    pub fn new(data: Vec<u8>) -> Result<Self> {
        const ENOUGH: usize = 1_000_000;
        let source = tempfile::NamedTempFile::new().context("cannot write the picture")?;
        fs::write(source.path(), &data).context("cannot write the picture")?;
        let box_of = |size: &str| format!("scale={size}:force_original_aspect_ratio=decrease");
        let thumb = convert(
            source.path(),
            &format!(
                "format=rgba,{},pad={THUMB}:{THUMB}:-1:-1:color=black@0",
                box_of(&format!("{THUMB}:{THUMB}"))
            ),
            &["-f", "rawvideo", "-pix_fmt", "rgba"],
        )?;
        ensure!(
            thumb.len() == THUMB * THUMB * 4,
            "this picture cannot be read"
        );
        let is_png = data.starts_with(b"\x89PNG");
        if data.len() <= ENOUGH && (is_png || data.starts_with(&[0xFF, 0xD8])) {
            return Ok(Self {
                data,
                is_png,
                thumb,
            });
        }
        let filter = box_of("'min(1400,iw)':'min(1400,ih)'") + ",format=yuvj420p";
        Ok(Self {
            data: convert(source.path(), &filter, &["-q:v", "2", "-f", "mjpeg"])?,
            is_png: false,
            thumb,
        })
    }

    pub fn read(path: &Path) -> Result<Self> {
        let read = || Self::new(fs::read(path)?);
        read().with_context(|| format!("cannot use {}", path.display()))
    }

    pub fn file_name(&self) -> &'static str {
        if self.is_png {
            "cover.png"
        } else {
            "cover.jpg"
        }
    }

    pub fn mime(&self) -> &'static str {
        if self.is_png {
            "image/png"
        } else {
            "image/jpeg"
        }
    }
}

fn convert(source: &Path, filter: &str, output: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(source)
        .args(["-vf", filter, "-frames:v", "1"])
        .args(output)
        .arg("pipe:1")
        .stdin(Stdio::null())
        .output()
        .context("cannot run ffmpeg")?;
    ensure!(
        out.status.success() && !out.stdout.is_empty(),
        "this picture cannot be read"
    );
    Ok(out.stdout)
}

pub fn is_picture(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    ["jpg", "jpeg", "png", "webp"]
        .iter()
        .any(|known| extension == *known)
}

/// How well the name fits a front cover. Less is better, `None` is no cover.
fn rank(path: &Path, disc: &Path) -> Option<u32> {
    if !is_picture(path) {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy().to_lowercase();
    if ["cover", "front", "folder"].contains(&stem.as_str()) || path.file_stem() == disc.file_stem()
    {
        return Some(0);
    }
    let words: Vec<&str> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    let other = [
        "back", "rear", "inside", "inner", "inlay", "booklet", "disc", "cd", "dvd",
    ];
    if has(&other) {
        None
    } else if has(&["front"]) {
        Some(1)
    } else {
        has(&["cover"]).then_some(2)
    }
}

/// A picture file of the front cover that belongs to the disc. `opened` is what the user
/// chose: the disc, or a folder around it.
pub fn find(opened: &Path, disc: &Path) -> Option<PathBuf> {
    let mut found = Vec::new();
    if opened.is_dir() {
        let root = if disc.starts_with(opened) {
            opened
        } else {
            disc
        };
        search(root, disc, 3, &|_| true, &mut found);
    } else {
        let folder = disc.parent()?;
        let is_other_disc = |path: &Path| {
            let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
            path != disc && ["iso", "img", "mkv", "mka"].iter().any(|e| extension == *e)
        };
        let shared = entries(folder).iter().any(|path| is_other_disc(path));
        if shared {
            // "Album.jpg" next to "Album.iso". Another name could belong to another disc.
            let files = entries(folder);
            let same = |p: &PathBuf| is_picture(p) && p.file_stem() == disc.file_stem();
            return files.into_iter().find(same);
        }
        let is_artwork = |name: &str| {
            ["scan", "cover", "art", "front"]
                .iter()
                .any(|word| name.contains(word))
        };
        search(folder, disc, 1, &is_artwork, &mut found);
    }
    found.sort();
    found.into_iter().next().map(|(_, _, path)| path)
}

fn search(
    folder: &Path,
    disc: &Path,
    depth: u32,
    enter: &dyn Fn(&str) -> bool,
    found: &mut Vec<(u32, Reverse<u32>, PathBuf)>,
) {
    for path in entries(folder) {
        if let Some(rank) = rank(&path, disc) {
            found.push((rank, Reverse(depth), path));
        } else if depth > 0 && path.is_dir() && !path.is_symlink() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = name.to_lowercase();
            // The disc's own folders can hold thousands of small pictures.
            let is_disc = ["bdmv", "video_ts", "audio_ts", "certificate"].contains(&name.as_str());
            if !is_disc && enter(&name) {
                search(&path, disc, depth - 1, enter, found);
            }
        }
    }
}

/// Nothing if the folder cannot be read: a missing cover is no error.
fn entries(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries.map(|entry| entry.path()).collect()
}

/// The menu picture of a Blu-ray, the biggest one. It is wide and small, but better than
/// nothing.
pub fn on_bluray(root: &Path) -> Option<Vec<u8>> {
    let pictures = entries(&root.join("BDMV/META/DL"));
    let pictures = pictures.iter().filter(|path| is_picture(path));
    let size = |path: &&PathBuf| fs::metadata(path).map_or(0, |m| m.len());
    fs::read(pictures.max_by_key(size)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    #[test]
    fn the_front_cover_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let disc = root.join("Album/Disc/A.iso");
        for name in ["Disc/A.iso", "Scans/Rear Cover.jpg", "Scans/Disc.png"] {
            touch(&root.join("Album").join(name));
        }
        let album = root.join("Album");
        assert_eq!(find(&album, &disc), None);
        let front = root.join("Album/Scans/Front Cover.JPG");
        touch(&front);
        assert_eq!(find(&album, &disc), Some(front));
        let folder = root.join("Album/folder.jpg");
        touch(&folder);
        assert_eq!(find(&album, &disc), Some(folder));
        assert_eq!(find(&disc, &disc), None);
    }

    #[test]
    fn covers_of_other_discs_are_not_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let disc = root.join("A.iso");
        touch(&disc);
        touch(&root.join("photos/cover.jpg"));
        touch(&root.join("Artwork/front.png"));
        assert_eq!(find(&disc, &disc), Some(root.join("Artwork/front.png")));
        touch(&root.join("B.iso"));
        touch(&root.join("cover.jpg"));
        assert_eq!(find(&disc, &disc), None);
        touch(&root.join("A.jpg"));
        assert_eq!(find(&disc, &disc), Some(root.join("A.jpg")));
    }

    #[test]
    fn pictures_are_prepared() {
        assert!(Cover::new(b"no picture".to_vec()).is_err());
        let make = |size: &str, format: &str| {
            let out = Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("nullsrc=s={size},geq=random(1)*255:128:128"))
                .args([
                    "-frames:v",
                    "1",
                    "-c:v",
                    format,
                    "-q:v",
                    "1",
                    "-f",
                    "image2pipe",
                    "-",
                ])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            out.stdout
        };
        let small = make("300x200", "png");
        let cover = Cover::new(small.clone()).unwrap();
        assert!(cover.data == small && cover.is_png);
        // The space above a wide picture is transparent, the middle is not.
        assert_eq!(cover.thumb[3], 0);
        assert_eq!(cover.thumb[(THUMB * THUMB / 2 + THUMB / 2) * 4 + 3], 255);

        let big = make("3000x3000", "mjpeg");
        assert!(big.len() > 1_000_000);
        let cover = Cover::new(big.clone()).unwrap();
        assert!(cover.data.len() < big.len() && !cover.is_png);
    }
}
