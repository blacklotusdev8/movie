//! Optional ffmpeg remux: TS -> MP4 (faststart, copy codecs). ffmpeg is NOT
//! required: without it the concatenated .ts output is kept as-is.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate ffmpeg: an explicit path wins, then a copy shipped next to the
/// executable (the Windows build ships one), then the PATH.
pub fn find_ffmpeg(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["ffmpeg.exe", "ffmpeg"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let out = Command::new("ffmpeg").arg("-version").output().ok()?;
    if out.status.success() {
        Some(PathBuf::from("ffmpeg"))
    } else {
        None
    }
}

/// ISO 639-2 metadata value for common subtitle languages.
pub fn language_meta(code: &str) -> String {
    match code.to_lowercase().as_str() {
        "ar" | "arabic" => "ara",
        "en" | "english" => "eng",
        "fr" | "french" => "fra",
        "es" | "spanish" => "spa",
        "de" | "german" => "deu",
        "pt" | "portuguese" => "por",
        "it" | "italian" => "ita",
        "tr" | "turkish" => "tur",
        "ru" | "russian" => "rus",
        "hi" | "hindi" => "hin",
        "ja" | "japanese" => "jpn",
        "ko" | "korean" => "kor",
        "zh" | "chinese" => "chi",
        "nl" | "dutch" => "nld",
        "pl" | "polish" => "pol",
        other => other,
    }
    .to_string()
}

/// Remux `input` (.ts) to MP4, optionally embedding a WebVTT subtitle track.
pub async fn remux(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    subtitle: Option<(&Path, &str)>,
) -> Result<()> {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning");
    cmd.arg("-i").arg(input);
    if let Some((sub_path, lang_code)) = subtitle {
        cmd.arg("-i").arg(sub_path);
        cmd.arg("-map").arg("0").arg("-map").arg("1");
        cmd.arg("-c").arg("copy");
        cmd.arg("-c:s").arg("mov_text");
        cmd.arg("-metadata:s:s:0")
            .arg(format!("language={}", language_meta(lang_code)));
    } else {
        cmd.arg("-map").arg("0").arg("-c").arg("copy");
    }
    cmd.arg("-movflags").arg("+faststart");
    cmd.arg(output);

    let out = cmd
        .output()
        .await
        .with_context(|| format!("failed to run ffmpeg at {}", ffmpeg.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(12).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!(
            "ffmpeg remux failed (exit {}):\n{}",
            out.status,
            tail.join("\n")
        );
    }
    Ok(())
}
