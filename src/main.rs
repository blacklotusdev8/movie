//! Lotus Downloader - an Arabic-first download manager for direct HLS (.m3u8) streams.
//!
//! The download engine is Rust; the interface is a local web UI served by the
//! same binary and opened in the user's browser, so Arabic shaping, bidi and
//! typography are handled by the browser instead of a GUI toolkit.

mod assets;
mod engine;
mod jobs;
mod server;
mod state;

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};

fn default_dir() -> PathBuf {
    let home = if cfg!(windows) {
        std::env::var("USERPROFILE").ok()
    } else {
        std::env::var("HOME").ok()
    };
    match home {
        Some(h) => PathBuf::from(h).join("Downloads").join("Lotus Downloader"),
        None => PathBuf::from("Lotus Downloader downloads"),
    }
}

fn open_browser(url: &str) {
    let _ = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
}

fn bind(preferred: u16) -> Result<TcpListener> {
    for offset in 0..40u16 {
        let port = preferred.saturating_add(offset);
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok(listener);
        }
    }
    TcpListener::bind(("127.0.0.1", 0)).context("could not bind a local port")
}

fn main() -> Result<()> {
    let mut port: u16 = 4780;
    let mut open = true;
    let mut dir: Option<PathBuf> = None;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                port = args
                    .get(i + 1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(port);
                i += 2;
            }
            "--dir" => {
                dir = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--mux-test" => {
                let input = args.get(i + 1).cloned().unwrap_or_default();
                let output = args.get(i + 2).cloned().unwrap_or_default();
                match engine::mp4mux::remux_ts_to_mp4(std::path::Path::new(&input), std::path::Path::new(&output)) {
                    Ok(stats) => println!("ok: {} video, {} audio, {}x{}", stats.video_samples, stats.audio_samples, stats.width, stats.height),
                    Err(e) => println!("failed: {e:#}"),
                }
                return Ok(());
            }
            "--no-open" => {
                open = false;
                i += 1;
            }
            "--help" | "-h" => {
                println!("Lotus Downloader {}", env!("CARGO_PKG_VERSION"));
                println!("usage: lotus-downloader [--port 4780] [--dir PATH] [--no-open]");
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let dir = dir.unwrap_or_else(default_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    let state = Arc::new(state::AppState::new(dir.clone(), rt.handle().clone()));
    state.load_jobs();

    let listener = bind(port)?;
    let actual = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{actual}/");

    println!("Lotus Downloader {} — {}", env!("CARGO_PKG_VERSION"), url);
    println!("downloads → {}", dir.display());
    println!("press Ctrl+C to quit");

    if open {
        open_browser(&url);
    }

    server::serve(listener, state);
    Ok(())
}
