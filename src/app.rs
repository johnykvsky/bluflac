//! The window. Slow work happens on other threads, see `start`.

use crate::config::Config;
use crate::cover::{self, Cover};
use crate::disc::{Action, Audio, Disc, Title, clock};
use crate::rip::{self, Event, Job, Outcome, Tags};
use crate::spekinfo;
use anyhow::Result;
use eframe::egui::{
    self, Align, Align2, Button, CentralPanel, Checkbox, Color32, ColorImage, Context,
    FontDefinitions, FontId, Frame, Id, Key, Label, Layout, Margin, Modal, Modifiers, Panel, Popup,
    ProgressBar, Rect, Response, RichText, Role, ScrollArea, Sense, Sides, Stroke, StrokeKind,
    TextEdit, TextFormat, TextStyle, TextWrapMode, TextureHandle, TextureOptions, Ui,
    ViewportCommand, WidgetInfo, WidgetText, pos2, text::LayoutJob, vec2,
};
use egui_phosphor::regular as icon;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

#[cfg(test)]
mod tests;

enum Message {
    DiscPicked(Option<PathBuf>),
    OutputPicked(Option<PathBuf>),
    /// `None` if the user chose no file.
    CoverPicked(Option<Result<Cover>>),
    Opened(Result<Disc>),
    Rip(Event),
    Ripped(Result<Outcome>),
}

/// The dialog on screen. There is never more than one.
enum Dialog {
    Problem(String),
    StopRip,
    /// Which audio tracks go into the video, by number.
    Video(Vec<usize>),
}

#[derive(Clone, Copy)]
enum Answer {
    Stay,
    StopAndQuit,
}

/// What the user chose for the open disc.
struct Album {
    disc: Arc<Disc>,
    title: usize,
    /// The chosen one of the title's audio tracks.
    audio: Option<usize>,
    show_minor: bool,
    artist: String,
    name: String,
    date: String,
    tracks: Vec<String>,
    cover: Option<Cover>,
    /// The cover on the screen.
    texture: Option<TextureHandle>,
}

impl Album {
    fn new(mut disc: Disc) -> Self {
        let cover = disc.cover.take();
        let (artist, name) = disc.artist_and_album();
        let title = disc.best_title();
        let mut album = Self {
            disc: Arc::new(disc),
            title,
            audio: None,
            show_minor: false,
            artist,
            name,
            date: String::new(),
            tracks: Vec::new(),
            cover,
            texture: None,
        };
        album.select_title(title);
        album
    }

    fn set_cover(&mut self, cover: Option<Cover>) {
        self.cover = cover;
        self.texture = None;
    }

    fn title(&self) -> &Title {
        &self.disc.titles[self.title]
    }

    /// Names stay when the new title has the same number of tracks.
    fn select_title(&mut self, index: usize) {
        self.title = index;
        let audio = &self.title().audio;
        let first = audio.iter().position(|a| a.action().is_ok());
        self.audio = self.title().best_stereo().or(first);
        let count = self.title().tracks();
        if !self.title().names.is_empty() {
            self.tracks = self.title().names.clone();
        } else if self.tracks.len() != count {
            self.tracks = vec![String::new(); count];
        }
    }

    fn action(&self) -> Option<Action> {
        self.title().audio.get(self.audio?)?.action().ok()
    }

    fn folder_name(&self) -> String {
        let folder = rip::folder_name(&self.artist, &self.name);
        let audio = self.audio.and_then(|i| self.title().audio.get(i));
        folder + &audio.map(Audio::folder_suffix).unwrap_or_default()
    }

    fn tags(&self) -> Tags {
        let some = |text: &str| Some(text.trim().to_owned()).filter(|t| !t.is_empty());
        Tags {
            album: some(&self.name),
            artist: some(&self.artist),
            date: some(&self.date),
            names: self.tracks.clone(),
        }
    }
}

struct Rip {
    action: Action,
    is_video: bool,
    cancel: Arc<AtomicBool>,
    folder: PathBuf,
    progress: f32,
    done: usize,
    /// How many tracks have a known loudness, once it is measured.
    measured: Option<usize>,
    /// How many tracks spekinfo has checked, once it is running.
    checked: Option<usize>,
}

/// What is said below the tracks after a rip.
struct Report {
    text: String,
    is_problem: bool,
    folder: PathBuf,
}

impl Report {
    /// Problems and remarks do not fit into the status bar.
    fn needs_room(&self) -> bool {
        self.is_problem || self.text.contains('\n')
    }
}

pub struct App {
    ctx: Context,
    config_folder: PathBuf,
    /// Where spekinfo is, or why it cannot be used. `None` if it is not enabled.
    spekinfo: Option<Result<PathBuf, String>>,
    replaygain: bool,
    /// The box in the audio panel.
    wants_check: bool,
    album: Option<Album>,
    /// The audio tracks for a video, while the user chooses where to put it.
    video: Option<Vec<usize>>,
    /// The last chosen place. Each album gets its own folder in here.
    output: PathBuf,
    /// Track name with the keyboard focus.
    focused_track: Option<usize>,
    job: Option<Receiver<Message>>,
    /// The current job reads a disc.
    opening: bool,
    rip: Option<Rip>,
    /// Notes and warnings of the current rip.
    remarks: Vec<(bool, String)>,
    report: Option<Report>,
    dialog: Option<Dialog>,
    quit_after_rip: bool,
    closing: bool,
}

