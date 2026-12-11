//! HTTP fetching with retries/backoff, concurrent segment downloads with
//! resume, AES-128 HLS decryption, and TS/fMP4 concatenation.

use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderValue, REFERER};
use reqwest::Url;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::hls::{KeyInfo, Playlist, Segment};

#[derive(Debug, Clone)]
pub struct Downloader {
    client: reqwest::Client,
    timeout: Duration,
    retries: u32,
}

impl Downloader {
    pub fn new(client: reqwest::Client, timeout: Duration, retries: u32) -> Self {
        Self {
            client,
            timeout,
            retries,
        }
    }

    async fn fetch_once(
        &self,
        url: &Url,
        referer: &str,
        xhr: bool,
        byterange: Option<(u64, u64)>,
    ) -> Result<Vec<u8>> {
        let mut req = self.client.get(url.clone());
        if !referer.is_empty() {
            if let Ok(v) = HeaderValue::from_str(referer) {
                req = req.header(REFERER, v);
            }
        }
        if xhr {
            req = req.header("X-Requested-With", "XMLHttpRequest");
        }
        if let Some((len, off)) = byterange {
            let end = off + len.saturating_sub(1);
            req = req.header("Range", format!("bytes={off}-{end}"));
        }
        // Headers can also take a while on a cold segment (the server
        // generates first, then responds), so give that phase more room
        // than a single data chunk.
        let header_timeout = self.timeout * 3;
        let mut resp = match tokio::time::timeout(header_timeout, req.send()).await {
            Ok(res) => res.with_context(|| format!("GET {url}"))?,
            Err(_) => bail!(
                "timed out after {}s waiting for response from {url}",
                header_timeout.as_secs()
            ),
        };
        let status = resp.status();
        if !status.is_success() {
            bail!("GET {url} -> HTTP {status}");
        }
        // Stream the body with an *inactivity* timeout: the CDN sometimes
        // takes minutes to generate a fresh segment but then drips data
        // slowly. A total-request timeout would abort and restart such
        // segments forever; resetting the clock on every chunk lets them
        // finish while still detecting a truly stalled connection.
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let chunk = match tokio::time::timeout(self.timeout, resp.chunk()).await {
                Ok(res) => res.with_context(|| format!("reading body of {url}"))?,
                Err(_) => bail!(
                    "timed out after {}s without receiving data from {url}",
                    self.timeout.as_secs()
                ),
            };
            match chunk {
                Some(bytes) => buf.extend_from_slice(&bytes),
                None => break,
            }
        }
        Ok(buf)
    }

    /// Fetch with retries + exponential backoff. The CDN sometimes hangs for a
    /// long time on first hit for a fresh segment, hence the generous timeout.
    pub async fn fetch_bytes_range(
        &self,
        url: &Url,
        referer: &str,
        xhr: bool,
        byterange: Option<(u64, u64)>,
    ) -> Result<Vec<u8>> {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..=self.retries {
            match self.fetch_once(url, referer, xhr, byterange).await {
                Ok(mut bytes) => {
                    // If the server ignored the Range header, slice locally.
                    if let Some((len, off)) = byterange {
                        let off = off as usize;
                        let len = len as usize;
                        if bytes.len() > len {
                            if off + len <= bytes.len() {
                                bytes = bytes[off..off + len].to_vec();
                            } else if off < bytes.len() {
                                bytes = bytes[off..].to_vec();
                            }
                        }
                    }
                    return Ok(bytes);
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < self.retries {
                        let wait = Duration::from_secs((1u64 << attempt.min(5)).min(32));
                        tokio::time::sleep(wait).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("fetch failed")))
            .with_context(|| format!("giving up on {url} after {} retries", self.retries))
    }

    pub async fn fetch_bytes(&self, url: &Url, referer: &str, xhr: bool) -> Result<Vec<u8>> {
        self.fetch_bytes_range(url, referer, xhr, None).await
    }

    pub async fn fetch_text(&self, url: &Url, referer: &str, xhr: bool) -> Result<String> {
        let bytes = self.fetch_bytes(url, referer, xhr).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn decrypt_segment(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>> {
    use aes::Aes128;
    use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    use cbc::Decryptor;

    let decryptor = Decryptor::<Aes128>::new_from_slices(key, iv)
        .map_err(|_| anyhow::anyhow!("invalid AES key/IV for segment decryption"))?;
    decryptor
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|e| anyhow::anyhow!("AES-128 decryption failed: {e}"))
}

fn segment_iv(key: &KeyInfo, media_sequence: u64, index: u64) -> [u8; 16] {
    if let Some(iv) = &key.iv {
        let mut out = [0u8; 16];
        let n = iv.len().min(16);
        out[16 - n..].copy_from_slice(&iv[..n]);
        return out;
    }
    let seq = (media_sequence + index) as u128;
    seq.to_be_bytes()
}

fn is_ts_url(url: &Url) -> bool {
    url.path().to_lowercase().ends_with(".ts")
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp: PathBuf = path.with_extension("tmp");
    {
        let mut f = tokio::fs::File::create(&tmp)
            .await
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes).await?;
        f.flush().await?;
    }
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(path).await;
    }
    tokio::fs::rename(&tmp, path)
        .await
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

async fn existing_valid(path: &Path, url: &Url) -> bool {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return false;
    };
    if meta.len() == 0 {
        return false;
    }
    if is_ts_url(url) {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 1];
        if let Ok(mut f) = tokio::fs::File::open(path).await {
            if f.read_exact(&mut buf).await.is_ok() {
                return buf[0] == 0x47; // TS sync byte
            }
        }
        return false;
    }
    true
}

