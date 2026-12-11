//! egui GUI front-end. All heavy work runs on worker threads with their
//! own tokio runtimes and reports back through an mpsc channel; the
//! download engine itself lives in `core` and is shared with the CLI.

use crate::core::{self, JobEvent, JobOutcome, JobParams, MuxMode, PageListing, StreamInfo};
use crate::downloader::human_bytes;
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MuxChoice {
    Native,
    Ffmpeg,
    Never,
}

impl MuxChoice {
    fn to_core(self) -> MuxMode {
        match self {
            MuxChoice::Native => MuxMode::Native,
            MuxChoice::Ffmpeg => MuxMode::Ffmpeg,
            MuxChoice::Never => MuxMode::Never,
        }
    }
}

enum GuiMsg {
    Log(String),
    Progress { done: u64, total: u64, bytes: u64 },
    Listing(Result<PageListing, String>),
    StreamInfo(Result<StreamInfo, String>, u64),
    DownloadDone(Result<JobOutcome, String>),
}

pub fn launch(prefill_url: String) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 640.0])
            .with_min_inner_size([660.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "lookmovie-dl",
        options,
        Box::new(move |_cc| Ok(Box::new(GuiApp::new(prefill_url)))),
    )
    .map_err(|e| e.to_string())
}

fn with_runtime<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, anyhow::Error>>,
{
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(fut).map_err(|e| format!("{e:#}"))
}

struct GuiApp {
    url: String,
    listing: Option<PageListing>,
    selected_season: u32,
    selected_episode: u32,
    streams_text: String,
    quality: String,
    subtitle_lang: String,
    output_dir: String,
    mux_choice: MuxChoice,
    ffmpeg_found: bool,
    concurrency: u32,
    keep_segments: bool,
    logs: Vec<String>,
    progress_fract: f32,
    progress_label: String,
    loading: bool,
    downloading: bool,
    auto_loaded: bool,
    generation: u64,
    tx: Sender<GuiMsg>,
    rx: Receiver<GuiMsg>,
}

impl GuiApp {
    fn new(prefill_url: String) -> Self {
        let (tx, rx) = channel();
        let ffmpeg_found = crate::mux::find_ffmpeg(None).is_some();
        Self {
            url: prefill_url,
            listing: None,
            selected_season: 1,
            selected_episode: 1,
            streams_text: String::new(),
            quality: "highest".to_string(),
            subtitle_lang: "ar".to_string(),
            output_dir: ".".to_string(),
            mux_choice: MuxChoice::Native,
            ffmpeg_found,
            concurrency: 12,
            keep_segments: false,
            logs: Vec::new(),
            progress_fract: 0.0,
            progress_label: String::new(),
            loading: false,
            downloading: false,
            auto_loaded: false,
            generation: 0,
            tx,
            rx,
        }
    }

    fn seasons(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .listing
            .as_ref()
            .map(|l| l.episodes.iter().map(|e| e.season).collect())
            .unwrap_or_default();
        v.sort();
        v.dedup();
        v
    }

