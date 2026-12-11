//! Job execution: resolve a playlist, download its segments, mux to MP4 and
//! keep the shared state updated as it goes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::engine::downloader::{DownloadOptions, Downloader};
use crate::engine::{hls, mp4mux, mux};
use crate::state::{now_secs, AppState};

pub fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("LotusDownloader/", env!("CARGO_PKG_VERSION"), " (direct HLS downloader)"))
        .connect_timeout(Duration::from_secs(30))
        .cookie_store(true)
        .build()
        .context("building the HTTP client")
}

pub fn check_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim()).context("الرابط غير صالح")?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("الرابط يجب أن يبدأ بـ http أو https");
    }
    let path = url.path().to_lowercase();
    if !path.ends_with(".m3u8") && !path.ends_with(".m3u") {
        bail!("هذا ليس رابط بث مباشر (m3u8). البرنامج يقبل روابط .m3u8 فقط.");
    }
    Ok(url)
}

fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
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
    let trimmed = joined.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.chars().take(90).collect()
    }
}

pub fn start(state: &Arc<AppState>, id: String) {
    let st = state.clone();
    let task_id = id.clone();
    let handle = state.rt.spawn(async move {
        let res = run(st.clone(), task_id.clone()).await;
        if let Err(e) = res {
            let msg = format!("{e:#}");
            let mut jobs = st.jobs.lock().unwrap();
            if let Some(j) = jobs.iter_mut().find(|j| j.id == task_id) {
                if j.status != "paused" && j.status != "canceled" {
                    j.status = "error".to_string();
                    j.error = Some(msg);
                    j.speed_bps = 0.0;
                    j.eta_secs = None;
                }
            }
        }
    });
    state.handles.lock().unwrap().insert(id, handle);
}

async fn run(state: Arc<AppState>, id: String) -> Result<()> {
    let (url, concurrency, keep_parts) = {
        let job = state.job(&id).context("job vanished")?;
        let s = state.settings.lock().unwrap();
        (job.url, s.concurrency.max(1), s.keep_parts)
    };

    state.update(&id, |j| {
        j.status = "resolving".to_string();
        j.error = None;
        j.note = None;
        j.paused = false;
    });

    let parsed = check_url(&url)?;
    let downloader = Downloader::new(client()?, Duration::from_secs(90), 4);
    let playlist = hls::fetch_playlist(&downloader, &parsed, "", None)
        .await
        .context("تعذّر قراءة قائمة التشغيل")?;
    if playlist.segments.is_empty() {
        bail!("قائمة التشغيل لا تحتوي على أي مقاطع");
    }

    let quality = playlist
        .selected_resolution
        .map(|(_w, h)| format!("{h}p"))
        .unwrap_or_else(|| "تلقائي".to_string());
    let segments = playlist.segments.len() as u64;
    let duration = playlist.total_duration;
    let container_is_fmp4 = playlist.is_fmp4;

    state.update(&id, |j| {
        j.segments_total = segments;
        j.duration_secs = duration;
        j.quality = quality.clone();
        j.status = "downloading".to_string();
    });

    let name = safe_file_name(&state.job(&id).context("job vanished")?.name);
    let out_dir = state.dir.clone();
    std::fs::create_dir_all(&out_dir).ok();
    let stem = unique_stem(&out_dir, &name);
    let raw_ext = if container_is_fmp4 { "mp4" } else { "ts" };
    let raw_path = out_dir.join(format!("{stem}.{raw_ext}"));

    let progress: Arc<dyn Fn(u64, u64, u64) + Send + Sync> = {
        let st = state.clone();
        let jid = id.clone();
        Arc::new(move |done: u64, total: u64, bytes: u64| {
            let mut jobs = st.jobs.lock().unwrap();
            if let Some(j) = jobs.iter_mut().find(|j| j.id == jid) {
                j.segments_done = done;
                j.segments_total = total;
                j.bytes_done = bytes;
                if done > 0 {
                    j.bytes_total = bytes.saturating_mul(total) / done.max(1);
                }
                let now = std::time::Instant::now();
                match j.sample {
                    Some((t0, b0)) => {
                        let dt = now.duration_since(t0).as_secs_f64();
                        if dt >= 0.35 {
                            let inst = bytes.saturating_sub(b0) as f64 / dt;
                            j.speed_bps = if j.speed_bps <= 0.0 {
                                inst
                            } else {
                                j.speed_bps * 0.55 + inst * 0.45
                            };
                            j.sample = Some((now, bytes));
                            if j.bytes_total > bytes && j.speed_bps > 1024.0 {
                                j.eta_secs = Some((j.bytes_total - bytes) as f64 / j.speed_bps);
                            }
                        }
                    }
                    None => j.sample = Some((now, bytes)),
                }
                j.status = "downloading".to_string();
            }
        })
    };

    let opts = DownloadOptions {
        concurrency,
        referer: String::new(),
        keep_segments: keep_parts,
        max_segments: None,
    };
    let stats = crate::engine::downloader::download_and_concat(
        &downloader,
        &playlist,
        &raw_path,
        &opts,
        &*progress,
    )
    .await
    .context("فشل تحميل المقاطع")?;

    state.update(&id, |j| {
        j.status = "muxing".to_string();
        j.bytes_done = stats.bytes;
        j.bytes_total = stats.bytes;
        j.speed_bps = 0.0;
        j.eta_secs = Some(0.0);
    });

    // Container work. ffmpeg first when the machine has it (it handles every
    // codec combination), then the built-in Rust muxer, then the raw stream.
    let mut final_path = raw_path.clone();
    let mut note: Option<String> = None;
    if container_is_fmp4 {
        // fMP4 segments already concatenate into a playable .mp4.
    } else {
        let mp4_path = out_dir.join(format!("{stem}.mp4"));
        let mut done = false;
        if let Some(ff) = mux::find_ffmpeg(None) {
            if mux::remux(&ff, &raw_path, &mp4_path, None).await.is_ok() {
                let _ = std::fs::remove_file(&raw_path);
                final_path = mp4_path.clone();
                done = true;
            }
        }
        if !done {
            let input = raw_path.clone();
            let output = mp4_path.clone();
            let native = tokio::task::spawn_blocking(move || mp4mux::remux_ts_to_mp4(&input, &output))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("mux task failed: {e}")));
            match native {
                Ok(_) => {
                    let _ = std::fs::remove_file(&raw_path);
                    final_path = mp4_path;
                    note = Some("تم الدمج بالمحرك الداخلي (بدون ffmpeg)".to_string());
                }
                Err(e) => {
                    note = Some(format!("تم الحفظ بصيغة TS: تعذّر التحويل إلى MP4 ({e})"));
                }
            }
        }
    }

    let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    state.update(&id, |j| {
        j.status = "done".to_string();
        j.bytes_done = size;
        j.bytes_total = size;
        j.speed_bps = 0.0;
        j.eta_secs = Some(0.0);
        j.output = Some(final_path.display().to_string());
        j.finished_at = Some(now_secs());
        j.note = note;
    });
    state.handles.lock().unwrap().remove(&id);
    Ok(())
}

