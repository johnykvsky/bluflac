//! Uses the window like a person would. No display is needed.
//! Set `BLUFLAC_SCREENSHOTS` to a folder to get pictures.

use super::*;
use crate::disc::{Audio, Kind, TICKS_PER_SECOND, Video};
use crate::ffmpeg::Input;
use eframe::App as _;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::cell::RefCell;
use std::rc::Rc;

/// The app in a test window. It is there from the first frame on.
///
/// `build_eframe` of `egui_kittest` would do the same, but it turns accesskit on, and
/// that brings in zbus 5.
struct TestApp(Option<App>);

type Window = Harness<'static, TestApp>;

fn start() -> Window {
    let made = Rc::new(RefCell::new(None));
    let new = made.clone();
    let mut frame = eframe::Frame::_new_kittest();
    Harness::builder()
        .with_size([1040.0, 760.0])
        .with_context_setup(move |ctx| {
            let mut app = App::new(ctx, None, &Config::default(), "/nowhere".into());
            app.output = "/music".into();
            *new.borrow_mut() = Some(app);
        })
        .build_ui_state(
            move |ui, app: &mut TestApp| {
                let app = app.0.get_or_insert_with(|| made.take().unwrap());
                app.logic(ui, &mut frame);
                // The whole window, as in the real one: `ui` has a margin.
                let window = egui::UiBuilder::new().max_rect(ui.ctx().viewport_rect());
                let mut root = Ui::new(ui.ctx().clone(), Id::unique("window"), window);
                app.ui(&mut root, &mut frame);
            },
            TestApp(None),
        )
}

fn app(window: &mut Window) -> &mut App {
    window.state_mut().0.as_mut().unwrap()
}

fn audio(codec: &str, layout: &str, channels: usize, is_lossless: bool) -> Audio {
    Audio {
        index: Some(1),
        codec: codec.into(),
        is_lossless,
        has_objects: codec.contains("Atmos"),
        from_atmos: false,
        channels,
        layout: layout.into(),
        speakers: layout.into(),
        rate: 96_000,
        bits: is_lossless.then_some(24),
        lang: "eng".into(),
    }
}

fn title(playlist: u32, tracks: u64, audio: Vec<Audio>) -> Title {
    Title {
        kind: Kind::Bluray { playlist },
        input: Input::bluray(Path::new("/nowhere"), playlist),
        audio,
        video: None,
        subtitles: Vec::new(),
        names: Vec::new(),
        points: (0..=tracks).map(|i| i * 200 * TICKS_PER_SECOND).collect(),
        origin: 0,
        joins: 0,
        repeats: false,
    }
}

/// A window with a disc: title 1 has 3 tracks, title 2 has 2 with audio that cannot be read.
fn with_disc() -> Window {
    let mut window = start();
    window.run_steps(2);
    let best = vec![
        audio("TrueHD Atmos", "7.1", 8, true),
        audio("LPCM", "stereo", 2, true),
        audio("DTS-HD MA", "5.1", 6, true),
        audio("AC-3", "stereo", 2, false),
    ];
    let mut broken = audio("DTS", "5.1", 6, false);
    broken.index = None;
    let disc = Disc::for_test(
        "/nowhere/DISC",
        vec![title(1, 3, best), title(2, 2, vec![broken])],
    );
    app(&mut window).finish(Message::Opened(Ok(disc)));
    window.run_steps(3);
    window
}

/// A rip that waits for the test. The sender plays the part of the thread.
fn ripping(window: &mut Window) -> Sender<Message> {
    let (sender, receiver) = channel();
    let app = app(window);
    app.job = Some(receiver);
    app.rip = Some(Rip {
        action: Action::Flac,
        is_video: false,
        cancel: Arc::default(),
        folder: "/music/x".into(),
        progress: 0.4,
        done: 1,
        measured: None,
        checked: None,
    });
    window.run_steps(3);
    sender
}

fn screenshot(window: &mut Window, name: &str) {
    if let Some(folder) = std::env::var_os("BLUFLAC_SCREENSHOTS") {
        let image = window.render().unwrap();
        image.save(Path::new(&folder).join(name)).unwrap();
    }
}

#[test]
fn the_version_is_on_the_screen() {
    let mut window = start();
    window.run_steps(3);
    screenshot(&mut window, "empty.png");
    assert!(
        window
            .query_by_label(concat!("bluflac ", env!("CARGO_PKG_VERSION")))
            .is_some()
    );
}