pub struct DownloadOptions {
    pub concurrency: usize,
    pub referer: String,
    pub keep_segments: bool,
    pub max_segments: Option<usize>,
}

#[allow(dead_code)]
pub struct DownloadStats {
    pub bytes: u64,
    pub segments_done: usize,
}

/// Progress callback: (units_done, units_total, payload_bytes_so_far).
/// Units are segments (+1 for the init segment when present). Used by the
/// CLI progress bar and by the GUI alike.
pub type SegmentProgress = dyn Fn(u64, u64, u64) + Send + Sync;

async fn fetch_key(
    downloader: &Downloader,
    key: &KeyInfo,
    referer: &str,
    cache: &Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
) -> Result<Arc<Vec<u8>>> {
    let id = key.uri.to_string();
    {
        let guard = cache.lock().await;
        if let Some(v) = guard.get(&id) {
            return Ok(v.clone());
        }
    }
    let bytes = downloader.fetch_bytes(&key.uri, referer, false).await?;
    if bytes.len() != 16 {
        bail!("encryption key has {} bytes, expected 16", bytes.len());
    }
    let arc = Arc::new(bytes);
    cache.lock().await.insert(id, arc.clone());
    Ok(arc)
}

async fn download_one(
    downloader: Downloader,
    seg: Segment,
    index: usize,
    media_sequence: u64,
    dest: PathBuf,
    referer: String,
    key_cache: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
) -> Result<u64> {
    let expect_ts = is_ts_url(&seg.url);
    let raw = downloader
        .fetch_bytes_range(&seg.url, &referer, false, seg.byterange)
        .await
        .with_context(|| format!("segment #{} ({})", index + 1, seg.url))?;

    let plain = match &seg.key {
        Some(key) => {
            if key.method != "AES-128" {
                bail!("unsupported HLS encryption method: {}", key.method);
            }
            let key_bytes = fetch_key(&downloader, key, &referer, &key_cache).await?;
            let iv = segment_iv(key, media_sequence, index as u64);
            decrypt_segment(&raw, &key_bytes, &iv)
                .with_context(|| format!("decrypting segment #{}", index + 1))?
        }
        None => raw,
    };

    if plain.is_empty() {
        bail!("segment #{} is empty", index + 1);
    }
    if expect_ts && plain[0] != 0x47 {
        bail!(
            "segment #{} does not start with the TS sync byte (got 0x{:02x}) - wrong URL or HTML error page?",
            index + 1,
            plain[0]
        );
    }
    write_atomic(&dest, &plain).await?;
    Ok(plain.len() as u64)
}