fn unique_stem(dir: &Path, name: &str) -> String {
    let mut stem = name.to_string();
    let mut n = 2;
    while dir.join(format!("{stem}.mp4")).exists() || dir.join(format!("{stem}.ts")).exists() {
        stem = format!("{name} ({n})");
        n += 1;
        if n > 500 {
            break;
        }
    }
    stem
}

#[derive(serde::Serialize)]
pub struct Probe {
    pub segments: u64,
    pub duration_secs: f64,
    pub quality: String,
    pub encrypted: bool,
    pub fmp4: bool,
}

pub fn probe(state: &Arc<AppState>, raw: &str) -> Result<Probe> {
    let parsed = check_url(raw)?;
    state.rt.block_on(async move {
        let downloader = Downloader::new(client()?, Duration::from_secs(45), 2);
        let playlist = hls::fetch_playlist(&downloader, &parsed, "", None)
            .await
            .context("تعذّر قراءة قائمة التشغيل")?;
        let encrypted = playlist
            .segments
            .iter()
            .any(|s| s.key.as_ref().map(|k| k.method != "NONE").unwrap_or(false));
        Ok(Probe {
            segments: playlist.segments.len() as u64,
            duration_secs: playlist.total_duration,
            quality: playlist
                .selected_resolution
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or_else(|| "تلقائي".to_string()),
            encrypted,
            fmp4: playlist.is_fmp4,
        })
    })
}

#[allow(dead_code)]
pub fn open_in_file_manager(dir: &Path) {
    let _ = std::process::Command::new(if cfg!(windows) { "explorer" } else { "xdg-open" })
        .arg(dir)
        .spawn();
}

#[allow(dead_code)]
pub fn output_dir(state: &AppState) -> PathBuf {
    state.dir.clone()
}
