//! Minimal HLS (m3u8) parsing: master playlists, media playlists,
//! EXT-X-KEY (AES-128), EXT-X-MAP (fMP4 init segment) and EXT-X-BYTERANGE.

use anyhow::{bail, Context, Result};
use reqwest::Url;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct KeyInfo {
    pub uri: Url,
    pub iv: Option<Vec<u8>>,
    pub method: String,
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub url: Url,
    pub duration: f64,
    /// (length, offset) when EXT-X-BYTERANGE is present.
    pub byterange: Option<(u64, u64)>,
    pub key: Option<KeyInfo>,
}

#[derive(Debug, Clone)]
pub struct InitSegment {
    pub url: Url,
    pub byterange: Option<(u64, u64)>,
    pub key: Option<KeyInfo>,
}

#[derive(Debug, Clone)]
pub struct Variant {
    pub bandwidth: u64,
    pub resolution: Option<(u32, u32)>,
    pub url: Url,
}

#[derive(Debug, Clone)]
pub struct Playlist {
    pub segments: Vec<Segment>,
    pub init: Option<InitSegment>,
    pub media_sequence: u64,
    pub total_duration: f64,
    pub is_fmp4: bool,
    pub selected_resolution: Option<(u32, u32)>,
}

enum Parsed {
    Master(Vec<Variant>),
    Media(Box<Playlist>),
}

/// Parse an attribute list like `METHOD=AES-128,URI="a,b",IV=0x...`
/// (commas inside quotes are kept).
fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            ',' if !in_quotes => {
                parts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    for part in parts {
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim().trim_matches('"').to_string();
            out.insert(k.trim().to_uppercase(), v);
        }
    }
    out
}

fn parse_iv(s: &str) -> Option<Vec<u8>> {
    let hex = s
        .trim()
        .strip_prefix("0x")
        .or_else(|| s.trim().strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let b = hex.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        bytes.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(bytes)
}

fn parse_byterange(s: &str) -> Option<(u64, u64)> {
    let (len, off) = s.split_once('@')?;
    Some((len.trim().parse().ok()?, off.trim().parse().ok()?))
}

fn resolve(base: &Url, rel: &str) -> Result<Url> {
    base.join(rel.trim())
        .with_context(|| format!("bad playlist URI: {rel}"))
}

fn parse_playlist_text(base: &Url, text: &str) -> Result<Parsed> {
    let mut duration_pending: f64 = 0.0;
    let mut byterange_pending: Option<(u64, u64)> = None;
    let mut current_key: Option<KeyInfo> = None;
    let mut media_sequence: u64 = 0;
    let mut segments: Vec<Segment> = Vec::new();
    let mut init: Option<InitSegment> = None;
    let mut variants: Vec<Variant> = Vec::new();
    let mut pending_variant: Option<(u64, Option<(u32, u32)>)> = None;
    let mut is_master = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            is_master = true;
            let map = parse_attrs(attrs);
            let bandwidth = map
                .get("BANDWIDTH")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let resolution = map.get("RESOLUTION").and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            });
            pending_variant = Some((bandwidth, resolution));
            continue;
        }
        if line.starts_with('#') {
            if let Some(v) = line.strip_prefix("#EXTINF:") {
                duration_pending = v
                    .split(',')
                    .next()
                    .and_then(|n| n.trim().parse().ok())
                    .unwrap_or(0.0);
            } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                byterange_pending = parse_byterange(v);
            } else if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
                let map = parse_attrs(v);
                let method = map
                    .get("METHOD")
                    .cloned()
                    .unwrap_or_else(|| "NONE".to_string());
                if method == "NONE" {
                    current_key = None;
                } else {
                    let uri_s = map.get("URI").context("EXT-X-KEY without URI")?;
                    let key_uri = resolve(base, uri_s)?;
                    let iv = map.get("IV").and_then(|s| parse_iv(s));
                    current_key = Some(KeyInfo {
                        uri: key_uri,
                        iv,
                        method,
                    });
                }
            } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
                let map = parse_attrs(v);
                if let Some(uri_s) = map.get("URI") {
                    let byterange = map.get("BYTERANGE").and_then(|s| parse_byterange(s));
                    init = Some(InitSegment {
                        url: resolve(base, uri_s)?,
                        byterange,
                        key: current_key.clone(),
                    });
                }
            }
            continue;
        }

        // URI line.
        let uri = resolve(base, line)?;
        if let Some((bandwidth, resolution)) = pending_variant.take() {
            variants.push(Variant {
                bandwidth,
                resolution,
                url: uri,
            });
            continue;
        }
        let seg = Segment {
            url: uri,
            duration: duration_pending,
            byterange: byterange_pending.take(),
            key: current_key.clone(),
        };
        duration_pending = 0.0;
        segments.push(seg);
    }

    if is_master && !variants.is_empty() {
        return Ok(Parsed::Master(variants));
    }
    if segments.is_empty() && init.is_none() {
        bail!("playlist contains no segments");
    }
    let total_duration: f64 = segments.iter().map(|s| s.duration).sum();
    let is_fmp4 = init.is_some()
        || segments.iter().any(|s| {
            let p = s.url.path().to_lowercase();
            p.ends_with(".m4s")
                || p.ends_with(".mp4")
                || p.ends_with(".cmfv")
                || p.ends_with(".cmfa")
        });
    Ok(Parsed::Media(Box::new(Playlist {
        segments,
        init,
        media_sequence,
        total_duration,
        is_fmp4,
        selected_resolution: None,
    })))
}

fn pick_variant(variants: &[Variant], wanted_height: Option<u32>) -> &Variant {
    if let Some(h) = wanted_height {
        if let Some(v) = variants
            .iter()
            .find(|v| v.resolution.map(|(_, vh)| vh) == Some(h))
        {
            return v;
        }
        // Closest height at or below the request, else the smallest above it.
        let by_height: Vec<&Variant> = variants.iter().filter(|v| v.resolution.is_some()).collect();
        if !by_height.is_empty() {
            let mut below: Vec<&Variant> = by_height
                .iter()
                .copied()
                .filter(|v| v.resolution.unwrap().1 <= h)
                .collect();
            if !below.is_empty() {
                below.sort_by_key(|v| v.resolution.unwrap().1);
                return below.last().unwrap();
            }
            let mut above: Vec<&Variant> = by_height.iter().copied().collect();
            above.sort_by_key(|v| v.resolution.unwrap().1);
            return above.first().unwrap();
        }
    }
    variants
        .iter()
        .max_by_key(|v| (v.bandwidth, v.resolution.map(|(w, hh)| w * hh).unwrap_or(0)))
        .unwrap()
}

/// Fetch a master or media playlist and return the media playlist
/// (following one level of master -> media indirection).
pub async fn fetch_playlist(
    downloader: &super::downloader::Downloader,
    url: &Url,
    referer: &str,
    requested_height: Option<u32>,
) -> Result<Playlist> {
    let text = downloader.fetch_text(url, referer, false).await?;
    match parse_playlist_text(url, &text)? {
        Parsed::Media(pl) => Ok(*pl),
        Parsed::Master(variants) => {
            let chosen = pick_variant(&variants, requested_height).clone();
            let resolution = chosen.resolution;
            let media_text = downloader.fetch_text(&chosen.url, referer, false).await?;
            match parse_playlist_text(&chosen.url, &media_text)? {
                Parsed::Media(mut pl) => {
                    pl.selected_resolution = resolution;
                    Ok(*pl)
                }
                Parsed::Master(_) => bail!("nested master playlists are not supported"),
            }
        }
    }
}