#[test]
fn a_video_is_saved_with_the_chosen_audio() {
    let mut window = with_disc();
    assert!(window.query_by_label("Save video…").is_none());
    let mut concert = title(
        1,
        3,
        vec![
            audio("TrueHD Atmos", "7.1", 8, true),
            audio("LPCM", "stereo", 2, true),
        ],
    );
    concert.video = Some(Video {
        index: 0,
        text: "H.264, 1920×1080".into(),
    });
    let disc = Disc::for_test("/nowhere/DISC", vec![concert]);
    app(&mut window).finish(Message::Opened(Ok(disc)));
    window.run_steps(3);
    window.get_by_label("Save video…").click();
    window.run_steps(3);
    let chosen = |window: &mut Window| match &app(window).dialog {
        Some(Dialog::Video(chosen)) => chosen.clone(),
        _ => panic!("no dialog"),
    };
    assert_eq!(chosen(&mut window), [1]);
    window.get_by_label_contains("7.1, TrueHD Atmos").click();
    window.run_steps(3);
    screenshot(&mut window, "video.png");
    assert_eq!(chosen(&mut window), [0, 1]);
    for name in ["7.1, TrueHD Atmos", "stereo, LPCM"] {
        window.get_by_label_contains(name).click();
        window.run_steps(3);
    }
    let save = window.get_by_label("Choose a folder…");
    assert!(save.accesskit_node().is_disabled());
    window.key_press(Key::Escape);
    window.run_steps(3);
    assert!(app(&mut window).dialog.is_none() && app(&mut window).video.is_none());

    let thread = ripping(&mut window);
    app(&mut window).rip.as_mut().unwrap().is_video = true;
    thread.send(Message::Ripped(Ok(Outcome::Done))).unwrap();
    window.run_steps(3);
    assert!(window.query_by_label("Done, the video is saved.").is_some());
}

/// A cover that belongs to nobody: a lantern over dark water.
fn lantern() -> Cover {
    let size = cover::THUMB as f32;
    let mut thumb = Vec::new();
    for i in 0..cover::THUMB * cover::THUMB {
        let (x, y) = (
            (i % cover::THUMB) as f32 / size,
            (i / cover::THUMB) as f32 / size,
        );
        let light = |cx: f32, cy: f32, r: f32| {
            (1.0 - ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() / r).clamp(0.0, 1.0)
        };
        let glow = light(0.5, 0.38, 0.45).powi(2);
        let is_lantern = ((x - 0.5) / 0.13).powi(2) + ((y - 0.38) / 0.18).powi(2) < 1.0;
        let wave = if y > 0.68 && (y * 60.0).sin() > 0.2 {
            light(0.5, 0.75, 0.3)
        } else {
            0.0
        };
        let warm = if is_lantern {
            1.0
        } else {
            glow.max(wave * 0.8)
        };
        let water = if y > 0.68 { 0.6 } else { 1.0 };
        let mix = |dark: f32, bright: f32| ((dark * (1.0 - warm) + bright * warm) * water) as u8;
        thumb.extend([mix(24.0, 255.0), mix(38.0, 176.0), mix(72.0, 84.0), 255]);
    }
    Cover {
        data: Vec::new(),
        is_png: false,
        thumb,
    }
}

#[test]
fn the_cover_can_be_changed_and_removed() {
    let mut window = with_disc();
    assert!(window.query_by_label("Add a cover").is_some());
    app(&mut window).finish(Message::CoverPicked(Some(Ok(lantern()))));
    window.run_steps(3);
    window.get_by_label("Cover").click();
    window.run_steps(3);
    assert!(window.query_by_label("Choose another cover…").is_some());
    screenshot(&mut window, "cover-menu.png");
    window.get_by_label("Remove the cover").click();
    window.run_steps(3);
    assert!(app(&mut window).album.as_ref().unwrap().cover.is_none());
    assert!(window.query_by_label("Add a cover").is_some());

    app(&mut window).finish(Message::CoverPicked(Some(Err(anyhow::anyhow!(
        "no picture"
    )))));
    window.run_steps(3);
    assert!(window.query_by_label("no picture").is_some());
}

