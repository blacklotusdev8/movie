//! Shared job engine for the CLI and the GUI.
//!
//! `run_job` performs a full download (page -> access API -> playlist ->
//! segments -> subtitle -> mux) and reports progress through a sink
//! callback, so front-ends are just thin wrappers around it.

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use reqwest::Url;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::downloader::{human_bytes, DownloadOptions, Downloader};
use crate::site::{EpisodeMeta, PageInfo, PageKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum MuxMode {
    /// MP4 via the built-in Rust muxer; ffmpeg fallback if that fails.
    Auto,
    /// MP4 via the built-in Rust muxer only (never needs ffmpeg).
    Native,
    /// MP4 via ffmpeg only (`always` kept as alias).
    #[value(alias = "always")]
    Ffmpeg,
    /// Never remux: keep .ts (or .mp4 for fMP4 sources).
    Never,
}

#[derive(Clone, Debug)]
pub struct JobParams {
    pub url: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub quality: Option<String>,
    pub output: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub concurrency: usize,
    pub retries: u32,
    pub timeout_secs: u64,
    pub subtitle_lang: String,
    pub mux: MuxMode,
    pub ffmpeg: Option<PathBuf>,
    pub keep_segments: bool,
    pub max_segments: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum JobEvent {
    Log(String),
    Progress { done: u64, total: u64, bytes: u64 },
}

pub type JobSink = Arc<dyn Fn(JobEvent) + Send + Sync>;

pub fn null_sink() -> JobSink {
    Arc::new(|_| {})
}

fn log(sink: &JobSink, msg: impl Into<String>) {
    sink(JobEvent::Log(msg.into()));
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub path: PathBuf,
    pub size: u64,
    pub segments: usize,
    pub subtitle: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PageListing {
    pub title: String,
    pub year: Option<String>,
    pub is_movie: bool,
    pub is_direct: bool,
    pub episodes: Vec<EpisodeMeta>,
    pub initial_season: Option<u32>,
    pub initial_episode: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub title: String,
    pub description: String,
    /// (label like "480p", available, url-or-empty)
    pub streams: Vec<(String, bool, String)>,
    pub subtitle_langs: Vec<String>,
}

pub fn build_downloader(timeout_secs: u64, retries: u32) -> Result<Downloader> {
    let timeout = Duration::from_secs(timeout_secs.max(10));
    let client = reqwest::Client::builder()
        .user_agent(crate::site::USER_AGENT)
        .cookie_store(true)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .context("building HTTP client")?;
    Ok(Downloader::new(client, timeout, retries))
}

fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim().trim_end_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        "video".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn parse_quality_height(q: Option<&str>) -> Option<u32> {
    q.and_then(|s| {
        let s = s.trim().to_lowercase();
        let s = s.trim_end_matches('p');
        if s.is_empty() || s == "highest" || s == "auto" {
            None
        } else {
            s.parse().ok()
        }
    })
}

fn generated_name(stem: &str, quality_label: &str, ext: &str) -> String {
    if quality_label.is_empty() || quality_label == "auto" {
        format!("{stem}.{ext}")
    } else {
        format!("{stem} [{quality_label}].{ext}")
    }
}

fn with_partial(p: &Path, ext: &str) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".to_string());
    p.with_file_name(format!("{stem}.partial.{ext}"))
}

fn format_duration(secs: f64) -> String {
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

fn strip_fragment(url: &Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    u.to_string()
}

/// Resolve an episode. Explicit season/episode arguments win over the URL
/// fragment (the GUI passes its combo selection this way), then the
/// fragment, then the first episode.
fn resolve_episode(
    page: &PageInfo,
    fragment: &Option<crate::site::EpisodeRef>,
    season_arg: Option<u32>,
    episode_arg: Option<u32>,
    sink: &JobSink,
) -> Result<(Option<EpisodeMeta>, u32, u32, String)> {
    if season_arg.is_some() || episode_arg.is_some() {
        let s = season_arg
            .or_else(|| fragment.as_ref().map(|f| f.season))
            .unwrap_or(1);
        let e = episode_arg
            .or_else(|| fragment.as_ref().map(|f| f.episode))
            .unwrap_or(1);
        return match page
            .episodes
            .iter()
            .find(|ep| ep.season == s && ep.episode == e)
        {
            Some(m) => Ok((Some(m.clone()), s, e, m.id_episode.clone())),
            None => {
                let mut seasons: Vec<u32> = page.episodes.iter().map(|ep| ep.season).collect();
                seasons.sort();
                seasons.dedup();
                bail!(
                    "no episode S{s}E{e} on this page (seasons available: {:?}); use the episode list to pick one",
                    seasons
                )
            }
        };
    }
    if let Some(f) = fragment {
        let meta = page
            .episodes
            .iter()
            .find(|e| e.id_episode == f.id_episode)
            .cloned();
        return Ok((meta, f.season, f.episode, f.id_episode.clone()));
    }
    match page.episodes.first() {
        Some(m) => {
            log(
                sink,
                format!(
                    "note: no episode selected, using S{}E{}",
                    m.season, m.episode
                ),
            );
            Ok((Some(m.clone()), m.season, m.episode, m.id_episode.clone()))
        }
        None => bail!("could not find any episodes on the page; pass --season/--episode or a #S..-E..-.. URL fragment"),
    }
}

/// Fetch only the play page: title/kind/episode list (+ initial selection
/// from the URL fragment when present). Used by `--list` and the GUI.
pub async fn fetch_page_listing(
    input: &str,
    retries: u32,
    timeout_secs: u64,
) -> Result<PageListing> {
    match crate::site::parse_input(input)? {
        crate::site::Input::Direct { .. } => Ok(PageListing {
            title: "Direct HLS stream".to_string(),
            year: None,
            is_movie: false,
            is_direct: true,
            episodes: Vec::new(),
            initial_season: None,
            initial_episode: None,
        }),
        crate::site::Input::Page { url, fragment } => {
            let downloader = build_downloader(timeout_secs, retries)?;
            let html = downloader
                .fetch_text(&url, "", false)
                .await
                .context("fetching play page")?;
            let page = crate::site::parse_page(&html, &url)?;
            let (initial_season, initial_episode) = match &fragment {
                Some(f) => (Some(f.season), Some(f.episode)),
                None => page
                    .episodes
                    .first()
                    .map(|e| (Some(e.season), Some(e.episode)))
                    .unwrap_or((None, None)),
            };
            Ok(PageListing {
                title: page.title,
                year: page.year,
                is_movie: page.kind == PageKind::Movie,
                is_direct: false,
                episodes: page.episodes,
                initial_season,
                initial_episode,
            })
        }
    }
}

/// Fetch streams/subtitles for one episode (or the movie at the URL).
pub async fn fetch_stream_info(
    input: &str,
    season: Option<u32>,
    episode: Option<u32>,
    retries: u32,
    timeout_secs: u64,
) -> Result<StreamInfo> {
    let (url, fragment) = match crate::site::parse_input(input)? {
        crate::site::Input::Direct { .. } => {
            bail!("a direct .m3u8 URL has no access API; use the playlist itself")
        }
        crate::site::Input::Page { url, fragment } => (url, fragment),
    };
    let downloader = build_downloader(timeout_secs, retries)?;
    let html = downloader
        .fetch_text(&url, "", false)
        .await
        .context("fetching play page")?;
    let page = crate::site::parse_page(&html, &url)?;
    let sink = null_sink();

    let (description, access) = match page.kind {
        PageKind::Show => {
            let (_, s, e, id) = resolve_episode(&page, &fragment, season, episode, &sink)?;
            let access = crate::site::fetch_access(&downloader, &page, Some(&id)).await?;
            (format!("S{s}E{e} (episode {id})"), access)
        }
        PageKind::Movie => {
            let access = crate::site::fetch_access(&downloader, &page, None).await?;
            ("movie".to_string(), access)
        }
    };

    let mut streams: Vec<(String, bool, String)> = Vec::new();
    if let Some(map) = &access.streams {
        let mut entries: Vec<(&String, &Option<String>)> = map.iter().collect();
        entries.sort_by_key(|(k, _)| k.trim_end_matches('p').parse::<u32>().unwrap_or(0));
        for (q, u) in entries {
            let label = if q.ends_with('p') {
                q.clone()
            } else {
                format!("{q}p")
            };
            match u {
                Some(url) if !url.is_empty() => streams.push((label, true, url.clone())),
                _ => streams.push((label, false, String::new())),
            }
        }
    }

    let mut subtitle_langs: Vec<String> = Vec::new();
    if let Some(subs) = &access.subtitles {
        for s in subs {
            if !s.language.is_empty() && !subtitle_langs.contains(&s.language) {
                subtitle_langs.push(s.language.clone());
            }
        }
    }

    Ok(StreamInfo {
        title: page.title,
        description,
        streams,
        subtitle_langs,
    })
}

struct Target {
    playlist_url: Url,
    referer: String,
    stem: String,
    quality_label: String,
    requested_height: Option<u32>,
    subtitle: Option<(String, Url)>,
}

/// Run a complete download job, reporting progress through `sink`.
pub async fn run_job(params: JobParams, sink: JobSink) -> Result<JobOutcome> {
    let downloader = build_downloader(params.timeout_secs, params.retries)?;
    let requested_height = parse_quality_height(params.quality.as_deref());

    let target: Target = match crate::site::parse_input(&params.url)? {
        crate::site::Input::Direct { url } => {
            let referer = format!("{}/", url.origin().ascii_serialization());
            Target {
                playlist_url: url,
                referer,
                stem: "video".to_string(),
                quality_label: params.quality.clone().unwrap_or_else(|| "auto".to_string()),
                requested_height,
                subtitle: None,
            }
        }
        crate::site::Input::Page { url, fragment } => {
            log(&sink, format!("Fetching page {} ...", strip_fragment(&url)));
            let html = downloader
                .fetch_text(&url, "", false)
                .await
                .context("fetching play page")?;
            let page = crate::site::parse_page(&html, &url)?;
            log(
                &sink,
                format!(
                    "page: {:?} \"{}\" hash={} expires={}",
                    page.kind,
                    page.title,
                    &page.hash[..page.hash.len().min(10)],
                    page.expires
                ),
            );

            match page.kind {
                PageKind::Show => {
                    let (meta, season_no, episode_no, id_episode) =
                        resolve_episode(&page, &fragment, params.season, params.episode, &sink)?;
                    let access =
                        crate::site::fetch_access(&downloader, &page, Some(&id_episode)).await?;
                    let (quality_label, playlist_url) =
                        crate::site::select_stream(&access, params.quality.as_deref())?;
                    let subtitle =
                        crate::site::pick_subtitle(&access, &page.origin, &params.subtitle_lang);
                    let mut stem = format!(
                        "{} S{:02}E{:02}",
                        sanitize(&page.title),
                        season_no,
                        episode_no
                    );
                    if let Some(m) = &meta {
                        if !m.title.trim().is_empty() {
                            stem.push_str(&format!(" {}", sanitize(&m.title)));
                        }
                    }
                    Target {
                        playlist_url,
                        referer: page.page_url.clone(),
                        stem,
                        quality_label,
                        requested_height,
                        subtitle,
                    }
                }
                PageKind::Movie => {
                    if params.season.is_some() || params.episode.is_some() {
                        log(&sink, "note: season/episode ignored for a movie page");
                    }
                    let access = crate::site::fetch_access(&downloader, &page, None).await?;
                    let (quality_label, playlist_url) =
                        crate::site::select_stream(&access, params.quality.as_deref())?;
                    let subtitle =
                        crate::site::pick_subtitle(&access, &page.origin, &params.subtitle_lang);
                    let stem = match &page.year {
                        Some(y) if !y.is_empty() => {
                            format!("{} ({})", sanitize(&page.title), sanitize(y))
                        }
                        _ => sanitize(&page.title),
                    };
                    Target {
                        playlist_url,
                        referer: page.page_url.clone(),
                        stem,
                        quality_label,
                        requested_height,
                        subtitle,
                    }
                }
            }
        }
    };

    log(
        &sink,
        format!("Fetching playlist {} ...", target.playlist_url),
    );
    let playlist = crate::hls::fetch_playlist(
        &downloader,
        &target.playlist_url,
        &target.referer,
        target.requested_height,
    )
    .await
    .context("fetching HLS playlist")?;

    let partial = params.max_segments.is_some();
    let quality_label = playlist
        .selected_resolution
        .map(|(_, h)| format!("{h}p"))
        .unwrap_or_else(|| target.quality_label.clone());
    log(
        &sink,
        format!(
            "Playlist: {} segments, duration {}, quality {}{}",
            playlist.segments.len(),
            format_duration(playlist.total_duration),
            quality_label,
            if playlist.is_fmp4 { " (fMP4)" } else { "" }
        ),
    );
    if partial {
        log(
            &sink,
            "note: --max-segments set, downloading a partial file only",
        );
    }

    let source_ext = if playlist.is_fmp4 { "mp4" } else { "ts" };

    // Resolve output paths. Conversion to MP4 (if any) renames the
    // extension afterwards, so the download itself always lands as .ts
    // (or .mp4 for fMP4 sources).
    let base_output: PathBuf = match &params.output {
        Some(out) => {
            let is_dir = out.is_dir()
                || out.extension().is_none()
                || out.to_string_lossy().ends_with(['/', '\\']);
            if is_dir {
                out.join(generated_name(&target.stem, &quality_label, source_ext))
            } else {
                out.clone()
            }
        }
        None => {
            let dir = params
                .output_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("."));
            dir.join(generated_name(&target.stem, &quality_label, source_ext))
        }
    };
    let concat_dest: PathBuf = base_output.with_extension(source_ext);
    let concat_dest = if partial {
        with_partial(&concat_dest, source_ext)
    } else {
        concat_dest
    };
    let mp4_dest: PathBuf = concat_dest.with_extension("mp4");

    // Subtitle first: the ffmpeg path may embed it into the MP4.
    let mut subtitle_saved: Option<(PathBuf, String)> = None;
    if !partial {
        if let Some((code, sub_url)) = &target.subtitle {
            let sub_path = concat_dest.with_extension(format!("{code}.vtt"));
            match downloader
                .fetch_bytes(sub_url, &target.referer, false)
                .await
            {
                Ok(bytes) => {
                    if let Some(parent) = sub_path.parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                    }
                    match tokio::fs::write(&sub_path, &bytes).await {
                        Ok(()) => {
                            log(
                                &sink,
                                format!("Subtitle ({}): {}", code, sub_path.display()),
                            );
                            subtitle_saved = Some((sub_path, code.clone()));
                        }
                        Err(e) => log(&sink, format!("warning: could not save subtitle: {e}")),
                    }
                }
                Err(e) => log(&sink, format!("warning: could not download subtitle: {e}")),
            }
        }
    }

    let opts = DownloadOptions {
        concurrency: params.concurrency,
        referer: target.referer.clone(),
        keep_segments: params.keep_segments,
        max_segments: params.max_segments,
    };
    let sink_for_progress = sink.clone();
    let progress = move |done: u64, total: u64, bytes: u64| {
        sink_for_progress(JobEvent::Progress { done, total, bytes });
    };
    let stats = crate::downloader::download_and_concat(
        &downloader,
        &playlist,
        &concat_dest,
        &opts,
        &progress,
    )
    .await
    .context("download failed - re-run to resume from downloaded segments")?;

    // --- TS -> MP4 conversion (native first, ffmpeg as fallback) ---
    let mut done_path = concat_dest.clone();
    if !partial && !playlist.is_fmp4 && params.mux != MuxMode::Never {
        let mut converted = false;
        if params.mux != MuxMode::Ffmpeg {
            log(
                &sink,
                "Remuxing TS -> MP4 with built-in muxer (no ffmpeg needed)...",
            );
            let input_c = concat_dest.clone();
            let output_c = mp4_dest.clone();
            let native = tokio::task::spawn_blocking(move || {
                crate::mp4mux::remux_ts_to_mp4(&input_c, &output_c)
            })
            .await;
            match native {
                Ok(Ok(stats)) => {
                    log(
                        &sink,
                        format!(
                            "Built-in mux: {} video samples {}x{}, {} audio samples @{}Hz",
                            stats.video_samples,
                            stats.width,
                            stats.height,
                            stats.audio_samples,
                            stats.audio_sample_rate
                        ),
                    );
                    converted = true;
                }
                Ok(Err(e)) => {
                    log(&sink, format!("warning: built-in muxer failed: {e:#}"));
                }
                Err(e) => {
                    log(&sink, format!("warning: built-in muxer task failed: {e}"));
                }
            }
        }
        if !converted {
            // ffmpeg fallback (auto mode) or the explicit ffmpeg mode.
            let ffmpeg_path = crate::mux::find_ffmpeg(params.ffmpeg.as_deref());
            match ffmpeg_path {
                Some(ffmpeg) => {
                    if params.mux == MuxMode::Auto {
                        log(&sink, "Trying ffmpeg instead...");
                    } else {
                        log(&sink, "Remuxing TS -> MP4 with ffmpeg...");
                    }
                    let sub_arg = subtitle_saved
                        .as_ref()
                        .map(|(p, c)| (p.as_path(), c.as_str()));
                    match crate::mux::remux(&ffmpeg, &concat_dest, &mp4_dest, sub_arg).await {
                        Ok(()) => converted = true,
                        Err(e) => {
                            log(&sink, format!("warning: ffmpeg remux failed: {e:#}"));
                        }
                    }
                }
                None => {
                    if params.mux == MuxMode::Ffmpeg {
                        log(
                            &sink,
                            "warning: ffmpeg was not found in PATH and no --ffmpeg given; keeping .ts (use --mux native/auto for the built-in muxer)",
                        );
                    } else {
                        log(&sink, "ffmpeg not available; keeping .ts output");
                    }
                }
            }
        }
        if converted {
            done_path = mp4_dest.clone();
            if !params.keep_segments {
                let _ = tokio::fs::remove_file(&concat_dest).await;
            }
        }
    }

    let size = tokio::fs::metadata(&done_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    log(
        &sink,
        format!(
            "Done: {} ({}, {} segments)",
            done_path.display(),
            human_bytes(size),
            stats.segments_done
        ),
    );
    if let Some((sub_path, _)) = &subtitle_saved {
        log(&sink, format!("Subtitle: {}", sub_path.display()));
    }

    Ok(JobOutcome {
        path: done_path,
        size,
        segments: stats.segments_done,
        subtitle: subtitle_saved.map(|(p, _)| p),
    })
}
