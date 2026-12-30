# bluflac

Saves the audio of Blu-ray, DVD and DVD-Audio discs without losing anything: lossless audio
becomes FLAC, Dolby Atmos and lossy audio are copied untouched. Concerts can keep their picture.

[![CI](https://github.com/johnykvsky/bluflac/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/johnykvsky/bluflac/actions/workflows/ci.yml)
![Version](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fjohnykvsky%2Fbluflac%2Fmain%2FCargo.toml&query=%24.package.version&prefix=v&label=version&color=brightgreen)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange)
![Platform: Linux](https://img.shields.io/badge/platform-Linux-lightgrey)
![GUI: egui](https://img.shields.io/badge/GUI-egui-blue)

![The window with an open disc](screenshot.png)

[Features](#features) · [Install](#install) · [Usage](#usage) ·
[Concerts as video](#save-a-concert-as-video) · [Supported formats](#supported-formats) ·
[Check with spekinfo](#check-with-spekinfo) · [Config](#config) · [Limits](#limits) ·
[Development](#development)

## Features

- Opens disc images (`.iso`), disc folders and MKV files. Nothing needs to be mounted.
- Shows every title and audio track: codec, channels, sample rate, bit depth, language.
- Writes one tagged FLAC file per track, without gaps. No sample is changed, lost or repeated.
- Copies what FLAC cannot hold, or would only make bigger, as it is, with chapters.
- Saves a concert with its picture as one MKV file, with the audio tracks you choose.
- Checks each rip for missing audio.
- Writes a text file with the details of each rip.
- Puts the front cover into the files, and ReplayGain tags for an even loudness.
- Can let [spekinfo](https://github.com/johnykvsky/spekinfo) measure the dynamics of the FLAC
  files and look for fake lossless music.
- Works in a window or in a terminal.

What works with which disc, and what does not: [Supported formats](#supported-formats).

## Install

bluflac needs these programs to run:

- `ffmpeg` and `ffprobe`, version 7.1 or newer, built with libbluray, libdvdnav and libdvdread.
  LPCM on DVD-Audio needs version 9.1. Tested with 9.1.
- `7z` (7-Zip) for Blu-ray images

Optional: [spekinfo](https://github.com/johnykvsky/spekinfo) checks the finished FLAC files, see
[Check with spekinfo](#check-with-spekinfo).

On Arch, Manjaro and CachyOS: `sudo pacman -S ffmpeg 7zip`. Other systems may have an older ffmpeg.
Yours can open the discs if both commands print a line:

```sh
ffmpeg -hide_banner -demuxers | grep dvdvideo    # DVDs
ffmpeg -hide_banner -protocols | grep bluray     # Blu-rays
```

### Download

[Releases](https://github.com/johnykvsky/bluflac/releases) have a build for x86-64, made on
Ubuntu 24.04: it needs glibc 2.39 or newer, and OpenGL. To install it for the current user,
with `~/.local/bin` in your `PATH`:

```sh
tar -xzf bluflac-*-linux-x86_64.tar.gz -C ~/.local --strip-components=1
update-desktop-database ~/.local/share/applications
```

### Build it yourself

Needs [Rust](https://rustup.rs) 1.95 or newer.

```sh
git clone https://github.com/johnykvsky/bluflac.git
cd bluflac
make build
make install      # to ~/.local, with a menu entry and icon
```

For all users: `make build && sudo make install PREFIX=/usr/local`. `make uninstall` removes it again;
the config stays.

## Usage

### In the window

1. Open an image, an MKV file or a folder, or drop it on the window. A folder that contains one disc
   somewhere inside works too.
2. Click a title at the top, then an audio track at the left. The best lossless stereo track
   is already selected.
3. Check artist, album and track names: click a name to change it. To name all tracks at
   once, paste a list into the first track.
4. Press "Rip to FLAC…", or "Copy audio…" for Atmos and lossy audio, and choose where to put
   the album.

The files go into a new folder there, named `Artist - Album`, as `01 - Track name.flac` and so
on. Surround FLAC files get their own one, for example `Artist - Album (5.1)`. Characters that
some systems do not allow in file names, such as `:` or `?`, are replaced or left out there. The
tags keep them.

Each finished rip gets a text file about it, see [The info file](#the-info-file).

The dialog starts in your music folder, or in the place you chose last since the app was
started. The status bar shows the place. Existing files are never overwritten. "Stop" keeps the
finished tracks, "Show files" opens the folder.

### In a terminal


```sh
bluflac list disc.iso                          # titles and audio tracks
bluflac rip disc.iso                           # the best stereo track, to "./Artist - Album"
bluflac rip disc.iso --title 2 --audio 1       # numbers from `bluflac list`
bluflac rip disc.iso --artist "Artist" --album "Album" --date 2013 --names tracks.txt
bluflac gui disc.iso                           # open the window with this disc
```

| Option of `rip` | Meaning |
|---|---|
| `-t`, `--title N` | title number |
| `-a`, `--audio N` | audio track of that title. With `--video` it can be several: `1,3` |
| `--video` | [save the picture too](#save-a-concert-as-video), in one `.mkv` file |
| `-o`, `--output FOLDER` | where the files go |
| `--artist`, `--album`, `--date` | tags; artist and album come from the disc if it names them |
| `--names FILE` | text file with one track name per line |
| `--cover FILE` | picture for the album, or `none` |
| `--check` | let spekinfo check the FLAC files, also if the config does not say so |

`bluflac list --all` also shows titles shorter than a minute.

## Save a concert as video

**Save video…** is there for titles with a picture. Choose the audio tracks (the best stereo is ticked)
and a folder. In a terminal:

```sh
bluflac rip disc.iso --title 1 --video               # with the best stereo
bluflac rip disc.iso --title 1 --video --audio 1,3   # numbers from `bluflac list`
```

You get one file, `Artist - Album.mkv`, and a text file with the details. In it are:

- the picture, exactly as on the disc
- the chosen audio, exactly as on the disc. Only LPCM becomes FLAC, without any loss, because MKV files
  cannot hold the LPCM of discs
- all subtitles
- chapters with your track names, and the cover

Good to know:

- The picture needs a lot of space: a concert on Blu-ray can have 30 GB or more, a DVD up to 8 GB.
- Many music discs show only a still picture or a menu. The button works there too, but is of little use.
- The best lossless stereo track is the one that players choose first.
- Stereo from Atmos cannot be chosen: it is a part of the Atmos track, not a track of its own.
- Menus and other camera angles are not saved.
- Subtitles of DVDs are not tested yet.

## Supported formats

### Discs

| Disc | Image (`.iso`) | Folder |
|---|---|---|
| Blu-ray, also audio only ("Pure Audio") | yes | yes, with `BDMV` |
| DVD-Video | yes | yes, with `VIDEO_TS` |
| DVD-Audio | yes | yes, with `AUDIO_TS` |

MKV and MKA files (`.mkv`, `.mka`) work like a disc with one title. This helps with discs that
bluflac cannot open itself: programs such as [MakeMKV](https://www.makemkv.com) can save them as MKV
files first. Chapters become tracks, and their names become track names. A file without chapters
becomes one track.

### Audio

| Audio on the disc | Found on | Result |
|---|---|---|
| LPCM | Blu-ray, DVD-Video | FLAC |
| Dolby TrueHD | Blu-ray | FLAC |
| DTS-HD Master Audio | Blu-ray | FLAC |
| MLP | DVD-Audio | FLAC |
| LPCM on DVD-Audio, 16 and 24 bits | DVD-Audio | FLAC, needs ffmpeg 9.1 or newer |
| FLAC, ALAC, WavPack, TTA | MKV files | FLAC |
| Dolby Atmos (in TrueHD or E-AC-3) | Blu-ray | untouched copy |
| Stereo version inside TrueHD Atmos | Blu-ray | FLAC, see [Stereo from Atmos](#stereo-from-atmos) |
| DTS:X | Blu-ray | untouched copy |
| Dolby Digital (AC-3), Dolby Digital Plus (E-AC-3) | Blu-ray, DVD-Video | untouched copy, lossy |
| DTS, DTS 96/24, DTS-HD High Resolution | Blu-ray, DVD-Video | untouched copy, lossy |
| MPEG audio (MP2) | DVD-Video | untouched copy, lossy |

**FLAC** means one file per track, with the same samples, sample rate and bit depth as on the
disc: mono, stereo and surround up to 7.1, up to 24 bits and 192 kHz. Nothing is ever mixed
down by bluflac.

**Untouched copy** means the original stream, bit for bit, in one `.mka` file with chapters for
the whole title. Many players and receivers can play it. There are two reasons not to use FLAC:

- Atmos and DTS:X place sounds in the room. FLAC would keep the channels and lose that.
- Lossy audio has already lost something on the disc. FLAC would make it bigger, not better.

### Stereo from Atmos

A TrueHD Atmos track has a ready-made stereo version inside, for equipment with two speakers. It is
listed as "From Atmos" and becomes FLAC, in a folder of its own: `Artist - Album (Atmos stereo)`.
bluflac does not mix anything, it saves exactly what the decoder returns for two speakers.

- It has the whole song: all channels but the subwoofer (LFE), folded into left and right.
- It is not the whole Atmos mix: nothing comes from behind or above any more. Only the untouched copy
  keeps that.
- Nobody balanced it by ear. If the disc has a separate stereo track, that one is usually better, and
  it is the one that is selected at first.

### Not supported

| What | Why |
|---|---|
| LPCM on DVD-Audio with 20 bits, or with different sample rates for front and rear | ffmpeg cannot decode it. If the disc also has a `VIDEO_TS` part, that can be ripped instead. |
| Copy-protected DVD-Audio | bluflac cannot decrypt it |
| Blu-rays without any title of 3 minutes or more | ffmpeg does not open them |
| HD DVD | not directly, but an MKV file made from it should work |
| SACD, audio CD | other kinds of discs, bluflac is not made for them |
| The AC-3 version inside a TrueHD track | a lossy copy of the same music for old players, so it is not listed |
| Cutting Atmos, DTS:X and lossy audio into tracks | these streams cannot be cut exactly at track borders, so each title stays one file |

### Not tested yet

These should work, but no real disc has been tried:

- DTS:X, Dolby Digital Plus (E-AC-3) and MPEG audio
- LPCM on DVD-Audio: tested only with artificial stereo discs
- MKV files made by MakeMKV: tested only with files that ffmpeg made from real discs
- 7.1 surround without Atmos
- Real drives
- Protected Blu-rays and DVDs. bluflac does not decrypt anything itself: ffmpeg uses libdvdcss for
  DVDs, and libaacs with a key for Blu-rays, if they are installed.

## Cover

The cover is at the left of the artist. bluflac looks for it in this order:

1. A front cover next to the disc, such as `cover.jpg`, `front.jpg`, `folder.jpg` or
   `Scans/Front Cover.jpg`. For an image, only its own folder and folders like `Scans` or `Covers` in
   it are searched. If several discs share a folder, only a picture with the name of the image counts.
2. The picture on a Blu-ray. It is made for menus: wide, small, and often not the real cover.

Click it to choose another picture or to remove it, or drop a picture on the window. In a terminal, use
`--cover FILE` or `--cover none`. The cover goes into each FLAC, `.mka` and `.mkv` file, and next to them as
`cover.jpg` or `cover.png`. Pictures over 1 MB are made smaller, to 1400 pixels at most.

## ReplayGain

Some albums are much louder than others. ReplayGain tags tell a player how much louder or quieter it
should play a track or a whole album. **They do not change the sound:** the FLAC files stay lossless, and
players that do not know the tags ignore them.

bluflac writes ReplayGain 2.0 tags (-18 LUFS, sample peak) into FLAC files. Copied audio (`.mka`) and
video get none. To turn it off, set `replaygain = false` in the [config](#config).

## The info file

Each finished rip gets a text file: `info.txt` next to the FLAC files, or the name of the copy with
`.txt` next to an `.mka` or `.mkv`. This is an example with a made-up album, and with the optional check by
spekinfo at the end. "…" stands for lines that were left out here:

```
Artist:     The Paper Lanterns
Album:      Quiet Harbour
Year:       2021
Disc:       The Paper Lanterns - Quiet Harbour.iso
Title:      Blu-ray 00001
Audio:      DTS-HD MA, stereo, 192 kHz, 24-bit, eng
Saved as:   FLAC, lossless, one file per track
Length:     44:10
ReplayGain: -2.86 dB for the album
Check:      no problems found

Tracks:
  1     5:12  Low Tide
  2     3:47  Paper Boats
  …

Checked with spekinfo:
Album dynamic range: DR12

        DR    LUFS  Peak dB  Verdict
  1     12   -15.2     -1.1  Looks lossless
  2     11   -14.6     -0.8  Looks lossless
  …
  6     12   -15.9     -1.3  Fake hi-res
  …

Details:
  6  The sound ends at 21.6 kHz (64 dB drop), although 192 kHz files reach 96 kHz. It was probably upsampled.

Made with bluflac 0.0.1
```

"Check" is bluflac's own check for missing audio. If a rip was stopped or audio is missing, there is
no info file.

## Check with spekinfo

[spekinfo](https://github.com/johnykvsky/spekinfo) finds fake lossless music and measures dynamics.
bluflac can start it after each rip to FLAC and add the results to `info.txt`: the dynamic range (DR)
of the album, and DR, loudness (LUFS), peak and verdict of each track. The window shows a summary.

This is optional and off at first. To use it:

1. Get spekinfo. It can be installed, or be just a program file in any folder.
2. Click "Config" in the toolbar: it opens the folder with [`config.toml`](#config). Set
   `spekinfo_enabled = true` there.
3. If spekinfo is not in `PATH` or `~/.local/bin`, also write down where it is:
   `spekinfo_path = "~/apps/spekinfo"`.
4. Start bluflac again. Below the audio tracks there is now a box "Check with spekinfo". It is
   ticked. Clear it to skip the check.

In a terminal, `--check` turns it on for one rip.

| Verdict | Meaning |
|---|---|
| Looks lossless | no traces of lossy compression or upsampling |
| Suspicious, Fake: was lossy, Fake hi-res | the music was already like that on the disc, this is not a mistake of the rip |
| Damaged | the file may be broken, shown as a warning |
| Cannot tell | too short, too quiet or too heavily clipped |

If spekinfo fails or is stopped, the rip is still complete. Copied audio (`.mka`) is not checked.

## Config

`~/.config/bluflac/config.toml` is created on the first start, with a comment for every setting.
"Config" in the toolbar opens its folder. Edits apply at the next start.

| Setting | Default | Meaning |
|---|---|---|
| `replaygain` | `true` | write ReplayGain tags into FLAC files |
| `spekinfo_enabled` | `false` | check the FLAC files after each rip, in the window and in a terminal |
| `spekinfo_path` | `""` | where the spekinfo program is, starting with `/` or `~/`; empty: look in `PATH` and `~/.local/bin` |

## Limits

- What cannot be ripped is listed under [Not supported](#not-supported).
- Track names have to be typed or pasted: discs do not store them in a form that can be read. Only
  MKV files can have them.
- A title made of several clips can place a track border a few milliseconds off, because
  each clip ends on a whole audio frame. The audio itself is complete.

## Under the hood

bluflac runs these programs in the background:

| Program | What it does here |
|---|---|
| [`ffprobe`](https://ffmpeg.org/ffprobe.html) | finds the audio tracks and their details |
| [`ffmpeg`](https://ffmpeg.org) | decodes the audio, writes the FLAC files, copies Atmos and lossy audio into `.mka`, saves concerts as `.mkv` |
| [`7z`](https://www.7-zip.org) (7-Zip) | reads the playlists inside Blu-ray images |
| `xdg-open` | opens the folder with the finished files |
| [`spekinfo`](https://github.com/johnykvsky/spekinfo), optional | checks the finished FLAC files |

No MKV programs are needed: ffmpeg writes the `.mka` and `.mkv` files itself, so neither MKVToolNix nor
MakeMKV is used. Reading the disc tables and cutting the tracks at the exact sample is
bluflac's own code.

## Development

| Command | What it does |
|---|---|
| `make` | lists all commands |
| `make run` | builds and opens the window; `make run DISC=disc.iso` opens a disc |
| `make build` | builds the optimised program, `target/release/bluflac` |
| `make test` | runs all tests |
| `make lint` | checks formatting and common mistakes |
| `make check` | lint and test, the same as on GitHub. Do this before a push |
| `make fmt` | formats the code |
| `make icon` | draws the window icon from the SVG, needs `rsvg-convert` |
| `make install`, `make uninstall` | adds or removes the program, menu entry and icon |
| `make clean` | deletes the build files |

The tests need ffmpeg 9.1 and 7-Zip. They make small discs with ffmpeg, rip them and compare every
sample. To test the window with a real disc: `BLUFLAC_DISC=/path/to/disc cargo test real_disc`.

A release is started by hand: raise the version in `Cargo.toml`, run `make check`, push, then use
Actions > Release > Run workflow on GitHub. It keeps the last three releases and deletes older ones.

## License

[MIT](LICENSE)