/// The picture in the README. Artist, album and tracks are made up.
#[test]
fn the_readme_picture() {
    let mut window = start();
    window.run_steps(2);
    let tracks = [
        ("Low Tide", 312),
        ("Paper Boats", 227),
        ("The Lamplighter", 264),
        ("Salt and Copper", 401),
        ("Interlude", 58),
        ("Seven Bridges", 339),
        ("Slow Weather", 285),
        ("A Letter Home", 246),
        ("Harbour Lights", 518),
    ];
    let audio = |codec, layout, channels, rate| Audio {
        rate,
        ..audio(codec, layout, channels, true)
    };
    let from_atmos = Audio {
        from_atmos: true,
        has_objects: false,
        ..audio("From Atmos", "stereo", 2, 48_000)
    };
    let mut album = title(
        1,
        0,
        vec![
            audio("TrueHD Atmos", "7.1", 8, 48_000),
            from_atmos,
            audio("DTS-HD MA", "5.1", 6, 96_000),
            audio("DTS-HD MA", "stereo", 2, 192_000),
            audio("LPCM", "stereo", 2, 96_000),
        ],
    );
    for (_, seconds) in tracks {
        let end = album.points[album.points.len() - 1];
        album.points.push(end + seconds * TICKS_PER_SECOND);
    }
    album.video = Some(Video {
        index: 0,
        text: "H.264, 1920×1080".into(),
    });
    let bonus = title(2, 3, vec![audio("LPCM", "stereo", 2, 48_000)]);
    let disc = Disc::for_test(
        "/nowhere/The Paper Lanterns - Quiet Harbour.iso",
        vec![album, bonus],
    );
    let app = app(&mut window);
    app.output = "/home/me/Music".into();
    app.finish(Message::Opened(Ok(disc)));
    let album = app.album.as_mut().unwrap();
    album.artist = "The Paper Lanterns".into();
    album.name = "Quiet Harbour".into();
    album.date = "2021".into();
    album.tracks = tracks.map(|(name, _)| name.to_owned()).into();
    album.set_cover(Some(lantern()));
    window.run_steps(3);
    screenshot(&mut window, "readme.png");
    assert!(
        window
            .query_by_label_contains("Quiet Harbour.iso")
            .is_some()
    );
}

#[test]
fn picks_lossless_stereo_and_shows_its_tracks() {
    let mut window = with_disc();
    screenshot(&mut window, "disc.png");
    let album = app(&mut window).album.as_ref().unwrap();
    assert_eq!((album.title, album.audio), (0, Some(1)));
    assert!(window.query_by_label("Name of track 3").is_some());
    assert!(window.query_by_label("Name of track 4").is_none());
}

#[test]
fn surround_gets_its_own_folder_and_atmos_is_copied() {
    let mut window = with_disc();
    window
        .get_by_label("5.1  96 kHz, DTS-HD MA, 24-bit, eng, FLAC")
        .click();
    window.run_steps(3);
    let chosen = |window: &mut Window| app(window).album.as_ref().unwrap().audio;
    assert_eq!(chosen(&mut window), Some(2));
    let folder = |window: &mut Window| app(window).album.as_ref().unwrap().folder_name();
    assert_eq!(folder(&mut window), "DISC (5.1)");
    window
        .get_by_label("7.1  96 kHz, TrueHD Atmos, 24-bit, eng, Untouched copy")
        .click();
    window.run_steps(3);
    assert_eq!(chosen(&mut window), Some(0));
    assert_eq!(folder(&mut window), "DISC");
    assert!(window.query_by_label("Copy audio…").is_some());
    screenshot(&mut window, "atmos.png");
}

#[test]
fn a_title_is_chosen_with_a_click() {
    let mut window = with_disc();
    window.get_by_label("6:40, 2 tracks, Blu-ray 00002").click();
    window.run_steps(3);
    let album = app(&mut window).album.as_ref().unwrap();
    assert_eq!((album.title, album.audio), (1, None));
    assert!(window.query_by_label("Name of track 3").is_none());
}

#[test]
fn short_titles_are_hidden_until_wanted() {
    let mut window = start();
    window.run_steps(2);
    let stereo = || vec![audio("LPCM", "stereo", 2, true)];
    let mut short = title(7, 1, stereo());
    short.points = vec![0, 20 * TICKS_PER_SECOND];
    let disc = Disc::for_test("/nowhere/DISC", vec![title(1, 3, stereo()), short]);
    app(&mut window).finish(Message::Opened(Ok(disc)));
    window.run_steps(3);
    let name = "0:20, 1 track, Blu-ray 00007";
    assert!(window.query_by_label(name).is_none());
    window.get_by_label("Show short titles (1)").click();
    window.run_steps(3);
    assert!(window.query_by_label(name).is_some());
}