    fn episodes_of_season(&self, season: u32) -> Vec<crate::site::EpisodeMeta> {
        let mut eps: Vec<_> = self
            .listing
            .as_ref()
            .map(|l| {
                l.episodes
                    .iter()
                    .filter(|e| e.season == season)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        eps.sort_by_key(|e| e.episode);
        eps
    }

    fn push_log(&mut self, line: String) {
        self.logs.push(line);
        if self.logs.len() > 400 {
            let excess = self.logs.len() - 400;
            self.logs.drain(0..excess);
        }
    }

    fn start_listing(&mut self) {
        if self.loading || self.downloading {
            return;
        }
        let url = self.url.trim().to_string();
        if url.is_empty() {
            return;
        }
        self.loading = true;
        self.listing = None;
        self.streams_text.clear();
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        self.push_log(format!("Loading {url} ..."));
        std::thread::spawn(move || {
            let listing = with_runtime(core::fetch_page_listing(&url, 5, 180));
            let (initial, is_movie, is_direct) = match &listing {
                Ok(l) => (
                    (l.initial_season, l.initial_episode),
                    l.is_movie,
                    l.is_direct,
                ),
                Err(_) => ((None, None), false, false),
            };
            let _ = tx.send(GuiMsg::Listing(listing));
            if !is_direct {
                let info =
                    with_runtime(core::fetch_stream_info(&url, initial.0, initial.1, 5, 180));
                let _ = tx.send(GuiMsg::StreamInfo(info, generation));
            }
            let _ = is_movie;
        });
    }

    fn start_stream_info(&mut self) {
        if self.loading || self.downloading {
            return;
        }
        let url = self.url.trim().to_string();
        if url.is_empty() {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let (season, episode) = (self.selected_season, self.selected_episode);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let info = with_runtime(core::fetch_stream_info(
                &url,
                Some(season),
                Some(episode),
                5,
                180,
            ));
            let _ = tx.send(GuiMsg::StreamInfo(info, generation));
        });
    }

    fn start_download(&mut self) {
        if self.downloading || self.loading {
            return;
        }
        let url = self.url.trim().to_string();
        if url.is_empty() {
            return;
        }
        let has_episodes = self
            .listing
            .as_ref()
            .map(|l| !l.episodes.is_empty())
            .unwrap_or(false);
        let params = JobParams {
            url,
            season: has_episodes.then_some(self.selected_season),
            episode: has_episodes.then_some(self.selected_episode),
            quality: if self.quality == "highest" {
                None
            } else {
                Some(self.quality.clone())
            },
            output: None,
            output_dir: {
                let dir = self.output_dir.trim();
                if dir.is_empty() {
                    Some(PathBuf::from("."))
                } else {
                    Some(PathBuf::from(dir))
                }
            },
            concurrency: self.concurrency.max(1) as usize,
            retries: 5,
            timeout_secs: 180,
            subtitle_lang: self.subtitle_lang.clone(),
            mux: self.mux_choice.to_core(),
            ffmpeg: None,
            keep_segments: self.keep_segments,
            max_segments: None,
        };
        self.downloading = true;
        self.progress_fract = 0.0;
        self.progress_label = "starting...".to_string();
        self.push_log("Starting download...".to_string());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let tx_sink = tx.clone();
            let sink: core::JobSink = Arc::new(move |ev| {
                let msg = match ev {
                    JobEvent::Log(m) => Some(GuiMsg::Log(m)),
                    JobEvent::Progress { done, total, bytes } => {
                        Some(GuiMsg::Progress { done, total, bytes })
                    }
                };
                if let Some(m) = msg {
                    let _ = tx_sink.send(m);
                }
            });
            let result = with_runtime(core::run_job(params, sink));
            let _ = tx.send(GuiMsg::DownloadDone(result));
        });
    }

    fn poll_events(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                GuiMsg::Log(line) => self.push_log(line),
                GuiMsg::Progress { done, total, bytes } => {
                    self.progress_fract = if total > 0 {
                        (done as f32 / total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    self.progress_label = format!(
                        "{done}/{total} segments · {} downloaded",
                        human_bytes(bytes)
                    );
                }
                GuiMsg::Listing(Ok(listing)) => {
                    self.loading = false;
                    if let (Some(s), Some(e)) = (listing.initial_season, listing.initial_episode) {
                        self.selected_season = s;
                        self.selected_episode = e;
                    }
                    let title = listing.title.clone();
                    let count = listing.episodes.len();
                    let kind = if listing.is_direct {
                        "direct HLS stream"
                    } else if listing.is_movie {
                        "movie"
                    } else {
                        "TV show"
                    };
                    self.push_log(format!("Loaded {kind}: {title} ({count} episodes)"));
                    self.listing = Some(listing);
                }
                GuiMsg::Listing(Err(e)) => {
                    self.loading = false;
                    self.push_log(format!("Load failed: {e}"));
                }
                GuiMsg::StreamInfo(Ok(info), generation) => {
                    if generation != self.generation {
                        continue;
                    }
                    let mut text = String::new();
                    for (label, available, _url) in &info.streams {
                        if *available {
                            text.push_str(&format!("{label}  available\n"));
                        } else {
                            text.push_str(&format!("{label}  Premium (unavailable for guests)\n"));
                        }
                    }
                    if !info.subtitle_langs.is_empty() {
                        text.push_str(&format!("Subtitles: {}", info.subtitle_langs.join(", ")));
                    }
                    self.streams_text = text;
                }
                GuiMsg::StreamInfo(Err(e), generation) => {
                    if generation == self.generation {
                        self.streams_text = format!("Quality check failed: {e}");
                    }
                }
                GuiMsg::DownloadDone(Ok(outcome)) => {
                    self.downloading = false;
                    self.progress_fract = 1.0;
                    self.push_log(format!(
                        "Finished: {} ({}, {} segments)",
                        outcome.path.display(),
                        human_bytes(outcome.size),
                        outcome.segments
                    ));
                    if let Some(sub) = &outcome.subtitle {
                        self.push_log(format!("Subtitle: {}", sub.display()));
                    }
                }
                GuiMsg::DownloadDone(Err(e)) => {
                    self.downloading = false;
                    self.push_log(format!("Download failed: {e}"));
                    self.push_log(
                        "Tip: re-run the same download to resume from downloaded segments."
                            .to_string(),
                    );
                }
            }
        }
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();

        if !self.auto_loaded {
            self.auto_loaded = true;
            if !self.url.trim().is_empty() {
                self.start_listing();
            }
        }
        if self.loading || self.downloading {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("lookmovie-dl");
            ui.label("Download movies & TV shows from lookmovie2.to");
            ui.add_space(6.0);

            // URL row
            ui.horizontal(|ui| {
                ui.label("URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.url)
                        .hint_text("https://www.lookmovie2.to/shows/play/...#S4-E6-466173")
                        .desired_width(ui.available_width() - 90.0),
                );
                let load_enabled =
                    !self.loading && !self.downloading && !self.url.trim().is_empty();
                if ui
                    .add_enabled(load_enabled, egui::Button::new("Load"))
                    .clicked()
                {
                    self.start_listing();
                }
            });

            if let Some(listing) = self.listing.clone() {
                let year_suffix = listing
                    .year
                    .as_deref()
                    .map(|y| format!(" ({y})"))
                    .unwrap_or_default();
                ui.label(format!(
                    "{}{} — {}",
                    listing.title,
                    year_suffix,
                    if listing.is_direct {
                        "direct HLS stream"
                    } else if listing.is_movie {
                        "movie"
                    } else {
                        "TV show"
                    }
                ));

                if !listing.episodes.is_empty() {
                    let seasons = self.seasons();
                    let eps = self.episodes_of_season(self.selected_season);
                    let mut selection_changed = false;

                    ui.horizontal(|ui| {
                        let mut season = self.selected_season;
                        egui::ComboBox::from_label("Season")
                            .selected_text(format!("Season {}", self.selected_season))
                            .show_ui(ui, |ui| {
                                for s in &seasons {
                                    ui.selectable_value(&mut season, *s, format!("Season {s}"));
                                }
                            });
                        if season != self.selected_season {
                            self.selected_season = season;
                            if let Some(first) = self.episodes_of_season(season).first() {
                                self.selected_episode = first.episode;
                            }
                            selection_changed = true;
                        }

                        let current_label = eps
                            .iter()
                            .find(|e| e.episode == self.selected_episode)
                            .map(|e| {
                                format!(
                                    "Episode {}{}",
                                    e.episode,
                                    if e.title.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" — {}", e.title)
                                    }
                                )
                            })
                            .unwrap_or_else(|| format!("Episode {}", self.selected_episode));
                        let mut episode = self.selected_episode;
                        egui::ComboBox::from_label("Episode")
                            .selected_text(current_label)
                            .show_ui(ui, |ui| {
                                for ep in &eps {
                                    let label = format!(
                                        "E{}{}",
                                        ep.episode,
                                        if ep.title.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" — {}", ep.title)
                                        }
                                    );
                                    ui.selectable_value(&mut episode, ep.episode, label);
                                }
                            });
                        if episode != self.selected_episode {
                            self.selected_episode = episode;
                            selection_changed = true;
                        }
                    });

                    if selection_changed {
                        self.streams_text = "checking qualities...".to_string();
                        self.start_stream_info();
                    }
                }
            }

            if !self.streams_text.is_empty() {
                ui.add_space(4.0);
                ui.label("Qualities / subtitles:");
                ui.monospace(&self.streams_text);
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                egui::ComboBox::from_label("Quality")
                    .selected_text(if self.quality == "highest" {
                        "Highest available".to_string()
                    } else {
                        format!("{}p", self.quality)
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.quality,
                            "highest".to_string(),
                            "Highest available",
                        );
                        for q in ["360", "480", "720", "1080"] {
                            ui.selectable_value(&mut self.quality, q.to_string(), format!("{q}p"));
                        }
                    });

                egui::ComboBox::from_label("Subtitles")
                    .selected_text(match self.subtitle_lang.as_str() {
                        "ar" => "Arabic".to_string(),
                        "en" => "English".to_string(),
                        "fr" => "French".to_string(),
                        "es" => "Spanish".to_string(),
                        "de" => "German".to_string(),
                        _ => "None".to_string(),
                    })
                    .show_ui(ui, |ui| {
                        for (code, label) in [
                            ("ar", "Arabic"),
                            ("en", "English"),
                            ("fr", "French"),
                            ("es", "Spanish"),
                            ("de", "German"),
                            ("none", "None"),
                        ] {
                            ui.selectable_value(&mut self.subtitle_lang, code.to_string(), label);
                        }
                    });
            });

            ui.horizontal(|ui| {
                ui.label("Output folder:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.output_dir)
                        .desired_width(ui.available_width() - 90.0),
                );
                if ui.button("Browse...").clicked() {
                    let initial = PathBuf::from(self.output_dir.trim());
                    if let Some(folder) =
                        rfd::FileDialog::new().set_directory(initial).pick_folder()
                    {
                        self.output_dir = folder.to_string_lossy().into_owned();
                    }
                }
            });

            ui.add_space(4.0);
            ui.label("MP4 conversion:");
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut self.mux_choice,
                    MuxChoice::Native,
                    "Built-in muxer (MP4, no ffmpeg)",
                );
                let ffmpeg_label = if self.ffmpeg_found {
                    "MP4 via ffmpeg"
                } else {
                    "MP4 via ffmpeg (not found in PATH)"
                };
                ui.radio_value(&mut self.mux_choice, MuxChoice::Ffmpeg, ffmpeg_label);
                ui.radio_value(&mut self.mux_choice, MuxChoice::Never, "Keep .ts only");
            });

            ui.horizontal(|ui| {
                ui.add(egui::Slider::new(&mut self.concurrency, 1..=32).text("parallel segments"));
                ui.checkbox(&mut self.keep_segments, "keep segment parts");
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let can_download =
                    !self.downloading && !self.loading && !self.url.trim().is_empty();
                let btn = egui::Button::new("Download");
                if ui.add_enabled(can_download, btn).clicked() {
                    self.start_download();
                }
                if self.loading {
                    ui.spinner();
                    ui.label("loading page info...");
                } else if self.downloading {
                    ui.spinner();
                    ui.label("downloading...");
                }
            });

            if self.downloading || self.progress_fract > 0.0 {
                ui.add_space(4.0);
                ui.add(
                    egui::ProgressBar::new(self.progress_fract)
                        .desired_width(ui.available_width())
                        .text(&self.progress_label),
                );
            }

            ui.add_space(8.0);
            ui.label("Log:");
            egui::ScrollArea::vertical()
                .max_height(190.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.logs {
                        ui.monospace(line);
                    }
                });
        });
    }
}
