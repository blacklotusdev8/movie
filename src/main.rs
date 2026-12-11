mod core;
mod downloader;
#[cfg(feature = "gui")]
mod gui;
mod hls;
mod mp4mux;
mod mux;
mod site;

use anyhow::{Context, Result};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use core::{JobEvent, JobParams, MuxMode};
use downloader::human_bytes;
use site::EpisodeMeta;

#[derive(Parser, Debug)]
#[command(
    name = "lookmovie-dl",
    version,
    about = "Download videos from lookmovie2.to (TV shows & movies) via HLS",
    after_help = "Examples:\n  lookmovie-dl \"https://www.lookmovie2.to/shows/play/1692288255-lupin-2021#S4-E6-466173\"\n  lookmovie-dl <page-url> --season 1 --episode 1 --quality 480\n  lookmovie-dl <page-url> --list\n  lookmovie-dl <direct-m3u8-url>\n  lookmovie-dl            (no arguments: launches the GUI)"
)]
struct Args {
    /// Play page URL (with optional #S<season>-E<episode>-<id> fragment),
    /// a bare slug, or a direct .m3u8 URL. Omit to launch the GUI.
    url: Option<String>,

    /// Launch the GUI (same as omitting the URL).
    #[arg(long)]
    gui: bool,

    /// Season number (alternative to the URL fragment).
    #[arg(long)]
    season: Option<u32>,
    /// Episode number (alternative to the URL fragment).
    #[arg(long)]
    episode: Option<u32>,

    /// Preferred quality height: 360, 480, 720, 1080 or "highest" (default).
    /// Premium-locked qualities fall back to the best available one.
    #[arg(long)]
    quality: Option<String>,

    /// Output file path (with extension) or a directory (no extension /
    /// trailing slash / existing directory -> generated file name inside it).
    #[arg(long)]
    output: Option<PathBuf>,
    /// Directory generated file names are written to (default: current dir).
    #[arg(long)]
    output_dir: Option<PathBuf>,

    /// Parallel segment downloads.
    #[arg(long, default_value_t = 8)]
    concurrency: usize,
    /// Retries per segment/request.
    #[arg(long, default_value_t = 5)]
    retries: u32,
    /// Inactivity timeout in seconds: abort a request only if no data
    /// arrives for this long (slow segment generation stays alive).
    #[arg(long, default_value_t = 180)]
    timeout: u64,

    /// Subtitle language code/name to save alongside the video: ar, en, fr...
    /// Use "none" to skip. Default: ar (Arabic).
    #[arg(long, default_value = "ar")]
    subtitle_lang: String,

    /// MP4 conversion: auto = built-in Rust muxer (no ffmpeg needed) with
    /// ffmpeg fallback; native = built-in muxer only; ffmpeg = ffmpeg only
    /// (alias: always); never = keep .ts.
    #[arg(long, value_enum, default_value_t = MuxMode::Auto)]
    mux: MuxMode,

    /// Explicit path to an ffmpeg binary (fallback converter).
    #[arg(long)]
    ffmpeg: Option<PathBuf>,

    /// Keep the downloaded segment parts (and the intermediate .ts when muxing).
    #[arg(long)]
    keep_segments: bool,

    /// List seasons/episodes (and, for a resolved episode, its streams) and exit.
    #[arg(long)]
    list: bool,

    /// Download only the first N segments (smoke test / troubleshooting).
    #[arg(long)]
    max_segments: Option<usize>,
}