#[test]
fn the_status_bar_says_where_files_go() {
    let mut window = with_disc();
    assert!(window.query_by_label("Output folder: /music").is_some());
    let _thread = ripping(&mut window);
    assert!(window.query_by_label("Saving to /music/x").is_some());
}

#[test]
fn a_pasted_list_fills_the_tracks_below() {
    let mut window = with_disc();
    window.get_by_label("Name of track 2").focus();
    window.run_steps(3);
    let text = "02. Roxanne\n\n3 - 99 Red Balloons\n4. Too many\n";
    window.event(egui::Event::Paste(text.into()));
    window.run_steps(3);
    let album = app(&mut window).album.as_ref().unwrap();
    assert_eq!(album.tracks, ["", "Roxanne", "99 Red Balloons"]);
}

#[test]
fn numbers_that_belong_to_a_name_stay() {
    assert_eq!(clean_name("99 Red Balloons"), "99 Red Balloons");
    assert_eq!(clean_name("1999"), "1999");
    assert_eq!(clean_name(" 12) Feeling Good "), "Feeling Good");
}

#[test]
fn without_a_lossless_stream_nothing_can_be_ripped() {
    let mut window = with_disc();
    app(&mut window).album.as_mut().unwrap().select_title(1);
    window.run_steps(3);
    window.get_by_label("Rip to FLAC…").click();
    window.run_steps(3);
    // No question about a folder either.
    assert!(app(&mut window).rip.is_none() && app(&mut window).is_idle());
}

#[test]
fn a_cancelled_folder_dialog_starts_nothing() {
    let mut window = with_disc();
    app(&mut window).finish(Message::OutputPicked(None));
    assert!(app(&mut window).rip.is_none() && app(&mut window).is_idle());
    assert_eq!(app(&mut window).output, Path::new("/music"));
}

#[test]
fn closing_during_a_rip_asks_and_waits_for_the_thread() {
    let mut window = with_disc();
    let thread = ripping(&mut window);
    app(&mut window).dialog = Some(Dialog::StopRip);
    window.run_steps(3);
    screenshot(&mut window, "stop.png");
    // Enter is the safe answer.
    window.key_press(Key::Enter);
    window.run_steps(3);
    assert!(app(&mut window).dialog.is_none() && !app(&mut window).quit_after_rip);

    app(&mut window).dialog = Some(Dialog::StopRip);
    window.run_steps(3);
    window.get_by_label("Stop and quit").click();
    window.run_steps(3);
    let state = app(&mut window);
    assert!(state.rip.as_ref().unwrap().cancel.load(Ordering::Relaxed));
    assert!(!state.closing);
    thread
        .send(Message::Ripped(Ok(Outcome::Cancelled)))
        .unwrap();
    window.run_steps(3);
    assert!(app(&mut window).closing);
}

#[test]
fn the_result_and_its_warnings_are_shown() {
    let mut window = with_disc();
    let thread = ripping(&mut window);
    screenshot(&mut window, "ripping.png");
    let warning = Event::Warning("ffmpeg reported 2 problem(s)".into());
    thread.send(Message::Rip(warning)).unwrap();
    thread.send(Message::Ripped(Ok(Outcome::Done))).unwrap();
    window.run_steps(3);
    screenshot(&mut window, "done.png");
    assert!(window.query_by_label_contains("2 problem(s)").is_some());
    assert!(app(&mut window).report.as_ref().unwrap().is_problem);
}

#[test]
fn the_check_can_be_skipped_if_spekrust_is_enabled() {
    const BOX: &str = "Check with spekrust";
    let mut window = with_disc();
    assert!(window.query_by_label("Config").is_some());
    assert!(window.query_by_label(BOX).is_none());

    app(&mut window).spekrust = Some(Ok("/nowhere/spekrust".into()));
    window.run_steps(3);
    screenshot(&mut window, "spekrust.png");
    window.get_by_label(BOX).click();
    window.run_steps(3);
    assert!(!app(&mut window).wants_check);
    window.get_by_label(BOX).click();
    window.run_steps(3);
    assert!(app(&mut window).wants_check);

    // A copy cannot be checked, but the choice stays for the next FLAC.
    app(&mut window).album.as_mut().unwrap().audio = Some(0);
    window.run_steps(3);
    let is_disabled = window.get_by_label(BOX).accesskit_node().is_disabled();
    assert!(is_disabled && app(&mut window).wants_check);

    app(&mut window).spekrust = Some(Err("spekrust is not there".into()));
    window.run_steps(3);
    screenshot(&mut window, "no-spekrust.png");
    assert!(window.query_by_label("spekrust is not there").is_some());
}

