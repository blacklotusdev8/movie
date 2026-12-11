//! Shared application state: the job list, user settings and the derived
//! numbers the UI shows (storage, library size, current speed).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: String,
    pub concurrency: usize,
    pub quota_gb: u64,
    pub keep_parts: bool,
    pub auto_mux: bool,
    pub notify: bool,
    pub auto_start: bool,
    pub speed_limit: u64,
    pub language: String,
    pub font_scale: f64,
    pub reduce_motion: bool,
    pub reduce_transparency: bool,
    pub save_thumbnails: bool,
    pub sort: String,
    pub favorites: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "cream".to_string(),
            concurrency: 8,
            quota_gb: 512,
            keep_parts: false,
            auto_mux: true,
            notify: true,
            auto_start: true,
            speed_limit: 0,
            language: "ar".to_string(),
            font_scale: 1.0,
            reduce_motion: false,
            reduce_transparency: false,
            save_thumbnails: true,
            sort: "recent".to_string(),
            favorites: Vec::new(),
        }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("settings.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Settings>(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(dir.join("settings.json"), text);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub url: String,
    pub name: String,
    pub host: String,
    pub status: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub segments_done: u64,
    pub segments_total: u64,
    pub speed_bps: f64,
    pub eta_secs: Option<f64>,
    pub quality: String,
    pub duration_secs: f64,
    pub output: Option<String>,
    pub error: Option<String>,
    pub note: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub favorite: bool,
    #[serde(skip)]
    pub sample: Option<(Instant, u64)>,
    #[serde(skip)]
    pub paused: bool,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            id: String::new(), url: String::new(), name: String::new(), host: String::new(),
            status: "paused".into(), bytes_done: 0, bytes_total: 0, segments_done: 0,
            segments_total: 0, speed_bps: 0.0, eta_secs: None, quality: String::new(),
            duration_secs: 0.0, output: None, error: None, note: None, created_at: 0,
            finished_at: None, favorite: false, sample: None, paused: true,
        }
    }
}

impl Job {
    pub fn new(url: String, _settings: &Settings, seq: usize) -> Self {
        let parsed = reqwest::Url::parse(&url).ok();
        let host = parsed
            .as_ref()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_default();
        let name = derive_name(parsed.as_ref());
        Self {
            id: format!("{}-{}", now_secs(), seq),
            url,
            name,
            host,
            status: "queued".to_string(),
            bytes_done: 0,
            bytes_total: 0,
            segments_done: 0,
            segments_total: 0,
            speed_bps: 0.0,
            eta_secs: None,
            quality: String::new(),
            duration_secs: 0.0,
            output: None,
            error: None,
            note: None,
            created_at: now_secs(),
            finished_at: None,
            favorite: false,
            sample: None,
            paused: false,
        }
    }
}

/// A readable file name from the playlist URL: last path segment without the
/// .m3u8 suffix, percent-decoded, spaces instead of separators.
fn derive_name(url: Option<&reqwest::Url>) -> String {
    let raw = url
        .map(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(|x| x.to_string()))
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let decoded = percent_decode(&raw);
    let stem = decoded
        .trim_end_matches(".m3u8")
        .trim_end_matches(".M3U8")
        .trim()
        .replace(['_', '-'], " ");
    let cleaned: String = stem
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        "تحميل جديد".to_string()
    } else {
        cleaned
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct AppState {
    pub jobs: Mutex<Vec<Job>>,
    pub handles: Mutex<HashMap<String, JoinHandle<()>>>,
    pub settings: Mutex<Settings>,
    pub dir: PathBuf,
    pub rt: Handle,
    pub seq: Mutex<usize>,
    pub started: Instant,
}

impl AppState {
    pub fn new(dir: PathBuf, rt: Handle) -> Self {
        let settings = Settings::load(&dir);
        Self {
            jobs: Mutex::new(Vec::new()),
            handles: Mutex::new(HashMap::new()),
            settings: Mutex::new(settings),
            dir,
            rt,
            seq: Mutex::new(0),
            started: Instant::now(),
        }
    }

    fn jobs_path(&self) -> PathBuf {
        self.dir.join("jobs.json")
    }

    pub fn persist(&self) {
        let jobs = self.jobs.lock().unwrap().clone();
        if let Ok(text) = serde_json::to_string_pretty(&jobs) {
            let tmp = self.dir.join("jobs.json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, self.jobs_path());
            }
        }
    }

    pub fn load_jobs(&self) {
        let Ok(text) = std::fs::read_to_string(self.jobs_path()) else { return };
        let Ok(mut jobs) = serde_json::from_str::<Vec<Job>>(&text) else { return };
        for j in jobs.iter_mut() {
            if matches!(j.status.as_str(), "downloading" | "resolving" | "muxing" | "queued") {
                j.status = "paused".to_string();
                j.speed_bps = 0.0;
            }
        }
        *self.jobs.lock().unwrap() = jobs;
    }

    pub fn add_job(&self, url: String) -> Job {
        let settings = self.settings.lock().unwrap().clone();
        let mut seq = self.seq.lock().unwrap();
        *seq += 1;
        let job = Job::new(url, &settings, *seq);
        self.jobs.lock().unwrap().insert(0, job.clone());
        drop(seq);
        self.persist();
        job
    }

    pub fn job(&self, id: &str) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.id == id)
            .cloned()
    }

    pub fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        let mut changed = false;
        {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                let before = j.status.clone();
                f(j);
                changed = before != j.status;
            }
        }
        if changed {
            self.persist();
        }
    }

    pub fn remove(&self, id: &str) {
        self.jobs.lock().unwrap().retain(|j| j.id != id);
        if let Some(h) = self.handles.lock().unwrap().remove(id) {
            h.abort();
        }
        self.persist();
    }

    pub fn abort(&self, id: &str) {
        if let Some(h) = self.handles.lock().unwrap().remove(id) {
            h.abort();
        }
    }

    pub fn save_settings(&self) {
        let s = self.settings.lock().unwrap().clone();
        s.save(&self.dir);
    }

    pub fn dir_size(&self) -> u64 {
        fn walk(p: &Path, total: &mut u64) {
            if let Ok(rd) = std::fs::read_dir(p) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path, total);
                    } else if let Ok(m) = entry.metadata() {
                        *total += m.len();
                    }
                }
            }
        }
        let mut total = 0;
        walk(&self.dir, &mut total);
        total
    }

    pub fn state_json(&self) -> serde_json::Value {
        let jobs: Vec<Job> = self.jobs.lock().unwrap().clone();
        let settings = self.settings.lock().unwrap().clone();
        let active = jobs
            .iter()
            .filter(|j| j.status == "downloading" || j.status == "resolving" || j.status == "muxing")
            .count();
        let speed: f64 = jobs
            .iter()
            .filter(|j| j.status == "downloading")
            .map(|j| j.speed_bps)
            .sum();
        let used = self.dir_size();
        let quota = settings.quota_gb.saturating_mul(1_000_000_000);
        let today_start = now_secs() - 86_400;
        let today: u64 = jobs
            .iter()
            .filter(|j| j.status == "done" && j.finished_at.unwrap_or(0) >= today_start)
            .map(|j| j.bytes_total)
            .sum();
        let library = jobs.iter().filter(|j| j.status == "done").count();
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "dir": self.dir.display().to_string(),
            "jobs": jobs,
            "settings": settings,
            "stats": {
                "active": active,
                "speed_bps": speed,
                "used_bytes": used,
                "quota_bytes": quota,
                "library_files": library,
                "today_bytes": today,
                "uptime_secs": self.started.elapsed().as_secs(),
            }
        })
    }
}