impl App {
    pub fn new(
        ctx: &Context,
        disc: Option<PathBuf>,
        config: &Config,
        config_folder: PathBuf,
    ) -> Self {
        let mut fonts = FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        ctx.set_fonts(fonts);
        ctx.all_styles_mut(|style| {
            for (kind, font) in &mut style.text_styles {
                font.size = match kind {
                    TextStyle::Heading => 20.0,
                    TextStyle::Small => 12.5,
                    _ => 15.0,
                };
            }
            style.spacing.item_spacing = vec2(8.0, 6.0);
            style.spacing.button_padding = vec2(10.0, 5.0);
            // egui's own is hard to read.
            let grey = if style.visuals.dark_mode { 165 } else { 90 };
            style.visuals.weak_text_color = Some(Color32::from_gray(grey));
        });
        let spekinfo = config
            .spekinfo_enabled
            .then(|| spekinfo::find(&config.spekinfo_path).map_err(|e| e.to_string()));
        let mut app = Self {
            ctx: ctx.clone(),
            config_folder,
            spekinfo,
            replaygain: config.replaygain,
            wants_check: true,
            album: None,
            video: None,
            output: music_folder(),
            focused_track: None,
            job: None,
            opening: false,
            rip: None,
            remarks: Vec::new(),
            report: None,
            dialog: None,
            quit_after_rip: false,
            closing: false,
        };
        if let Some(disc) = disc {
            app.open(disc);
        }
        app
    }

    fn is_idle(&self) -> bool {
        self.job.is_none() && self.dialog.is_none()
    }

    /// Runs slow work on a thread of its own.
    fn start(&mut self, job: impl FnOnce(&Outbox) + Send + 'static) {
        let (sender, receiver) = channel();
        let outbox = Outbox(sender, self.ctx.clone());
        std::thread::spawn(move || job(&outbox));
        self.job = Some(receiver);
    }

    fn pick_folder(&mut self) {
        self.start(|outbox| {
            let picked = rfd::FileDialog::new()
                .set_title("Disc folder")
                .pick_folder();
            outbox.send(Message::DiscPicked(picked));
        });
    }

    /// Asks where to put the album. The rip starts with the answer.
    fn pick_output(&mut self) {
        let Some(album) = &self.album else { return };
        let folder = match self.video {
            Some(_) => rip::folder_name(&album.artist, &album.name),
            None => album.folder_name(),
        };
        let title = format!("Where to put the folder \"{folder}\"?");
        let last = self.output.clone();
        self.start(move |outbox| {
            let picked = rfd::FileDialog::new()
                .set_title(title)
                .set_directory(last)
                .pick_folder();
            outbox.send(Message::OutputPicked(picked));
        });
    }

    fn pick_image(&mut self) {
        self.start(|outbox| {
            let picked = rfd::FileDialog::new()
                .set_title("Disc image or MKV file")
                .add_filter(
                    "Disc images and MKV files",
                    &["iso", "ISO", "img", "IMG", "mkv", "MKV", "mka", "MKA"],
                )
                .add_filter("All files", &["*"])
                .pick_file();
            outbox.send(Message::DiscPicked(picked));
        });
    }

    fn pick_cover(&mut self) {
        self.start(|outbox| {
            let picked = rfd::FileDialog::new()
                .set_title("Cover")
                .add_filter("Pictures", &["jpg", "jpeg", "png", "webp", "JPG", "PNG"])
                .pick_file();
            outbox.send(Message::CoverPicked(picked.map(|path| Cover::read(&path))));
        });
    }

    fn open(&mut self, path: PathBuf) {
        self.opening = true;
        self.start(move |outbox| outbox.send(Message::Opened(Disc::open(&path))));
    }

    fn start_rip(&mut self) {
        let video = self.video.take();
        let Some(album) = &self.album else { return };
        let (disc, title, tags) = (album.disc.clone(), album.title, album.tags());
        let (audio, action, folder) = match &video {
            Some(chosen) => (
                chosen.first().copied(),
                Some(Action::Copy),
                rip::folder_name(&album.artist, &album.name),
            ),
            None => (album.audio, album.action(), album.folder_name()),
        };
        let (Some(audio), Some(action)) = (audio, action) else {
            return;
        };
        let folder = self.output.join(folder);
        let cancel = Arc::new(AtomicBool::new(false));
        self.report = None;
        self.remarks.clear();
        self.rip = Some(Rip {
            action,
            is_video: video.is_some(),
            cancel: cancel.clone(),
            folder: folder.clone(),
            progress: 0.0,
            done: 0,
            measured: None,
            checked: None,
        });
        let spekinfo = match &self.spekinfo {
            Some(Ok(program)) if self.wants_check => Some(program.clone()),
            _ => None,
        };
        let (cover, replaygain) = (album.cover.clone(), self.replaygain);
        self.start(move |outbox| {
            let mut report = |event| outbox.send(Message::Rip(event));
            let title = &disc.titles[title];
            let job = Job {
                disc: &disc.path,
                title,
                audio: &title.audio[audio],
                video: video.as_deref(),
                folder: &folder,
                tags: &tags,
                spekinfo: spekinfo.as_deref(),
                cover: cover.as_ref(),
                replaygain,
            };
            let result = rip::rip(&job, &cancel, &mut report);
            outbox.send(Message::Ripped(result));
        });
    }