/// Download all playlist segments (concurrently, resumable), then concatenate
/// them (init segment first, when present) into `dest`.
pub async fn download_and_concat(
    downloader: &Downloader,
    playlist: &Playlist,
    dest: &Path,
    opts: &DownloadOptions,
    progress: &SegmentProgress,
) -> Result<DownloadStats> {
    if playlist.segments.is_empty() {
        bail!("playlist has no segments to download");
    }
    let take = opts
        .max_segments
        .map(|n| n.min(playlist.segments.len()))
        .unwrap_or(playlist.segments.len());
    let selected: Vec<Segment> = playlist.segments[..take].to_vec();

    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".to_string());
    let parts_dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!("{stem}.parts"));
    tokio::fs::create_dir_all(&parts_dir).await?;

    let init_path = parts_dir.join("init.bin");
    let total_units = (selected.len() + usize::from(playlist.init.is_some())) as u64;
    let mut done_units: u64 = 0;
    progress(0, total_units, 0);

    let mut total_bytes: u64 = 0;
    let key_cache: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>> = Arc::new(Mutex::new(HashMap::new()));

    // Init segment (fMP4) first, sequentially.
    if let Some(init) = &playlist.init {
        if existing_valid(&init_path, &init.url).await {
            total_bytes += tokio::fs::metadata(&init_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
        } else {
            let raw = downloader
                .fetch_bytes_range(&init.url, &opts.referer, false, init.byterange)
                .await
                .context("downloading EXT-X-MAP init segment")?;
            let plain = match &init.key {
                Some(key) => {
                    if key.method != "AES-128" {
                        bail!("unsupported init-segment encryption: {}", key.method);
                    }
                    let key_bytes = fetch_key(downloader, key, &opts.referer, &key_cache).await?;
                    let iv = segment_iv(key, playlist.media_sequence, 0);
                    decrypt_segment(&raw, &key_bytes, &iv).context("decrypting init segment")?
                }
                None => raw,
            };
            write_atomic(&init_path, &plain).await?;
            total_bytes += plain.len() as u64;
        }
        done_units += 1;
        progress(done_units, total_units, total_bytes);
    }

    // Download in waves of `concurrency` segments and drain each wave as it
    // finishes, so progress reaches the UI while the download is running
    // instead of only when every segment is already done.
    let wave = opts.concurrency.max(1);
    let mut pending: Vec<PathBuf> = Vec::with_capacity(selected.len());
    let mut next = 0usize;
    let mut first_err: Option<anyhow::Error> = None;
    while next < selected.len() {
        let end = (next + wave).min(selected.len());
        let mut set: JoinSet<Result<u64>> = JoinSet::new();
        for i in next..end {
            let seg = &selected[i];
            let path = parts_dir.join(format!("seg-{:06}.ts", i + 1));
            pending.push(path.clone());
            if existing_valid(&path, &seg.url).await {
                total_bytes += tokio::fs::metadata(&path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                done_units += 1;
                progress(done_units, total_units, total_bytes);
                continue;
            }
            let dl = downloader.clone();
            let seg_c = seg.clone();
            let referer_c = opts.referer.clone();
            let ms = playlist.media_sequence;
            let cache_c = key_cache.clone();
            set.spawn(async move { download_one(dl, seg_c, i, ms, path, referer_c, cache_c).await });
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(bytes)) => {
                    total_bytes += bytes;
                    done_units += 1;
                    progress(done_units, total_units, total_bytes);
                }
                Ok(Err(e)) => {
                    set.abort_all();
                    first_err.get_or_insert(e);
                }
                Err(e) => {
                    set.abort_all();
                    first_err.get_or_insert_with(|| anyhow::anyhow!("segment task failed: {e}"));
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e).context(
                "download failed - run it again to resume from the segments already saved",
            );
        }
        next = end;
    }

    // Concatenate in playlist order.
    if tokio::fs::try_exists(dest).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(dest).await;
    }
    let mut out = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("creating output {}", dest.display()))?;
    if playlist.init.is_some() {
        let mut f = tokio::fs::File::open(&init_path).await?;
        tokio::io::copy(&mut f, &mut out)
            .await
            .context("writing init segment")?;
    }
    for path in &pending {
        let mut f = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("opening downloaded segment {}", path.display()))?;
        tokio::io::copy(&mut f, &mut out)
            .await
            .with_context(|| format!("writing segment {}", path.display()))?;
    }
    out.flush().await?;

    if !opts.keep_segments {
        let _ = tokio::fs::remove_dir_all(&parts_dir).await;
    }

    Ok(DownloadStats {
        bytes: total_bytes,
        segments_done: take,
    })
}

pub fn human_bytes(mut n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut i = 0;
    let mut v = n as f64;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
        n = v as u64;
        let _ = n;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}
