//! lookmovie2.to page parsing + the "security/*-access" API the player uses.
//!
//! Flow (reverse engineered from the site's own player.js):
//!   1. GET the play page  ->  cookies (PHPSESSID) + window.show_storage /
//!      window.movie_storage embedded in the HTML (hash, expires, episodes).
//!   2. GET /api/v1/security/episode-access?id_episode=..&hash=..&expires=..
//!      (or movie-access?id_movie=..)  ->  { streams: {360,480,720,1080}, subtitles }
//!   3. Each stream is an HLS media playlist (.m3u8) of plain .ts segments.

use anyhow::{bail, Context, Result};
use regex::Regex;
use reqwest::Url;
use serde::Deserialize;
use std::collections::BTreeMap;

pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeRef {
    pub season: u32,
    pub episode: u32,
    pub id_episode: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A lookmovie2.to play page (optionally with a #S4-E6-466173 fragment).
    Page {
        url: Url,
        fragment: Option<EpisodeRef>,
    },
    /// A direct .m3u8 URL.
    Direct { url: Url },
}

/// Parse a `#S<season>-E<episode>-<id_episode>` fragment, if present.
fn parse_fragment(frag: &str) -> Option<EpisodeRef> {
    let parts: Vec<&str> = frag.trim().split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let season = parts[0].strip_prefix('S')?.parse().ok()?;
    let episode = parts[1].strip_prefix('E')?.parse().ok()?;
    if parts[2].is_empty() || !parts[2].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(EpisodeRef {
        season,
        episode,
        id_episode: parts[2].to_string(),
    })
}

/// Accept a full URL, a bare host/path, a slug (`1692288255-lupin-2021`),
/// or a direct .m3u8 link.
pub fn parse_input(raw: &str) -> Result<Input> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("empty URL");
    }
    let (without_frag, fragment) = match raw.split_once('#') {
        Some((base, frag)) => (base, parse_fragment(frag)),
        None => (raw, None),
    };
    let url_str = if without_frag.contains("://") {
        without_frag.to_string()
    } else if without_frag.starts_with("www.")
        || without_frag
            .split('/')
            .next()
            .map(|h| h.contains('.'))
            .unwrap_or(false)
    {
        format!("https://{without_frag}")
    } else {
        // Bare slug, e.g. 1692288255-lupin-2021
        let slug = without_frag.trim_start_matches('/');
        format!("https://www.lookmovie2.to/shows/play/{slug}")
    };
    let url = Url::parse(&url_str).with_context(|| format!("invalid URL: {url_str}"))?;

    if url.path().to_lowercase().ends_with(".m3u8") {
        Ok(Input::Direct { url })
    } else {
        Ok(Input::Page { url, fragment })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    Show,
    Movie,
}