    fn receive(&mut self) {
        while let Some(job) = &self.job {
            match job.try_recv() {
                Ok(Message::Rip(event)) => self.rip_event(event),
                Ok(last) => {
                    self.job = None;
                    self.opening = false;
                    self.finish(last);
                }
                Err(TryRecvError::Empty) => return,
                // The thread panicked. Without this, the window would wait forever.
                Err(TryRecvError::Disconnected) => {
                    self.job = None;
                    self.opening = false;
                    self.rip = None;
                    self.quit_after_rip = false;
                    self.problem("Something went wrong inside bluflac.".into());
                }
            }
        }
    }

    fn rip_event(&mut self, event: Event) {
        let Some(rip) = &mut self.rip else { return };
        match event {
            Event::Progress(progress) => rip.progress = progress,
            Event::TrackDone { number, .. } => rip.done = number,
            Event::Measured(count) => rip.measured = Some(count),
            Event::Checked(count) => rip.checked = Some(count),
            Event::Note(text) => self.remarks.push((false, text)),
            Event::Warning(text) => self.remarks.push((true, text)),
        }
    }

    fn finish(&mut self, message: Message) {
        match message {
            Message::DiscPicked(Some(path)) => self.open(path),
            Message::OutputPicked(Some(path)) => {
                self.output = path;
                self.start_rip();
            }
            Message::OutputPicked(None) => self.video = None,
            Message::DiscPicked(None) | Message::CoverPicked(None) | Message::Rip(_) => {}
            Message::CoverPicked(Some(Ok(cover))) => {
                if let Some(album) = &mut self.album {
                    album.set_cover(Some(cover));
                }
            }
            Message::CoverPicked(Some(Err(e))) => self.problem(format!("{e:#}")),
            Message::Opened(Ok(disc)) => {
                if !disc.warnings.is_empty() {
                    self.problem(format!(
                        "Part of the disc cannot be read.\n{}",
                        disc.warnings.join("\n")
                    ));
                }
                self.album = Some(Album::new(disc));
                self.report = None;
            }
            Message::Opened(Err(e)) => self.problem(format!("{e:#}")),
            Message::Ripped(result) => {
                let Some(rip) = self.rip.take() else { return };
                if self.quit_after_rip {
                    self.closing = true;
                    self.ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
                // The question whether to stop is pointless now.
                self.dialog = None;
                let (mut is_problem, mut text) = match result {
                    Ok(Outcome::Done) if rip.is_video => {
                        (false, "Done, the video is saved.".into())
                    }
                    Ok(Outcome::Cancelled) if rip.action == Action::Copy => {
                        (false, "Stopped. The unfinished file is removed.".into())
                    }
                    Ok(Outcome::Done) if rip.action == Action::Copy => {
                        (false, "Done, the audio is copied.".into())
                    }
                    Ok(Outcome::Done) => (false, format!("Done, tracks: {}.", rip.done)),
                    Ok(Outcome::Cancelled) => (
                        false,
                        format!("Stopped. Finished tracks kept: {}.", rip.done),
                    ),
                    Err(e) => (true, format!("{e:#}")),
                };
                for (bad, remark) in self.remarks.drain(..) {
                    is_problem |= bad;
                    text = format!("{text}\n{remark}");
                }
                self.report = Some(Report {
                    text,
                    is_problem,
                    folder: rip.folder,
                });
            }
        }
    }

    /// The file is left alone until it is repaired.
    pub fn config_problem(&mut self, problem: &str) {
        self.problem(format!("The config cannot be used.\n{problem}"));
    }

    fn problem(&mut self, text: String) {
        self.dialog = Some(Dialog::Problem(text));
    }

    fn answer(&mut self, answer: Answer) {
        self.dialog = None;
        if let (Answer::StopAndQuit, Some(rip)) = (answer, &self.rip) {
            // Quits when the thread has removed the unfinished file.
            rip.cancel.store(true, Ordering::Relaxed);
            self.quit_after_rip = true;
        }
    }

    /// Several lines pasted into a track name fill this name and the ones below.
    fn paste_names(&mut self, ctx: &Context) {
        let (Some(first), Some(album)) = (self.focused_track, &mut self.album) else {
            return;
        };
        let mut pasted = None;
        ctx.input_mut(|input| {
            input.events.retain(|event| match event {
                egui::Event::Paste(text) if text.trim().contains('\n') => {
                    pasted = Some(text.clone());
                    false
                }
                _ => true,
            });
        });
        if let Some(text) = pasted {
            let lines = text.lines().map(clean_name).filter(|l| !l.is_empty());
            for (track, line) in album.tracks.iter_mut().skip(first).zip(lines) {
                *track = line.to_owned();
            }
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let idle = self.is_idle();
        let action = self.album.as_ref().and_then(Album::action);
        let results = self.report.as_ref().map(|r| r.folder.clone());
        let results = results.filter(|folder| folder.is_dir());
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let tip = "Open a Blu-ray, DVD or DVD-Audio image, or an MKV file";
            if tool(ui, idle, icon::DISC, "Open file", tip) {
                self.pick_image();
            }
            let tip = "Open a folder with a disc in it";
            if tool(ui, idle, icon::FOLDER_OPEN, "Open folder", tip) {
                self.pick_folder();
            }
            ui.separator();
            if let Some(rip) = &self.rip {
                let running = !rip.cancel.load(Ordering::Relaxed);
                if tool(ui, running, icon::STOP, "Stop", "Finished tracks are kept") {
                    rip.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                let (image, name, tip) = match action {
                    Some(Action::Copy) => (
                        icon::COPY,
                        "Copy audio…",
                        "Choose a folder, then copy the original audio untouched to an .mka file",
                    ),
                    _ => (
                        icon::WAVEFORM,
                        "Rip to FLAC…",
                        "Choose a folder, then write one FLAC file for each track",
                    ),
                };
                if tool(ui, idle && action.is_some(), image, name, tip) {
                    self.video = None;
                    self.pick_output();
                }
                let title = self.album.as_ref().map(Album::title);
                if let Some(title) = title.filter(|t| t.video.is_some()) {
                    let usable: Vec<usize> = title.video_audio().collect();
                    let chosen: Vec<usize> = title.main_audio(&usable).into_iter().collect();
                    let tip = "Save the picture too, in one .mkv file. For concerts";
                    let image = icon::FILM_STRIP;
                    if tool(ui, idle && !chosen.is_empty(), image, "Save video…", tip) {
                        self.dialog = Some(Dialog::Video(chosen));
                    }
                }
            }
            ui.separator();
            let tip = "Open the folder with the finished files";
            if tool(ui, results.is_some(), icon::MUSIC_NOTES, "Show files", tip)
                && let Some(folder) = &results
            {
                show_folder(folder);
            }
            ui.separator();
            let tip = "Open the folder with config.toml. Changes apply at the next start";
            if tool(ui, true, icon::GEAR, "Config", tip) {
                show_folder(&self.config_folder);
            }
            ui.with_layout(Layout::top_down(Align::Max), |ui| {
                ui.add_space(4.0);
                let path = self.album.as_ref().map(|album| &album.disc.path);
                if let Some(path) = path {
                    let name = path.file_name().unwrap_or(path.as_os_str());
                    ui.add(Label::new(RichText::new(name.to_string_lossy()).strong()).truncate())
                        .on_hover_text(path.display().to_string());
                }
            });
        });
        ui.add_space(2.0);
    }

    /// Below the audio tracks, if spekinfo is enabled in the config.
    fn check_box(&mut self, ui: &mut Ui) {
        let Some(spekinfo) = &self.spekinfo else {
            return;
        };
        let is_flac = self.album.as_ref().and_then(Album::action) == Some(Action::Flac);
        let usable = self.is_idle() && spekinfo.is_ok() && is_flac;
        ui.add_space(4.0);
        let mut ticked = self.wants_check && spekinfo.is_ok() && is_flac;
        let answer = ui
            .add_enabled(usable, Checkbox::new(&mut ticked, "Check with spekinfo"))
            .on_hover_text(
                "After the rip, measure the dynamic range and look for fake lossless music. \
                 The results are added to info.txt",
            );
        if let Err(why) = spekinfo {
            ui.small(why);
        } else if !is_flac {
            answer.on_disabled_hover_text("Only FLAC files can be checked");
        }
        if usable {
            self.wants_check = ticked;
        }
        ui.add_space(4.0);
    }

    /// The titles of the disc side by side. Many of them scroll, so that the bar stays low.
    fn titles(&mut self, ui: &mut Ui) {
        let idle = self.is_idle();
        let Some(album) = &mut self.album else { return };
        let titles = &album.disc.titles;
        let shown: Vec<usize> = (0..titles.len())
            .filter(|&i| album.show_minor || !titles[i].is_minor() || i == album.title)
            .collect();
        let minor = titles.iter().filter(|t| t.is_minor()).count();
        let gaps = 8.0 * shown.len() as f32;
        let link = if minor > 0 { 170.0 } else { 0.0 };
        let width = (ui.available_width() - gaps - link) / shown.len().max(1) as f32;
        let mut selected = album.title;
        ui.add_enabled_ui(idle, |ui| {
            ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    for i in shown {
                        let title = &titles[i];
                        let tracks = title.tracks();
                        let plural = if tracks == 1 { "track" } else { "tracks" };
                        let card = Card {
                            name: format!("{}, {tracks} {plural}", clock(title.duration())),
                            detail: title.kind.label(),
                            note: String::new(),
                            is_chosen: i == album.title,
                            // It can still be looked at.
                            is_dim: title.audio.iter().all(|a| a.action().is_err()),
                        };
                        if card.show(ui, width.clamp(155.0, 230.0)).clicked() {
                            selected = i;
                        }
                    }
                    if minor > 0 {
                        let text = if album.show_minor {
                            "Hide short titles".into()
                        } else {
                            format!("Show short titles ({minor})")
                        };
                        if ui.link(text).clicked() {
                            album.show_minor = !album.show_minor;
                        }
                    }
                });
            });
        });
        if selected != album.title {
            album.select_title(selected);
        }
    }

    fn audio(&mut self, ui: &mut Ui) {
        let idle = self.is_idle();
        if self.album.is_some() && self.spekinfo.is_some() {
            Panel::bottom("check")
                .frame(Frame::NONE)
                .show(ui, |ui| self.check_box(ui));
        }
        let Some(album) = &mut self.album else { return };
        ui.weak("Audio");
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, audio) in album.disc.titles[album.title].audio.iter().enumerate() {
                let action = audio.action();
                let card = Card {
                    is_chosen: album.audio == Some(i),
                    ..audio_card(audio)
                };
                ui.add_enabled_ui(idle && action.is_ok(), |ui| {
                    let mut answer = card.show(ui, ui.available_width());
                    if audio.from_atmos {
                        answer = answer.on_hover_text(
                            "The stereo version inside the Atmos track. It has all channels but \
                             the subwoofer, folded together by a fixed recipe",
                        );
                    }
                    if answer.clicked() {
                        album.audio = Some(i);
                    }
                });
            }
        });
    }

    fn tracks(&mut self, ui: &mut Ui) {
        let idle = self.is_idle();
        let Some(album) = &mut self.album else {
            ui.centered_and_justified(|ui| {
                ui.label("Open a Blu-ray, DVD or DVD-Audio image or folder, or an MKV file. You can also drop it here.")
            });
            return;
        };
        let mut wants_cover = false;
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal(|ui| {
                wants_cover = cover_button(ui, album);
                let width = ui.available_width() - 2.0 * ui.spacing().item_spacing.x;
                for (name, value, part) in [
                    ("Artist", &mut album.artist, 0.42),
                    ("Album", &mut album.name, 0.42),
                    ("Year", &mut album.date, 0.16),
                ] {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let label = ui.weak(name);
                        let edit = TextEdit::singleline(value).margin(Margin::symmetric(8, 6));
                        ui.add_sized([width * part, 0.0], edit)
                            .labelled_by(label.id);
                    });
                }
            });
            ui.add_space(6.0);
            ui.weak("Click a name to change it. Paste a list to fill it and the tracks below.");

            let points = album.title().points.clone();
            self.focused_track = None;
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                for (i, name) in album.tracks.iter_mut().enumerate() {
                    if track_row(ui, i, name, points[i + 1] - points[i]) {
                        self.focused_track = Some(i);
                    }
                }
            });
        });
        if wants_cover {
            self.pick_cover();
        }
    }

    /// The full story of a rip that needs more than a line.
    fn remarks(&self, ui: &mut Ui) {
        let Some(report) = self.report.as_ref().filter(|r| r.needs_room()) else {
            return;
        };
        let mut text = RichText::new(&report.text);
        if report.is_problem {
            text = text.color(ui.visuals().error_fg_color);
        }
        ScrollArea::vertical()
            .max_height(120.0)
            .show(ui, |ui| ui.label(text));
    }

    /// Where the files go at the left, what happens and the version at the right.
    fn status(&self, ui: &mut Ui) {
        let saved = self.report.as_ref().filter(|r| r.folder.is_dir());
        let (what, folder) = match (&self.rip, saved) {
            (Some(rip), _) => ("Saving to", rip.folder.clone()),
            (None, Some(report)) => ("Saved in", report.folder.clone()),
            (None, None) => ("Output folder:", self.output.clone()),
        };
        let place = format!("{what} {}", folder.display());
        Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                let place = ui.label(place);
                if self.rip.is_none() && saved.is_none() {
                    place.on_hover_text("You can choose another one when you start a rip");
                }
            },
            |ui| {
                // This side is filled from the right.
                ui.weak(concat!("v", env!("CARGO_PKG_VERSION")));
                ui.separator();
                if let Some(rip) = &self.rip {
                    let count = self.album.as_ref().map_or(0, |a| a.tracks.len());
                    let progress = match rip.checked.or(rip.measured) {
                        Some(checked) => checked as f32 / count.max(1) as f32,
                        None => rip.progress,
                    };
                    let text = match rip.action {
                        _ if rip.cancel.load(Ordering::Relaxed) => "Stopping…".into(),
                        _ if let Some(checked) = rip.checked => {
                            format!("Checked {checked} of {count}")
                        }
                        _ if let Some(measured) = rip.measured => {
                            format!("Loudness {measured} of {count}")
                        }
                        Action::Flac => format!("Track {} of {count}", (rip.done + 1).min(count)),
                        Action::Copy => format!("{:.0} %", rip.progress * 100.0),
                    };
                    ui.add(ProgressBar::new(progress).desired_width(220.0).text(text))
                        .accessible_name("Progress");
                } else if self.opening {
                    ui.label("Reading the disc…");
                    ui.spinner();
                } else if let Some(report) = &self.report {
                    if report.needs_room() {
                        ui.label("See the message above");
                    } else {
                        ui.label(&report.text);
                    }
                } else {
                    ui.weak(if self.album.is_some() {
                        "Ready"
                    } else {
                        "No disc"
                    });
                }
            },
        );
    }

    /// Asks which audio tracks go into the video.
    fn video_dialog(&mut self, ctx: &Context) {
        let (Some(Dialog::Video(chosen)), Some(album)) = (&mut self.dialog, &self.album) else {
            return;
        };
        let title = album.title();
        let modal = Modal::new(Id::unique("video")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading("Save video");
            let picture = title.video.as_ref().map_or("", |v| v.text.as_str());
            let subtitles = match title.subtitles.len() {
                0 => String::new(),
                1 => ", 1 subtitle".into(),
                n => format!(", {n} subtitles"),
            };
            ui.label(format!("{picture}{subtitles}"));
            ui.label("Choose the audio:");
            for i in title.video_audio() {
                let [codec, layout, rate, bits, lang] = title.audio[i].facts();
                let facts = [layout, codec, rate, bits, lang];
                let facts: Vec<&str> = facts
                    .iter()
                    .map(String::as_str)
                    .filter(|f| !f.is_empty())
                    .collect();
                let mut ticked = chosen.contains(&i);
                if ui.checkbox(&mut ticked, facts.join(", ")).changed() {
                    chosen.retain(|c| *c != i);
                    if ticked {
                        chosen.push(i);
                        chosen.sort_unstable();
                    }
                }
            }
            ui.weak(
                "Everything stays as it is on the disc. Only LPCM becomes FLAC, without any loss. \
                 A concert on Blu-ray can need 30 GB or more.",
            );
            ui.add_space(8.0);
            let mut answer = None;
            Sides::new().show(
                ui,
                |_| {},
                |ui| {
                    let save = Button::new("Choose a folder…").selected(true);
                    let save = ui.add_enabled(!chosen.is_empty(), save);
                    let cancel = ui.button("Cancel");
                    let enter = !cancel.has_focus()
                        && !chosen.is_empty()
                        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
                    if save.clicked() || enter {
                        answer = Some(true);
                    } else if cancel.clicked() {
                        answer = Some(false);
                    }
                },
            );
            answer
        });
        let cancelled = modal.should_close().then_some(false);
        match modal.inner.or(cancelled) {
            Some(true) => {
                self.video = Some(std::mem::take(chosen));
                self.dialog = None;
                self.pick_output();
            }
            Some(false) => self.dialog = None,
            None => {}
        }
    }

    fn show_dialog(&mut self, ctx: &Context) {
        if matches!(self.dialog, Some(Dialog::Video(_))) {
            return self.video_dialog(ctx);
        }
        let Some(dialog) = &self.dialog else { return };
        // The first answer is for Escape, the last one for Enter.
        let (title, detail, answers): (_, _, &[_]) = match dialog {
            Dialog::Problem(problem) => (
                "That did not work",
                problem.as_str(),
                &[("Close", Answer::Stay)],
            ),
            // Has a function of its own.
            Dialog::Video(_) => return,
            Dialog::StopRip => (
                "Stop ripping?",
                "Finished tracks are kept.",
                &[
                    ("Stop and quit", Answer::StopAndQuit),
                    ("Keep ripping", Answer::Stay),
                ],
            ),
        };
        let modal = Modal::new(Id::unique("dialog")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading(title);
            ui.label(detail);
            ui.add_space(8.0);
            let (mut chosen, mut focused) = (None, false);
            Sides::new().show(
                ui,
                |_| {},
                |ui| {
                    // Right to left: the default answer is outermost.
                    for (i, (label, answer)) in answers.iter().enumerate().rev() {
                        let is_default = i + 1 == answers.len();
                        let button = ui.add(Button::new(*label).selected(is_default));
                        focused |= button.has_focus();
                        if button.clicked() {
                            chosen = Some(*answer);
                        }
                    }
                },
            );
            // Enter on a button that was reached with Tab presses that one.
            if !focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                chosen = answers.last().map(|(_, answer)| *answer);
            }
            chosen
        });
        let cancelled = modal.should_close().then_some(Answer::Stay);
        if let Some(answer) = modal.inner.or(cancelled) {
            self.answer(answer);
        }
    }
}