fn launch_gui(prefill_url: String) {
    #[cfg(feature = "gui")]
    {
        if let Err(e) = gui::launch(prefill_url) {
            eprintln!("GUI error: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(feature = "gui"))]
    {
        let _ = &prefill_url;
        eprintln!(
            "this build was compiled without the GUI (--no-default-features).\n\
             Rebuild with default features for the GUI, or pass a URL for CLI mode."
        );
        std::process::exit(1);
    }
}

fn main() {
    let args = Args::parse();

    let wants_gui = args.gui || args.url.is_none();
    if wants_gui {
        let cli_only_flags = args.list
            || args.season.is_some()
            || args.episode.is_some()
            || args.quality.is_some()
            || args.output.is_some()
            || args.output_dir.is_some()
            || args.max_segments.is_some();
        if !args.gui && cli_only_flags {
            eprintln!(
                "error: a URL is required for CLI options (omit all arguments to launch the GUI)"
            );
            std::process::exit(2);
        }
        launch_gui(args.url.clone().unwrap_or_default());
        return;
    }

    let url = args.url.clone().expect("url checked above");
    let code = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt.block_on(async move {
            let result = if args.list {
                run_list(&url, &args).await
            } else {
                run_download(args, url).await
            };
            match result {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("\nerror: {e:#}");
                    1
                }
            }
        }),
        Err(e) => {
            eprintln!("failed to start async runtime: {e}");
            1
        }
    };
    std::process::exit(code);
}

async fn run_download(args: Args, url: String) -> Result<()> {
    let pb = ProgressBar::new(0);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} segments {msg}",
        )
        .expect("valid progress template"),
    );
    pb.enable_steady_tick(Duration::from_millis(120));

    let pb_sink = pb.clone();
    let sink: core::JobSink = Arc::new(move |ev| match ev {
        JobEvent::Log(msg) => {
            pb_sink.suspend(|| println!("{msg}"));
        }
        JobEvent::Progress { done, total, bytes } => {
            if pb_sink.length() != Some(total) {
                pb_sink.set_length(total);
            }
            pb_sink.set_position(done);
            pb_sink.set_message(format!("{} downloaded", human_bytes(bytes)));
        }
    });

    let params = JobParams {
        url,
        season: args.season,
        episode: args.episode,
        quality: args.quality,
        output: args.output,
        output_dir: args.output_dir,
        concurrency: args.concurrency,
        retries: args.retries,
        timeout_secs: args.timeout,
        subtitle_lang: args.subtitle_lang,
        mux: args.mux,
        ffmpeg: args.ffmpeg,
        keep_segments: args.keep_segments,
        max_segments: args.max_segments,
    };
    let outcome = core::run_job(params, sink).await?;
    pb.finish_with_message(format!("{} downloaded", human_bytes(outcome.size)));
    Ok(())
}

async fn run_list(url: &str, args: &Args) -> Result<()> {
    let listing = core::fetch_page_listing(url, args.retries, args.timeout).await?;
    if listing.is_direct {
        println!("Direct HLS stream: {url}");
        println!("Run without --list to download it.");
        return Ok(());
    }
    let has_fragment = matches!(
        site::parse_input(url),
        Ok(site::Input::Page {
            fragment: Some(_),
            ..
        })
    );
    let specified = has_fragment || args.season.is_some() || args.episode.is_some();
    if !listing.is_movie && !specified {
        print_episodes(&listing.title, listing.year.as_deref(), &listing.episodes);
        return Ok(());
    }
    let info = core::fetch_stream_info(url, args.season, args.episode, args.retries, args.timeout)
        .await
        .context("fetching stream info")?;
    println!("{} - {}", info.title, info.description);
    if !info.streams.is_empty() {
        println!("Streams:");
        for (label, available, stream_url) in &info.streams {
            if *available {
                println!("  {label}  {stream_url}");
            } else {
                println!("  {label}  (unavailable - Premium?)");
            }
        }
    }
    if !info.subtitle_langs.is_empty() {
        println!("Subtitles: {}", info.subtitle_langs.join(", "));
    }
    Ok(())
}

fn print_episodes(title: &str, year: Option<&str>, episodes: &[EpisodeMeta]) {
    println!(
        "{} {} - {} episodes",
        title,
        year.map(|y| format!("({y})")).unwrap_or_default(),
        episodes.len()
    );
    let mut by_season: BTreeMap<u32, Vec<&EpisodeMeta>> = BTreeMap::new();
    for ep in episodes {
        by_season.entry(ep.season).or_default().push(ep);
    }
    for (season, mut eps) in by_season {
        eps.sort_by_key(|e| e.episode);
        println!("\nSeason {season}:");
        for ep in eps {
            println!(
                "  E{:<3} [{}] {}",
                ep.episode,
                ep.id_episode,
                if ep.title.is_empty() { "" } else { &ep.title }
            );
        }
    }
}
