//! Builds small unprotected discs with ffmpeg, rips them and compares every sample.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const RATE: usize = 48_000;

struct Clip {
    data: Vec<u8>,
    in_time: u32,
    out_time: u32,
}

fn run(program: &str, args: &[&str], dir: &Path) -> Vec<u8> {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// White noise as interleaved s24le: any shifted or lost sample shows up.
fn noise(samples: usize, channels: usize, mut seed: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..samples * channels {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        out.extend(&seed.to_le_bytes()[..3]);
    }
    out
}

fn clip(dir: &Path, pcm: &[u8], channels: usize, codec: &[&str]) -> Clip {
    fs::write(dir.join("in.pcm"), pcm).unwrap();
    let layout = if channels == 2 { "stereo" } else { "5.1" };
    let mut args = vec![
        "-v",
        "error",
        "-y",
        "-f",
        "s24le",
        "-ar",
        "48000",
        "-ch_layout",
        layout,
        "-i",
        "in.pcm",
    ];
    args.extend(codec);
    args.extend([
        "-streamid",
        "0:0x1100",
        "-mpegts_m2ts_mode",
        "1",
        "-f",
        "mpegts",
        "out.m2ts",
    ]);
    run("ffmpeg", &args, dir);
    let pts = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "0",
            "-read_intervals",
            "%+#50",
            "-show_entries",
            "frame=pts",
            "-of",
            "csv=p=0",
            "out.m2ts",
        ],
        dir,
    );
    let pts = String::from_utf8(pts).unwrap();
    let pts: u32 = pts
        .lines()
        .next()
        .unwrap()
        .trim_matches(',')
        .parse()
        .unwrap();
    let mut data = fs::read(dir.join("out.m2ts")).unwrap();
    // libbluray reads blocks of 32 packets: fill up the last one with null packets.
    while data.len() % 6144 != 0 {
        let mut packet = [0xff; 192];
        packet[..8].copy_from_slice(&[0, 0, 0, 0, 0x47, 0x1f, 0xff, 0x10]);
        data.extend(packet);
    }
    let samples = pcm.len() / 3 / channels;
    let in_time = pts.div_ceil(2);
    Clip {
        data,
        in_time,
        out_time: in_time + u32::try_from(samples * 45_000 / RATE).unwrap(),
    }
}

fn sized(len_bytes: usize, body: Vec<u8>) -> Vec<u8> {
    let mut out = (body.len() as u64).to_be_bytes()[8 - len_bytes..].to_vec();
    out.extend(body);
    out
}