impl eframe::App for App {
    /// Also called while the window is hidden. Nothing may be drawn here.
    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.receive();
        let wants_to_close = ctx.input(|i| i.viewport().close_requested());
        if wants_to_close && self.rip.is_some() && !self.closing {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if !self.quit_after_rip {
                self.dialog = Some(Dialog::StopRip);
            }
        }
        if self.is_idle() {
            let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned()));
            match dropped {
                Some(path) if self.album.is_some() && cover::is_picture(&path) => {
                    self.start(move |outbox| {
                        outbox.send(Message::CoverPicked(Some(Cover::read(&path))));
                    });
                }
                Some(path) => self.open(path),
                None => {}
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.is_idle() {
            self.paste_names(&ctx);
        }
        Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        let frame = |x, y| Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(x, y));
        let (bar, side) = (frame(14, 10), frame(14, 12));
        let status = frame(14, 5);
        Panel::bottom("status")
            .frame(status)
            .show(ui, |ui| self.status(ui));
        if self.report.as_ref().is_some_and(Report::needs_room) {
            Panel::bottom("remarks")
                .frame(bar)
                .show(ui, |ui| self.remarks(ui));
        }
        if self.album.is_some() {
            Panel::top("titles")
                .frame(bar)
                .show(ui, |ui| self.titles(ui));
            Panel::left("audio")
                .frame(side)
                .resizable(false)
                .exact_size(320.0)
                .show(ui, |ui| self.audio(ui));
        }
        CentralPanel::default()
            .frame(side)
            .show(ui, |ui| self.tracks(ui));
        self.show_dialog(&ctx);
    }
}