#[test]
fn the_check_shows_its_progress_and_result() {
    let mut window = with_disc();
    app(&mut window).spekrust = Some(Ok("/nowhere/spekrust".into()));
    let thread = ripping(&mut window);
    thread.send(Message::Rip(Event::Checked(2))).unwrap();
    window.run_steps(3);
    screenshot(&mut window, "checking.png");
    assert_eq!(app(&mut window).rip.as_ref().unwrap().checked, Some(2));
    let note = "spekrust: album DR9. Looks lossless: 3.";
    thread.send(Message::Rip(Event::Note(note.into()))).unwrap();
    thread.send(Message::Ripped(Ok(Outcome::Done))).unwrap();
    window.run_steps(3);
    screenshot(&mut window, "checked.png");
    assert!(window.query_by_label_contains(note).is_some());
}

#[test]
fn a_crashed_thread_does_not_block_the_window() {
    let mut window = with_disc();
    drop(ripping(&mut window));
    window.run_steps(3);
    assert!(app(&mut window).rip.is_none());
    window.get_by_label("Close").click();
    window.run_steps(3);
    assert!(app(&mut window).is_idle());
}

#[test]
fn the_music_folder_is_read_from_the_desktop() {
    let home = Path::new("/home/me");
    let parse = |text| parse_music_folder(text, home);
    let found = parse("# x\nXDG_MUSIC_DIR=\"$HOME/Muzyka\"\n");
    assert_eq!(found, Some("/home/me/Muzyka".into()));
    assert_eq!(
        parse("XDG_MUSIC_DIR=\"/big/music\""),
        Some("/big/music".into())
    );
    assert_eq!(parse(""), None);
}

/// Set `BLUFLAC_DISC` to a disc with at least two tracks to run this one.
#[test]
fn a_real_disc_can_be_ripped_and_stopped() {
    let Some(disc) = std::env::var_os("BLUFLAC_DISC") else {
        eprintln!("skipped: BLUFLAC_DISC is not set");
        return;
    };
    let output = tempfile::tempdir().unwrap();
    let mut window = start();
    window.run_steps(2);
    app(&mut window).open(disc.into());
    wait_until(&mut window, "opened", |app| app.album.is_some());
    app(&mut window).output = "/home/me/Music".into();
    window.run_steps(2);
    screenshot(&mut window, "real.png");
    window.ctx.set_theme(egui::Theme::Light);
    window.run_steps(2);
    screenshot(&mut window, "light.png");
    window.ctx.set_theme(egui::Theme::Dark);
    // What the folder dialog answers after a click on "Rip to FLAC…".
    app(&mut window).finish(Message::OutputPicked(Some(output.path().into())));
    window.run_steps(3);
    let folder = app(&mut window).rip.as_ref().unwrap().folder.clone();
    wait_until(&mut window, "finished a track", |app| {
        app.rip
            .as_ref()
            .is_some_and(|r| r.done >= 1 && r.progress > 0.0)
    });
    window.get_by_label("Stop").click();
    wait_until(&mut window, "stopped", |app| app.report.is_some());
    let report = app(&mut window).report.as_ref().unwrap();
    assert!(
        report.text.starts_with("Stopped") && !report.is_problem,
        "{}",
        report.text
    );
    let files = std::fs::read_dir(folder).unwrap();
    let files: Vec<PathBuf> = files.map(|f| f.unwrap().path()).collect();
    assert!(!files.is_empty());
    assert!(
        files.iter().all(|f| f.extension().unwrap() == "flac"),
        "{files:?}"
    );
}

fn wait_until(window: &mut Window, what: &str, ready: impl Fn(&App) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !ready(app(window)) {
        assert!(std::time::Instant::now() < deadline, "never {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
        window.step();
    }
    window.run_steps(3);
}