/// `marks` are (clip index, ticks after the clip start).
fn write_disc(root: &Path, clips: &[Clip], coding: u8, format: u8, marks: &[(u16, u32)]) {
    for sub in ["PLAYLIST", "CLIPINF", "STREAM"] {
        fs::create_dir_all(root.join("BDMV").join(sub)).unwrap();
    }
    let attributes = sized(1, vec![coding, format << 4 | 1, b'e', b'n', b'g']);
    let mut list = vec![0, 0];
    list.extend((clips.len() as u16).to_be_bytes());
    list.extend([0, 0]);
    for (i, clip) in clips.iter().enumerate() {
        let name = format!("{:05}", i + 1);
        fs::write(root.join(format!("BDMV/STREAM/{name}.m2ts")), &clip.data).unwrap();

        let mut item = format!("{name}M2TS").into_bytes();
        item.extend([0, 1, 0]);
        item.extend(clip.in_time.to_be_bytes());
        item.extend(clip.out_time.to_be_bytes());
        item.extend([0; 12]);
        let mut table = vec![0, 0, 0, 1];
        table.extend([0; 10]);
        table.extend([9, 1, 0x11, 0, 0, 0, 0, 0, 0, 0]);
        table.extend(&attributes);
        item.extend(sized(2, table));
        list.extend(sized(2, item));

        let packets = (clip.data.len() / 192) as u32;
        let mut info = vec![0, 0, 1, 1, 0, 0, 0, 0];
        info.extend(6_000_000u32.to_be_bytes());
        info.extend(packets.to_be_bytes());
        info.extend([0; 128]);
        info.extend([0, 0]);
        let mut sequence = vec![0, 1, 0, 0, 0, 0, 1, 0, 0x10, 1, 0, 0, 0, 0];
        sequence.extend(clip.in_time.to_be_bytes());
        sequence.extend(clip.out_time.to_be_bytes());
        let mut program = vec![0, 1, 0, 0, 0, 0, 1, 0, 1, 0, 0x11, 0];
        program.extend(&attributes);
        let sections = [info, sequence, program, vec![], vec![]].map(|s| sized(4, s));
        let mut clpi = b"HDMV0200".to_vec();
        let mut at = 40;
        for section in &sections[..4] {
            at += section.len() as u32;
            clpi.extend(at.to_be_bytes());
        }
        clpi.resize(40, 0);
        clpi.extend(sections.concat());
        fs::write(root.join(format!("BDMV/CLIPINF/{name}.clpi")), clpi).unwrap();
    }
    let mut mark_list = (marks.len() as u16).to_be_bytes().to_vec();
    for (index, ticks) in marks {
        mark_list.extend([0, 1]);
        mark_list.extend(index.to_be_bytes());
        mark_list.extend((clips[usize::from(*index)].in_time + ticks).to_be_bytes());
        mark_list.extend([0xff, 0xff, 0, 0, 0, 0]);
    }
    let list = sized(4, list);
    let mut mpls = b"MPLS0200".to_vec();
    mpls.extend(40u32.to_be_bytes());
    mpls.extend((40 + list.len() as u32).to_be_bytes());
    mpls.resize(40, 0);
    mpls.extend(list);
    mpls.extend(sized(4, mark_list));
    fs::write(root.join("BDMV/PLAYLIST/00001.mpls"), &mpls).unwrap();

    // ffmpeg only opens discs that have a title of 3 minutes or more. This longer
    // one has lossy audio, so bluflac must not choose it.
    let out_time = clips[0].in_time + 45_000 * 300;
    let coding_at = mpls.windows(5).position(|w| w == &attributes[1..]).unwrap();
    mpls[coding_at] = 0x81;
    mpls[68..72].copy_from_slice(&out_time.to_be_bytes());
    fs::write(root.join("BDMV/PLAYLIST/00002.mpls"), mpls).unwrap();

    // libbluray refuses discs without an index. This one lists no titles.
    let mut index = b"INDX0200".to_vec();
    index.extend(78u32.to_be_bytes());
    index.resize(40, 0);
    index.extend(sized(4, vec![0; 34]));
    let mut objects = vec![0; 26];
    objects[0] = 0x40; // "first play" and "top menu" are HDMV objects
    objects[12] = 0x40;
    index.extend(sized(4, objects));
    fs::write(root.join("BDMV/index.bdmv"), index).unwrap();
    let mut movie = b"MOBJ0200".to_vec();
    movie.resize(40, 0);
    movie.extend(sized(4, vec![0; 6]));
    fs::write(root.join("BDMV/MovieObject.bdmv"), movie).unwrap();
}

fn bluflac(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bluflac"))
        .args(args)
        .current_dir(dir)
        // Not the user's own.
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .output()
        .unwrap()
}

fn rip_ok(args: &[&str], dir: &Path) {
    let out = bluflac(args, dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && stderr.is_empty(), "{stderr}");
}

fn tracks(dir: &Path) -> Vec<Vec<u8>> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|f| f.extension().unwrap() == "flac")
        .collect();
    files.sort();
    files
        .iter()
        .map(|f| {
            run(
                "ffmpeg",
                &["-v", "error", "-i", f.to_str().unwrap(), "-f", "s24le", "-"],
                dir,
            )
        })
        .collect()
}

const LPCM: &[&str] = &["-c:a", "pcm_bluray"];