/// Sends to the window and wakes it.
struct Outbox(Sender<Message>, Context);

impl Outbox {
    fn send(&self, message: Message) {
        // Fails only when the window is gone, and then nobody needs the message.
        let _ = self.0.send(message);
        self.1.request_repaint();
    }
}

/// A toolbar button: an icon with its name below. True when it was clicked.
fn tool(ui: &mut Ui, enabled: bool, image: &str, name: &str, tip: &str) -> bool {
    let mut text = LayoutJob {
        halign: Align::Center,
        ..LayoutJob::default()
    };
    // The placeholder colour lets the button choose: normal, disabled or under the mouse.
    let part = |size| TextFormat::simple(FontId::proportional(size), Color32::PLACEHOLDER);
    text.append(image, 0.0, part(24.0));
    text.append(&format!("\n{name}"), 0.0, part(12.0));
    let button = Button::new(text)
        .frame_when_inactive(false)
        .min_size(vec2(84.0, 48.0));
    let response = ui.add_enabled(enabled, button).on_hover_text(tip);
    response.accessible_name(name).clicked()
}

/// The cover. A click asks for another one or removes it. True if the user wants to choose.
fn cover_button(ui: &mut Ui, album: &mut Album) -> bool {
    let (rect, button) = ui.allocate_exact_size(vec2(54.0, 54.0), Sense::click());
    let enabled = ui.is_enabled();
    let name = if album.cover.is_some() {
        "Cover"
    } else {
        "Add a cover"
    };
    button.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, name));
    let visuals = ui.style().interact(&button);
    ui.painter()
        .rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    if let Some(cover) = &album.cover {
        let texture = album.texture.get_or_insert_with(|| {
            let size = [cover::THUMB; 2];
            let image = ColorImage::from_rgba_unmultiplied(size, &cover.thumb);
            ui.ctx()
                .load_texture("cover", image, TextureOptions::LINEAR)
        });
        let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let tint = Color32::from_white_alpha(if enabled { 255 } else { 110 });
        ui.painter().image(texture.id(), rect, whole, tint);
    } else {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            icon::IMAGE,
            FontId::proportional(24.0),
            visuals.fg_stroke.color,
        );
    }
    if button.hovered() || button.has_focus() {
        ui.painter()
            .rect_stroke(rect, 4.0, visuals.fg_stroke, StrokeKind::Inside);
    }
    if album.cover.is_none() {
        return button
            .on_hover_text("Choose a cover, or drop a picture on the window")
            .clicked();
    }
    let mut wants_other = false;
    Popup::menu(&button).show(|ui| {
        wants_other = ui.button("Choose another cover…").clicked();
        if ui.button("Remove the cover").clicked() {
            album.set_cover(None);
        }
    });
    if let Some(texture) = &album.texture {
        button.on_hover_ui(|ui| {
            ui.image((texture.id(), vec2(cover::THUMB as f32, cover::THUMB as f32)));
        });
    }
    wants_other
}