#[derive(Debug, Clone)]
pub struct EpisodeMeta {
    pub season: u32,
    pub episode: u32,
    pub id_episode: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct PageInfo {
    pub kind: PageKind,
    pub origin: String,
    pub page_url: String,
    pub hash: String,
    pub expires: String,
    pub title: String,
    pub year: Option<String>,
    pub episodes: Vec<EpisodeMeta>,
    pub id_movie: Option<String>,
}

fn capture(re: &Regex, haystack: &str) -> Option<String> {
    re.captures(haystack)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Extract show_storage / movie_storage data embedded in the play page HTML.
pub fn parse_page(html: &str, page_url: &Url) -> Result<PageInfo> {
    let path = page_url.path().to_lowercase();
    let show_idx = html.find("show_storage");
    let movie_idx = html.find("movie_storage");

    let (kind, block_start) = if path.contains("/shows/") || path.contains("/shows/play") {
        if let Some(i) = show_idx {
            (PageKind::Show, i)
        } else if let Some(i) = movie_idx {
            (PageKind::Movie, i)
        } else {
            bail!("could not find show_storage/movie_storage on the page - is this a lookmovie2 play page?");
        }
    } else if path.contains("/movies/") {
        match movie_idx.or(show_idx) {
            Some(i) if movie_idx.is_some() => (PageKind::Movie, i),
            Some(i) => (PageKind::Show, i),
            None => bail!("could not find movie_storage/show_storage on the page - is this a lookmovie2 play page?"),
        }
    } else {
        match (show_idx, movie_idx) {
            (Some(i), _) => (PageKind::Show, i),
            (None, Some(i)) => (PageKind::Movie, i),
            (None, None) => {
                bail!("could not find show_storage/movie_storage on the page - is this a lookmovie2 play page?")
            }
        }
    };

    let block = &html[block_start..];
    // movie_storage uses double quotes for hash, show_storage single quotes.
    let re_hash = Regex::new(r#"hash:\s*["']([^"']+)["']"#).unwrap();
    let re_expires = Regex::new(r"expires:\s*(\d+)").unwrap();
    let re_title = Regex::new(r"title:\s*'([^']*)'").unwrap();
    let re_year = Regex::new(r"year:\s*'([^']*)'").unwrap();

    let hash = capture(&re_hash, block).context("page has no access hash")?;
    let expires = capture(&re_expires, block).context("page has no access expiry")?;
    let title = capture(&re_title, block).unwrap_or_else(|| "video".to_string());
    let year = capture(&re_year, block).filter(|y| !y.is_empty());

    let id_movie = if kind == PageKind::Movie {
        let re = Regex::new(r"id_movie:\s*(\d+)").unwrap();
        Some(capture(&re, block).context("movie page has no id_movie")?)
    } else {
        None
    };

    let mut episodes = Vec::new();
    if kind == PageKind::Show {
        let re_ep = Regex::new(
            r"title:\s*'([^']*)',\s*index:\s*'(\d+)',\s*episode:\s*'(\d+)',\s*id_episode:\s*(\d+),\s*season:\s*'(\d+)'",
        )
        .unwrap();
        for cap in re_ep.captures_iter(block) {
            episodes.push(EpisodeMeta {
                title: cap[1].to_string(),
                season: cap[5].parse().unwrap_or(0),
                episode: cap[3].parse().unwrap_or(0),
                id_episode: cap[4].to_string(),
            });
        }
    }

    Ok(PageInfo {
        kind,
        origin: page_url.origin().ascii_serialization(),
        page_url: page_url.to_string(),
        hash,
        expires,
        title,
        year,
        episodes,
        id_movie,
    })
}

/// Some subtitle entries (OpenSubtitles-sourced) carry `file`/`prefix` as
/// arrays instead of a plain URL string; those are not direct .vtt links.
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub(crate) enum FlexibleString {
    Text(String),
    Other(serde_json::Value),
}

impl FlexibleString {
    fn as_str(&self) -> Option<&str> {
        match self {
            FlexibleString::Text(s) => Some(s),
            FlexibleString::Other(_) => None,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SubtitleRaw {
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub file: Option<FlexibleString>,
    #[serde(default)]
    pub prefix: Option<FlexibleString>,
}

impl SubtitleRaw {
    pub fn file_str(&self) -> Option<&str> {
        self.file
            .as_ref()
            .and_then(|f| f.as_str())
            .filter(|s| !s.is_empty())
    }
    pub fn prefix_str(&self) -> Option<&str> {
        self.prefix
            .as_ref()
            .and_then(|f| f.as_str())
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Deserialize)]
pub struct AccessResponse {
    pub success: Option<bool>,
    pub message: Option<String>,
    pub streams: Option<BTreeMap<String, Option<String>>>,
    pub subtitles: Option<Vec<SubtitleRaw>>,
    pub threat_protection_triggered: Option<bool>,
    pub location: Option<String>,
}

/// Call episode-access / movie-access exactly like the site's HttpClient does
/// (cookie store + `X-Requested-With: XMLHttpRequest`).
pub async fn fetch_access(
    downloader: &crate::downloader::Downloader,
    page: &PageInfo,
    id_episode: Option<&str>,
) -> Result<AccessResponse> {
    let (path, id_key, id_val) = match page.kind {
        PageKind::Show => (
            "/api/v1/security/episode-access",
            "id_episode",
            id_episode
                .context("episode id required for shows")?
                .to_string(),
        ),
        PageKind::Movie => (
            "/api/v1/security/movie-access",
            "id_movie",
            page.id_movie.clone().context("missing id_movie")?,
        ),
    };
    let mut url = Url::parse(&format!("{}{}", page.origin, path))
        .with_context(|| format!("bad API URL for {path}"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair(id_key, &id_val)
            .append_pair("hash", &page.hash)
            .append_pair("expires", &page.expires);
    }

    let bytes = downloader
        .fetch_bytes(&url, &page.page_url, true)
        .await
        .with_context(|| format!("access API request failed ({})", id_key))?;
    let text = String::from_utf8_lossy(&bytes);
    let resp: AccessResponse = serde_json::from_str(&text).with_context(|| {
        format!(
            "could not parse access API response: {}",
            &text[..text.len().min(300)]
        )
    })?;

    if resp.threat_protection_triggered == Some(true) {
        bail!(
            "site triggered threat protection{} - try again in a browser first",
            resp.location
                .as_deref()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default()
        );
    }
    if resp.success == Some(false) {
        bail!(
            "access API refused: {}",
            resp.message.as_deref().unwrap_or(
                "unknown error (token expired? just re-run, page is refetched every time)"
            )
        );
    }
    Ok(resp)
}

/// Pick a stream URL by requested height ("480", "480p", "highest"/empty = best available).
/// Returns (quality label, playlist URL). Premium-locked qualities come back null
/// from the API and are skipped with a warning printed by the caller.
pub fn select_stream(access: &AccessResponse, requested: Option<&str>) -> Result<(String, Url)> {
    let streams = access
        .streams
        .as_ref()
        .context("access API returned no streams")?;
    let mut available: Vec<(u32, String)> = streams
        .iter()
        .filter_map(
            |(k, v)| match (k.trim().trim_end_matches('p').parse::<u32>(), v) {
                (Ok(h), Some(u)) if !u.trim().is_empty() => Some((h, u.clone())),
                _ => None,
            },
        )
        .collect();
    available.sort_by_key(|(h, _)| *h);

    if available.is_empty() {
        bail!("no downloadable streams (all qualities may be Premium-only for guests)");
    }

    let wanted: Option<u32> = requested.and_then(|r| {
        let r = r.trim().to_lowercase();
        if r == "highest" || r == "auto" || r.is_empty() {
            None
        } else {
            r.trim_end_matches('p').parse().ok()
        }
    });

    let (height, url_str) = match wanted {
        Some(w) => match available.iter().find(|(h, _)| *h == w) {
            Some((h, u)) => (*h, u.clone()),
            None => {
                let (h, u) = available.last().unwrap();
                eprintln!(
                    "note: {}p is not available for this account (Premium?), falling back to {}p",
                    w, h
                );
                (*h, u.clone())
            }
        },
        None => {
            let (h, u) = available.last().unwrap();
            (*h, u.clone())
        }
    };
    let url = Url::parse(&url_str).with_context(|| format!("bad stream URL: {url_str}"))?;
    Ok((format!("{height}p"), url))
}

fn language_aliases(code: &str) -> Vec<&'static str> {
    match code {
        "ar" => vec!["arabic", "ar"],
        "en" => vec!["english", "en"],
        "fr" => vec!["french", "fr"],
        "es" => vec!["spanish", "es"],
        "de" => vec!["german", "de"],
        "pt" => vec!["portuguese", "pt"],
        "it" => vec!["italian", "it"],
        "tr" => vec!["turkish", "tr"],
        "ru" => vec!["russian", "ru"],
        "hi" => vec!["hindi", "hi"],
        "ja" => vec!["japanese", "ja"],
        "ko" => vec!["korean", "ko"],
        "zh" => vec!["chinese", "zh"],
        "nl" => vec!["dutch", "nl"],
        "pl" => vec!["polish", "pl"],
        "sv" => vec!["swedish", "sv"],
        "id" => vec!["indonesian", "id"],
        "fa" => vec!["persian", "fa"],
        "he" => vec!["hebrew", "he"],
        other => {
            // Unknown code: match the literal string.
            // Leak a static-ish match via lowercase containment below using `other` itself.
            vec![]
                .into_iter()
                .chain(std::iter::once(match other {
                    _ => "",
                }))
                .filter(|s| !s.is_empty())
                .collect()
        }
    }
}

/// Choose a subtitle track by language code/name. Returns (short code, resolved URL).
pub fn pick_subtitle(
    access: &AccessResponse,
    origin: &str,
    lang_arg: &str,
) -> Option<(String, Url)> {
    let lang = lang_arg.trim().to_lowercase();
    if lang.is_empty() || lang == "none" || lang == "off" || lang == "no" {
        return None;
    }
    let subs = access.subtitles.as_ref()?;
    let aliases = language_aliases(&lang);
    let matches = |entry_lang: &str| -> bool {
        let l = entry_lang.to_lowercase();
        if l == lang {
            return true;
        }
        aliases.iter().any(|a| l.contains(a)) || l.contains(&lang)
    };
    let chosen = subs
        .iter()
        .find(|s| matches(&s.language) && s.file_str().is_some())?;

    let url = resolve_subtitle_url(origin, chosen)?;
    Some((lang, url))
}

fn resolve_subtitle_url(origin: &str, sub: &SubtitleRaw) -> Option<Url> {
    let file = sub.file_str()?;
    let base = Url::parse(origin).ok()?;
    let mut url = if file.starts_with("http://") || file.starts_with("https://") {
        Url::parse(file).ok()?
    } else {
        base.join(file).ok()?
    };
    if let Some(prefix) = sub.prefix_str() {
        url.query_pairs_mut().append_pair("prefix", prefix);
    }
    Some(url)
}