#[test]
fn stereo_lpcm_is_cut_at_the_exact_sample() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 12, 2, 1);
    let clip = clip(dir, &pcm, 2, LPCM);
    // 5.0002 s is not on an audio frame border.
    write_disc(dir, &[clip], 0x80, 3, &[(0, 0), (0, 225_009), (0, 539_990)]);
    fs::write(dir.join("names"), "First\nAC/DC\n").unwrap();
    rip_ok(
        &[
            "rip", ".", "-o", "out", "--names", "names", "--album", "A = B",
        ],
        dir,
    );

    let cut = (225_009 * RATE + 22_500) / 45_000 * 6;
    let got = tracks(&dir.join("out"));
    assert_eq!(got.len(), 2);
    assert!(got[0] == pcm[..cut], "track 1 differs");
    assert!(got[1] == pcm[cut..], "track 2 differs");

    let file = "out/02 - AC-DC.flac";
    let tags = run(
        "ffprobe",
        &["-v", "error", "-show_entries", "format_tags", file],
        dir,
    );
    let tags = String::from_utf8(tags).unwrap();
    assert!(
        tags.contains("=AC/DC") && tags.contains("=A = B") && tags.contains("=2/2"),
        "{tags}"
    );

    let info = fs::read_to_string(dir.join("out/info.txt")).unwrap();
    for line in [
        "Album:      A = B\n",
        "Audio:      LPCM, stereo, 48 kHz, 24-bit, eng\n",
        "Check:      no problems found\n",
        "  2     0:06  AC/DC\n",
    ] {
        assert!(info.contains(line), "{line} is not in\n{info}");
    }

    // A second run must not touch the files.
    let again = bluflac(&["rip", ".", "-o", "out", "--names", "names"], dir);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));
}

#[test]
fn truehd_is_bit_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 6, 2, 2);
    let clip = clip(dir, &pcm, 2, &["-c:a", "truehd", "-strict", "-2"]);
    write_disc(dir, &[clip], 0x83, 3, &[(0, 0), (0, 135_000)]);
    rip_ok(&["rip", "BDMV", "-o", "out"], dir);
    let got = tracks(&dir.join("out"));
    assert_eq!(got.len(), 2);
    let all = got.concat();
    assert!(
        all.len() > pcm.len() - RATE * 6 / 10,
        "too short: {}",
        all.len()
    );
    assert!(pcm.starts_with(&all), "audio differs");
}

#[test]
fn surround_keeps_every_channel_and_its_speaker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 3, 6, 3);
    let clip = clip(dir, &pcm, 6, LPCM);
    write_disc(dir, &[clip], 0x80, 6, &[(0, 0)]);
    // Only stereo is chosen without asking.
    let out = bluflac(&["rip", "."], dir);
    assert!(String::from_utf8_lossy(&out.stderr).contains("--audio"));
    rip_ok(
        &["rip", ".", "--title", "1", "--audio", "1", "--album", "X"],
        dir,
    );
    let folder = dir.join("X (5.1)");
    assert!(tracks(&folder).concat() == pcm, "audio differs");
    let layout = |file: &str| {
        let args = ["-v", "error", "-show_entries", "stream=channel_layout"];
        let args = [&args[..], &["-of", "csv=p=0", file]].concat();
        String::from_utf8(run("ffprobe", &args, dir)).unwrap()
    };
    let disc = layout("BDMV/STREAM/00001.m2ts");
    assert!(disc.contains("5.1"), "{disc}");
    let flac = layout("X (5.1)/01 - Track 01.flac");
    assert_eq!(flac.trim(), disc.lines().next().unwrap().trim());
}

#[test]
fn lossy_audio_is_copied_byte_for_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 6, 2, 8);
    let clip = clip(dir, &pcm, 2, &["-c:a", "ac3"]);
    write_disc(dir, &[clip], 0x81, 3, &[(0, 0), (0, 135_000)]);
    rip_ok(
        &[
            "rip", ".", "--title", "1", "--audio", "1", "--album", "X", "-o", "out",
        ],
        dir,
    );
    let raw = |file: &str| {
        let args = [
            "-v", "error", "-i", file, "-map", "0:a", "-c", "copy", "-f", "ac3", "-",
        ];
        run("ffmpeg", &args, dir)
    };
    let copy = "out/X (AC-3 stereo).mka";
    let info = fs::read_to_string(dir.join("out/X (AC-3 stereo).txt")).unwrap();
    assert!(info.contains("copy of lossy audio"), "{info}");
    assert!(raw(copy) == raw("BDMV/STREAM/00001.m2ts"), "audio differs");
    let args = ["-v", "error", "-show_chapters", "-of", "compact", copy];
    let chapters = String::from_utf8(run("ffprobe", &args, dir)).unwrap();
    assert!(chapters.lines().count() == 2 && chapters.contains("Track 02"));
}