/// Something to choose: a title or an audio track.
struct Card {
    name: String,
    detail: String,
    /// At the right.
    note: String,
    is_chosen: bool,
    is_dim: bool,
}

impl Card {
    fn show(&self, ui: &mut Ui, width: f32) -> Response {
        let (rect, response) = ui.allocate_exact_size(vec2(width, 54.0), Sense::click());
        let enabled = ui.is_enabled();
        response.widget_info(|| {
            let name = [&self.name, &self.detail, &self.note];
            let name: Vec<&str> = name.iter().map(|t| t.as_str()).collect();
            WidgetInfo::selected(
                Role::RadioButton,
                enabled,
                self.is_chosen,
                name.join(", ").trim_end_matches(", "),
            )
        });
        let visuals = ui.visuals();
        let accent = visuals.hyperlink_color;
        let normal = visuals.widgets.noninteractive.bg_stroke.color;
        let is_hot = enabled && (response.hovered() || response.has_focus());
        let (fill, line) = match (self.is_chosen, is_hot) {
            (true, _) => (
                visuals.panel_fill.lerp_to_gamma(accent, 0.2),
                Stroke::new(2.0, accent),
            ),
            (false, true) => (
                visuals.panel_fill.lerp_to_gamma(visuals.text_color(), 0.15),
                Stroke::new(1.0, visuals.text_color()),
            ),
            (false, false) => (visuals.faint_bg_color, Stroke::new(1.0, normal)),
        };
        let fade = if self.is_dim { 0.6 } else { 1.0 };
        let strong = visuals.strong_text_color().gamma_multiply(fade);
        let weak = visuals.weak_text_color().gamma_multiply(fade);
        let note = if self.is_chosen { accent } else { weak };
        ui.painter().rect(rect, 6.0, fill, line, StrokeKind::Inside);

        let inner = rect.shrink2(vec2(12.0, 8.0));
        // Long texts end with "…" instead of leaving the card.
        let write = |text: &str, size: f32, color: Color32, width: f32| {
            let text = WidgetText::from(RichText::new(text).size(size).color(color));
            text.into_galley(ui, Some(TextWrapMode::Truncate), width, TextStyle::Body)
        };
        let note = write(&self.note, 13.0, note, inner.width());
        let room = inner.width() - note.size().x - 6.0;
        let at = Align2::RIGHT_CENTER.align_size_within_rect(note.size(), inner);
        ui.painter().galley(at.min, note, weak);
        let name = write(&self.name, 16.0, strong, room);
        ui.painter().galley(inner.left_top(), name, strong);
        let detail = write(&self.detail, 13.0, weak, room);
        let at = Align2::LEFT_BOTTOM.align_size_within_rect(detail.size(), inner);
        ui.painter().galley(at.min, detail, weak);
        response
    }
}

