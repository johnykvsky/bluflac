mod app;
mod config;
mod cover;
mod disc;
mod dvd;
mod ffmpeg;
mod iso;
mod loudness;
mod mpls;
mod rip;
mod spekrust;

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Parser, Subcommand};
use disc::{Action, Disc, TICKS_PER_SECOND, Title};
use eframe::egui::ViewportBuilder;
use rip::Event;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

/// Also the name of the .desktop file and its StartupWMClass, so that desktops
/// find the icon.
const APP_ID: &str = "bluflac";

/// Rip lossless stereo from Blu-ray, DVD and DVD-Audio to one FLAC file per track.
///
/// Without a command, the window opens.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the window
    Gui {
        /// Image (.iso), disc folder, drive or MKV file
        disc: Option<PathBuf>,
    },
    /// Show titles and audio tracks
    List {
        /// Image (.iso), disc folder, drive or MKV file
        disc: PathBuf,
        /// Also show titles shorter than a minute
        #[arg(long)]
        all: bool,
    },
    /// Write one FLAC file per chapter, or copy Atmos and lossy audio to one .mka file
    Rip {
        /// Image (.iso), disc folder, drive or MKV file
        disc: PathBuf,
        /// Title number from `list` [default: a long one with the best lossless stereo]
        #[arg(short, long)]
        title: Option<usize>,
        /// Audio number in the title [default: the best lossless stereo]. With --video it can
        /// be several: 1,3
        #[arg(short, long, value_delimiter = ',')]
        audio: Vec<usize>,
        /// Save the picture too: one .mkv file with the chosen audio and all subtitles
        #[arg(long)]
        video: bool,
        /// Output folder [default: "Artist - Album"]
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Album name [default: the name stored on the disc]
        #[arg(long)]
        album: Option<String>,
        /// Artist [default: from the disc name, if it is "Artist - Album" or "Artist: Album"]
        #[arg(long)]
        artist: Option<String>,
        /// Release year or date
        #[arg(long)]
        date: Option<String>,
        /// Text file with one track name per line
        #[arg(long)]
        names: Option<PathBuf>,
        /// Picture for the album, or "none" [default: a front cover next to the disc, or a
        /// picture from the disc]
        #[arg(long, value_name = "FILE")]
        cover: Option<PathBuf>,
        /// Let spekrust check the FLAC files, also if the config does not say so
        #[arg(long)]
        check: bool,
    },
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        None => gui(None),
        Some(Command::Gui { disc }) => gui(disc),
        Some(Command::List { disc, all }) => list(&disc, all),
        Some(Command::Rip {
            disc,
            title,
            audio,
            video,
            output,
            album,
            artist,
            date,
            names,
            cover,
            check,
        }) => run_rip(
            &disc, title, &audio, video, output, album, artist, date, names, cover, check,
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn gui(disc: Option<PathBuf>) -> Result<()> {
    // For X11. Wayland takes the icon from the .desktop file.
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../data/bluflac.png"))
        .context("the icon is damaged")?;
    let folder = config::folder(APP_ID);
    let (config, problem) = config::load(&folder);
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(APP_ID)
            .with_app_id(APP_ID)
            .with_icon(icon)
            .with_inner_size([1040.0, 760.0])
            .with_min_inner_size([800.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        APP_ID,
        options,
        Box::new(move |cc| {
            let mut app = app::App::new(&cc.egui_ctx, disc, &config, folder);
            if let Some(problem) = problem {
                app.config_problem(&problem);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("cannot open the window: {e}"))
}

fn list(path: &Path, all: bool) -> Result<()> {
    let disc = Disc::open(path)?;
    for warning in &disc.warnings {
        eprintln!("warning: {warning}");
    }
    let (artist, album) = disc.artist_and_album();
    if !artist.is_empty() {
        print!("{artist} - ");
    }
    println!("{album}");
    let best = disc.best_title();
    let mut hidden = 0;
    for (i, title) in disc.titles.iter().enumerate() {
        if title.is_minor() && !all && i != best {
            hidden += 1;
            continue;
        }
        println!("Title {}: {}", i + 1, title_text(title));
        for (n, audio) in title.audio.iter().enumerate() {
            let [codec, layout, rate, bits, lang] = audio.facts();
            let action = match audio.action() {
                Ok(Action::Flac) if i == best && title.best_stereo() == Some(n) => "FLAC (default)",
                Ok(Action::Flac) => "FLAC",
                Ok(Action::Copy) if audio.is_lossless => "copy to .mka",
                Ok(Action::Copy) => "copy to .mka (lossy)",
                Err(why) => why,
            };
            let line = format!(
                "  audio {}  {codec:<13} {layout:<8} {rate:<9} {bits:<7} {lang:<4} {action}",
                n + 1
            );
            println!("{line}");
        }
    }
    if hidden > 0 {
        println!("{hidden} short titles hidden, use --all to see them");
    }
    Ok(())
}

/// Where the title is on the disc, its length and its number of tracks.
fn title_text(title: &Title) -> String {
    let seconds = title.duration() / TICKS_PER_SECOND;
    let tracks = title.tracks();
    format!(
        "{}, {}:{:02}:{:02}, {tracks} {}",
        title.kind.label(),
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        if tracks == 1 { "track" } else { "tracks" }
    )
}

#[expect(clippy::too_many_arguments, reason = "one per command line option")]
fn run_rip(
    path: &Path,
    title: Option<usize>,
    audio: &[usize],
    video: bool,
    output: Option<PathBuf>,
    album: Option<String>,
    artist: Option<String>,
    date: Option<String>,
    names: Option<PathBuf>,
    cover: Option<PathBuf>,
    check: bool,
) -> Result<()> {
    // Better now than after a long rip.
    let (config, problem) = config::load(&config::folder(APP_ID));
    if let Some(problem) = problem {
        eprintln!("warning: the config cannot be used: {problem}");
    }
    let spekrust = if check || config.spekrust_enabled {
        Some(spekrust::find(&config.spekrust_path)?)
    } else {
        None
    };
    let mut disc = Disc::open(path)?;
    match cover {
        Some(none) if none.as_os_str() == "none" => disc.cover = None,
        Some(file) => disc.cover = Some(cover::Cover::read(&file)?),
        None => {}
    }
    let title = match title {
        Some(n) => n.checked_sub(1).and_then(|i| disc.titles.get(i)),
        None => disc.titles.get(disc.best_title()),
    };
    let title = title.context("no such title, see `bluflac list`")?;
    let mut chosen = Vec::new();
    for n in audio {
        let i = n.checked_sub(1).filter(|i| *i < title.audio.len());
        chosen.push(i.with_context(|| format!("no audio {n}, see `bluflac list`"))?);
    }
    if video {
        ensure!(title.video.is_some(), "this title has no picture");
        let usable: Vec<usize> = title.video_audio().collect();
        if chosen.is_empty() {
            chosen.extend(title.main_audio(&usable));
        }
        for i in &chosen {
            ensure!(usable.contains(i), "audio {} cannot be in a video", i + 1);
        }
        chosen.sort_unstable();
        chosen.dedup();
    } else {
        ensure!(chosen.len() < 2, "several audio tracks need --video");
        if chosen.is_empty() {
            chosen.extend(title.best_stereo());
        }
    }
    let audio = chosen.first().map(|i| &title.audio[*i]).context(
        "no such audio, or no lossless stereo. See `bluflac list`, then use --title and --audio",
    )?;
    let names = match names {
        Some(file) => std::fs::read_to_string(&file)
            .with_context(|| format!("cannot read {file:?}"))?
            .lines()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect(),
        None => title.names.clone(),
    };
    let some = |text: String| Some(text).filter(|t| !t.is_empty());
    let (disc_artist, disc_album) = disc.artist_and_album();
    let tags = rip::Tags {
        album: album.or(some(disc_album)),
        artist: artist.or(some(disc_artist)),
        date,
        names,
    };
    let output = output.unwrap_or_else(|| {
        let artist = tags.artist.as_deref().unwrap_or_default();
        let album = tags.album.as_deref().unwrap_or_default();
        let suffix = if video {
            String::new()
        } else {
            audio.folder_suffix()
        };
        PathBuf::from(rip::folder_name(artist, album) + &suffix)
    });
    println!("{} -> {}", title_text(title), output.display());
    for i in &chosen {
        println!("{}", title.audio[*i].facts().join(" ").trim_end());
    }
    let mut print = |event| match event {
        Event::Checked(0) => println!("Checking with spekrust…"),
        Event::Measured(0) => println!("Measuring the loudness…"),
        Event::Progress(_) | Event::Checked(_) | Event::Measured(_) => {}
        Event::TrackDone {
            number,
            seconds,
            name,
        } => println!(
            "  {number:02}  {}:{:02}  {name}",
            seconds / 60,
            seconds % 60
        ),
        Event::Note(text) => println!("{text}"),
        Event::Warning(text) => eprintln!("warning: {text}"),
    };
    // Ctrl+C ends ffmpeg too, so nothing sets this.
    let cancel = AtomicBool::new(false);
    let job = rip::Job {
        disc: &disc.path,
        title,
        audio,
        video: video.then_some(&chosen),
        folder: &output,
        tags: &tags,
        spekrust: spekrust.as_deref(),
        cover: disc.cover.as_ref(),
        replaygain: config.replaygain,
    };
    rip::rip(&job, &cancel, &mut print)?;
    Ok(())
}