#[test]
fn a_title_made_of_two_clips_loses_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // ffmpeg's encoder pads the last frame (360 samples), so use whole frames.
    let (a, b) = (noise(RATE * 3, 2, 4), noise(RATE * 6, 2, 5));
    let clips = [clip(dir, &a, 2, LPCM), clip(dir, &b, 2, LPCM)];
    write_disc(dir, &clips, 0x80, 3, &[(0, 0), (1, 0)]);
    rip_ok(&["rip", ".", "-o", "out"], dir);
    let got = tracks(&dir.join("out"));
    assert!(
        got.len() == 2 && got[0] == a && got[1] == b,
        "audio differs"
    );
}

#[test]
fn a_hole_in_the_audio_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut clip = clip(dir, &noise(RATE * 9, 2, 6), 2, LPCM);
    // Turn half a second in the middle into null packets.
    let packets = clip.data.len() / 192;
    for packet in clip
        .data
        .chunks_mut(192)
        .skip(packets / 2)
        .take(packets / 18)
    {
        packet[4..8].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    }
    write_disc(dir, &[clip], 0x80, 3, &[(0, 0)]);
    let out = bluflac(&["rip", ".", "-o", "out"], dir);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("of audio is missing"), "{stderr}");
    assert!(!dir.join("out/info.txt").exists());
}

#[test]
fn audio_that_ends_early_is_fine_only_when_it_is_a_moment() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 3, 2, 7);
    for (seconds, fine) in [(1, true), (5, false)] {
        let mut clip = clip(dir, &pcm, 2, LPCM);
        clip.out_time += 45_000 * seconds;
        write_disc(dir, &[clip], 0x80, 3, &[(0, 0)]);
        let folder = format!("out{seconds}");
        let out = bluflac(&["rip", ".", "-o", &folder], dir);
        assert_eq!(out.status.success(), fine);
        assert!(tracks(&dir.join(folder)).concat() == pcm);
    }
}

/// Plays spekinfo: the second track is suspicious, the third one cannot be checked.
const SPEKINFO: &str = r#"#!/bin/sh
[ "$1 $2" = "--scan --json" ] || exit 9
shift 2
echo '{"file":"'"$2"'","report":{"verdict":"Suspicious","reasons":["Cut off."],"notes":["DR8: x"],"measured":{"dr":7.6,"lufs":-12.34,"peak_db":-0.5}}}'
echo '{"file":"'"$1"'","report":{"verdict":"Clean","reasons":["Fine."],"notes":[],"measured":{"dr":12.2,"lufs":-20.0,"peak_db":null,"new":1}}}'
echo "Cannot check $3" >&2
exit 2
"#;

#[test]
fn spekinfo_adds_its_results_to_the_info_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 6, 2, 5);
    let clip = clip(dir, &pcm, 2, LPCM);
    write_disc(dir, &[clip], 0x80, 3, &[(0, 0), (0, 90_000), (0, 180_000)]);
    // Not installed: only the config knows it. The flag is not needed then.
    fs::create_dir(dir.join("config")).unwrap();
    fs::create_dir(dir.join("config/bluflac")).unwrap();
    let program = dir.join("my spekinfo");
    let config = format!("spekinfo_enabled = true\nspekinfo_path = {program:?}\n");
    fs::write(dir.join("config/bluflac/config.toml"), config).unwrap();
    let rip = |script: &str, out: &str| {
        fs::write(&program, script).unwrap();
        run("chmod", &["+x", "my spekinfo"], dir);
        let done = bluflac(&["rip", ".", "-o", out], dir);
        assert!(done.status.success(), "{done:?}");
        let info = fs::read_to_string(dir.join(out).join("info.txt")).unwrap();
        (info, String::from_utf8(done.stdout).unwrap())
    };
    let (info, said) = rip(SPEKINFO, "a");
    for part in [
        "Album dynamic range: DR10\n",
        "  1     12   -20.0        -  Looks lossless\n",
        "  2      8   -12.3     -0.5  Suspicious\n",
        "  3  could not be checked\n",
        "Details:\n  2  Cut off.\n",
    ] {
        assert!(info.contains(part), "{part} is not in\n{info}");
    }
    assert!(
        !info.contains("Fine.") && !info.contains("DR8: x"),
        "{info}"
    );
    let summary = "album DR10. Looks lossless: 1, Suspicious: 1, Not checked: 1.";
    assert!(said.contains(summary), "{said}");

    // The rip counts, whatever happens to the check.
    let (info, _) = rip("#!/bin/sh\necho broken >&2\nexit 2\n", "b");
    assert!(info.contains("could not check the files: broken"), "{info}");
    assert!(tracks(&dir.join("b")).concat() == pcm, "audio differs");
}