fn audio_card(audio: &Audio) -> Card {
    let [codec, layout, rate, bits, lang] = audio.facts();
    let join = |facts: &[String], by: &str| {
        let known: Vec<&str> = facts
            .iter()
            .map(String::as_str)
            .filter(|f| !f.is_empty())
            .collect();
        known.join(by)
    };
    let layout = if layout == "stereo" {
        "Stereo".into()
    } else {
        layout
    };
    let note = match audio.action() {
        Ok(Action::Flac) => "FLAC",
        Ok(Action::Copy) if audio.is_lossless => "Untouched copy",
        Ok(Action::Copy) => "Copy, lossy",
        Err(why) => why,
    };
    Card {
        name: join(&[layout, rate], "  "),
        detail: join(&[codec, bits, lang], ", "),
        note: note.into(),
        is_chosen: false,
        is_dim: audio.action().is_err(),
    }
}

/// Number, name and length. True if the name has the keyboard focus.
fn track_row(ui: &mut Ui, index: usize, name: &mut String, length: u64) -> bool {
    let (rect, row) = ui.allocate_exact_size(vec2(ui.available_width(), 31.0), Sense::hover());
    let visuals = ui.visuals();
    let (text, weak) = (visuals.text_color(), visuals.weak_text_color());
    if row.contains_pointer() && ui.is_enabled() {
        ui.painter()
            .rect_filled(rect, 5.0, text.gamma_multiply(0.12));
    } else if index.is_multiple_of(2) {
        ui.painter().rect_filled(rect, 5.0, visuals.faint_bg_color);
    }
    let font = TextStyle::Body.resolve(ui.style());
    let number = rect.left_center() + vec2(30.0, 0.0);
    ui.painter()
        .text(number, Align2::RIGHT_CENTER, index + 1, font.clone(), weak);
    let end = rect.right_center() - vec2(12.0, 0.0);
    ui.painter()
        .text(end, Align2::RIGHT_CENTER, clock(length), font, weak);

    let mut field = rect.shrink2(vec2(0.0, 2.0));
    field.min.x += 40.0;
    field.max.x -= 76.0;
    let edit = TextEdit::singleline(name)
        .id_salt(("track", index))
        .hint_text(format!("Track {:02}", index + 1))
        .frame(Frame::NONE)
        .align(Align2::LEFT_CENTER)
        .margin(Margin::symmetric(8, 3));
    let edit = ui.put(field, edit);
    let has_focus = edit.has_focus();
    if has_focus {
        let line = Stroke::new(1.0, ui.visuals().hyperlink_color);
        ui.painter()
            .rect_stroke(field, 4.0, line, StrokeKind::Inside);
    }
    edit.accessible_name(format!("Name of track {}", index + 1));
    has_focus
}

/// Removes a track number in front: "3. Roxanne", "03 - Roxanne", "3\tRoxanne".
fn clean_name(line: &str) -> &str {
    let line = line.trim();
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == line.len() {
        return line;
    }
    let after = [". ", ") ", " - ", ".\t", "\t"];
    match after.iter().find_map(|mark| rest.strip_prefix(mark)) {
        Some(name) if !name.trim().is_empty() => name.trim(),
        _ => line,
    }
}

/// The desktop's music folder, else the home folder.
fn music_folder() -> PathBuf {
    let home = std::env::home_dir().unwrap_or_default();
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("user-dirs.dirs");
    let text = std::fs::read_to_string(config).unwrap_or_default();
    parse_music_folder(&text, &home).unwrap_or(home)
}

fn parse_music_folder(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("XDG_MUSIC_DIR="))?
        .trim_matches('"');
    Some(match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    })
}

fn show_folder(folder: &Path) {
    let child = Command::new("xdg-open")
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        // Only to clean up after it. Its result does not matter.
        std::thread::spawn(move || child.wait());
    }
}