/// A DVD-Audio disc with one title. Each packet has its own header, see `pcm-dvda.c` of
/// ffmpeg. `quantization` is 0 for 16, 1 for 20 and 2 for 24 bits.
fn write_dvd_audio(root: &Path, pcm: &[u8], quantization: u8, lengths: &[u32]) {
    let stamp = |t: u64| {
        let part = |shift: u32| (t >> shift) as u8;
        [
            part(29) & 0xE | 0x21,
            part(22),
            part(14) | 1,
            part(7),
            part(0) << 1 | 1,
        ]
    };
    let mut aob = Vec::new();
    // 24-bit stereo: sets of two samples, first the high parts of all, then the low ones.
    for (n, body) in pcm.chunks(12 * 160).enumerate() {
        let mut data = vec![
            0xA0,
            0,
            0,
            9,
            0,
            8,
            0,
            quantization << 4 | 0xF,
            0x1F,
            0,
            1,
            0x80,
            0,
        ];
        for set in body.chunks(12) {
            data.extend(set.chunks(3).flat_map(|s| [s[2], s[1]]));
            data.extend(set.chunks(3).map(|s| s[0]));
        }
        let time = 90_000 + n as u64 * 300;
        let mut sector = vec![0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8];
        sector.extend([0, 0, 1, 0xBD]);
        sector.extend((data.len() as u16 + 8).to_be_bytes());
        sector.extend([0x81, 0x80, 5]);
        sector.extend(stamp(time));
        sector.extend(data);
        let rest = 2048 - sector.len();
        sector.extend([0, 0, 1, 0xBE]);
        sector.extend((rest as u16 - 6).to_be_bytes());
        sector.resize(2048, 0xFF);
        aob.extend(sector);
    }
    let folder = root.join("AUDIO_TS");
    fs::create_dir_all(&folder).unwrap();
    let mut table = b"DVDAUDIO-ATS".to_vec();
    table.resize(0x800, 0);
    let tracks = lengths.len() as u8;
    table.extend([0, 1, 0, 0, 0, 0, 0, 0, 0x81, 0, 0, 0, 0, 0, 0, 16]);
    table.extend([
        0,
        0,
        tracks,
        1,
        0,
        0,
        0,
        9,
        0,
        0,
        0,
        0,
        0,
        16 + tracks * 20,
        0,
        0,
    ]);
    for length in lengths {
        table.extend([0; 10]);
        table.extend(length.to_be_bytes());
        table.extend([0; 6]);
    }
    table.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    table.extend((aob.len() as u32 / 2048 - 1).to_be_bytes());
    fs::write(folder.join("ATS_01_0.IFO"), table).unwrap();
    fs::write(folder.join("ATS_01_1.AOB"), aob).unwrap();
}

/// Needs ffmpeg 9.1.
#[test]
fn uncompressed_dvd_audio_is_bit_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(96_000 * 4, 2, 4);
    write_dvd_audio(dir, &pcm, 2, &[135_000, 225_000]);
    rip_ok(&["rip", ".", "-o", "out"], dir);
    let tracks = tracks(&dir.join("out"));
    assert_eq!(tracks[0].len(), 96_000 * 3 / 2 * 6);
    assert!(tracks.concat() == pcm, "audio differs");

    // ffmpeg cannot decode 20 bits.
    write_dvd_audio(dir, &pcm, 1, &[360_000]);
    let out = bluflac(&["list", "."], dir);
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("20-bit is not supported"), "{said}");
}

#[test]
fn an_mkv_file_is_ripped_like_a_disc() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 8, 6, 9);
    fs::write(dir.join("pcm"), &pcm).unwrap();
    let chapters = ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=3500\ntitle=One\n\
                    [CHAPTER]\nTIMEBASE=1/1000\nSTART=3500\nEND=8000\ntitle=A \\\\ B: C|D\n";
    fs::write(dir.join("chapters"), chapters).unwrap();
    let file = "The: Band - Album_t00.mkv";
    let input = [
        "-f",
        "s24le",
        "-ar",
        "48000",
        "-ch_layout",
        "5.1",
        "-i",
        "pcm",
    ];
    let mut args = vec!["-v", "error"];
    args.extend(input);
    args.extend(["-f", "ffmetadata", "-i", "chapters", "-map_metadata", "1"]);
    args.extend(["-map", "0", "-map", "0", "-map", "0", "-c:a:0", "pcm_s24le"]);
    args.extend(["-c:a:1", "flac", "-c:a:2", "ac3", "-f", "matroska"]);
    let url = format!("file:{file}");
    args.push(&url);
    run("ffmpeg", &args, dir);
    let out = bluflac(&["list", file], dir);
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(said.matches(" 5.1 ").count(), 3, "{said}");
    for audio in ["1", "2"] {
        rip_ok(&["rip", file, "-a", audio, "-t", "1", "-o", audio], dir);
        let folder = dir.join(audio);
        assert!(folder.join("02 - A - B - C-D.flac").exists());
        let tracks = tracks(&folder);
        assert_eq!(tracks[0].len(), RATE * 7 / 2 * 18);
        assert!(tracks.concat() == pcm, "audio differs");
        let info = fs::read_to_string(folder.join("info.txt")).unwrap();
        assert!(info.contains("Album:      Album\n"), "{info}");
        assert!(info.contains("A \\ B: C|D\n"), "{info}");
    }
    rip_ok(&["rip", file, "-a", "3", "-t", "1", "-o", "copy"], dir);
    assert!(dir.join("copy/The - Band - Album (AC-3 5.1).mka").exists());

    let out = bluflac(&["list", "pcm"], dir);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("neither a disc image nor an MKV file"),
        "{said}"
    );
}

#[test]
fn cover_and_replaygain_do_not_change_the_audio() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let disc = dir.join("disc");
    let pcm = noise(RATE * 6, 2, 6);
    let clip = clip(dir, &pcm, 2, LPCM);
    write_disc(&disc, &[clip], 0x80, 3, &[(0, 0), (0, 135_000)]);
    let picture = ["-v", "error", "-f", "lavfi", "-i", "testsrc=s=200x200"];
    let picture = [&picture[..], &["-frames:v", "1", "disc/Front.jpg"]].concat();
    run("ffmpeg", &picture, dir);
    rip_ok(&["rip", "disc", "-o", "out"], dir);
    let out = dir.join("out");
    assert!(tracks(&out).concat() == pcm, "audio differs");
    let front = fs::read(disc.join("Front.jpg")).unwrap();
    assert!(fs::read(out.join("cover.jpg")).unwrap() == front);
    let file = "out/02 - Track 02.flac";
    let args = [
        "-v", "error", "-i", file, "-map", "0:v", "-c", "copy", "-f", "mjpeg", "-",
    ];
    assert!(run("ffmpeg", &args, dir) == front, "cover differs");
    let args = ["-v", "error", "-show_format", "-show_streams", file];
    let facts = String::from_utf8(run("ffprobe", &args, dir)).unwrap();
    for fact in [
        "TAG:title=Track 02",
        "TAG:track=2/2",
        "TAG:REPLAYGAIN_TRACK_GAIN=-",
        "TAG:REPLAYGAIN_ALBUM_GAIN=-",
        "TAG:REPLAYGAIN_ALBUM_PEAK=1.0",
        "DISPOSITION:attached_pic=1",
    ] {
        assert!(facts.contains(fact), "{fact} is not in\n{facts}");
    }
    let info = fs::read_to_string(out.join("info.txt")).unwrap();
    assert!(info.contains("ReplayGain: -"), "{info}");

    fs::write(
        dir.join("config/bluflac/config.toml"),
        "replaygain = false\n",
    )
    .unwrap();
    rip_ok(&["rip", "disc", "-o", "plain", "--cover", "none"], dir);
    assert!(!dir.join("plain/cover.jpg").exists());
    let args = [
        "-v",
        "error",
        "-show_format",
        "-show_streams",
        "plain/01 - Track 01.flac",
    ];
    let facts = String::from_utf8(run("ffprobe", &args, dir)).unwrap();
    assert!(!facts.contains("REPLAYGAIN") && !facts.contains("codec_type=video"));
}

/// Two clips with a picture, and a second audio track.
#[test]
fn a_video_keeps_picture_and_sound() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut all = Vec::new();
    let mut clips = Vec::new();
    for (i, seconds) in [6, 5].into_iter().enumerate() {
        let pcm = noise(RATE * seconds, 2, i as u32 + 20);
        let picture = format!("testsrc=s=320x240:r=25:d={seconds}");
        let codec = ["-f", "lavfi", "-i", &picture, "-map", "0:a", "-map", "1:v"];
        let codec = [&codec[..], &["-c:a", "pcm_bluray", "-c:v", "mpeg2video"]].concat();
        clips.push(clip(dir, &pcm, 2, &codec));
        all.extend(pcm);
    }
    write_disc(dir, &clips, 0x80, 3, &[(0, 0), (1, 0)]);
    rip_ok(
        &["rip", ".", "--video", "--album", "Live", "-o", "out"],
        dir,
    );
    let file = "out/Live.mkv";
    let sound = ["-v", "error", "-i", file, "-map", "0:a", "-f", "s24le", "-"];
    let sound = run("ffmpeg", &sound, dir);
    // The test disc fills up its last packet with silence.
    assert!(sound.starts_with(&all), "audio differs");
    assert!(sound.len() - all.len() < 240 * 6, "too much audio");
    let show = |entries: &str, select: &str| {
        let args = [
            "-v",
            "error",
            "-select_streams",
            select,
            "-show_entries",
            entries,
        ];
        let args = [&args[..], &["-of", "csv=p=0", file]].concat();
        String::from_utf8(run("ffprobe", &args, dir)).unwrap()
    };
    let mut times: Vec<f64> = show("packet=pts_time", "v")
        .lines()
        .filter_map(|l| l.trim_matches(',').parse().ok())
        .collect();
    times.sort_by(f64::total_cmp);
    assert_eq!(times.len(), 11 * 25);
    // There is no hole where the clips meet.
    assert!(
        times.windows(2).all(|t| (t[1] - t[0] - 0.04).abs() < 0.02),
        "{times:?}"
    );
    assert_eq!(show("stream=codec_name", "a").trim(), "flac");
    assert_eq!(
        show("chapter=id", "v")
            .lines()
            .filter(|l| !l.is_empty())
            .count(),
        2
    );
    let info = fs::read_to_string(dir.join("out/Live.txt")).unwrap();
    assert!(info.contains("Video:      MPEG-2, 320×240\n"), "{info}");

    let out = bluflac(&["rip", ".", "-a", "1,2"], dir);
    assert!(!out.status.success());
}

/// Some discs have a stream that starts long before the music. A copy without it must not
/// have late chapters.
#[test]
fn streams_that_are_left_out_do_not_move_chapters() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pcm = noise(RATE * 6, 2, 30);
    let codec = [
        "-f",
        "lavfi",
        "-i",
        "testsrc=s=320x240:r=25:d=7",
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c:a",
        "ac3",
        "-af",
        "asetpts=PTS+1/TB",
        "-c:v",
        "mpeg2video",
    ];
    let clip = clip(dir, &pcm, 2, &codec);
    write_disc(dir, &[clip], 0x81, 3, &[(0, 0), (0, 135_000)]);
    let chapter = |file: &str| -> f64 {
        let args = [
            "-v",
            "error",
            "-show_entries",
            "chapter=start_time",
            "-of",
            "csv=p=0",
            file,
        ];
        let text = String::from_utf8(run("ffprobe", &args, dir)).unwrap();
        text.lines()
            .nth(1)
            .unwrap()
            .trim_matches(',')
            .parse()
            .unwrap()
    };
    let base = ["rip", ".", "-t", "1", "-a", "1", "--album", "Live", "-o"];
    rip_ok(&[&base[..], &["sound"]].concat(), dir);
    rip_ok(&[&base[..], &["video", "--video"]].concat(), dir);
    let sound = chapter("sound/Live (AC-3 stereo).mka");
    assert!((sound - 3.0).abs() < 0.05, "{sound}");
    let video = chapter("video/Live.mkv");
    assert!((video - 4.0).abs() < 0.05, "{video}");
}
