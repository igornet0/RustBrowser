//! Built-in media plugin: scan a rendered page for media and download it.
//!
//! The scan runs a small page script that walks `<video>`, `<audio>`, `<img>`,
//! `<picture>` and resource-timing entries and returns a list of candidate
//! URLs. Each candidate carries a `downloadable` flag: blob / MediaSource URLs
//! (streamed content) are reported but cannot be fetched as files.
//!
//! Downloading reuses the session's cookies and an optional `Referer`. Files are
//! streamed to `<automation-data>/downloads/<session>/`. Format conversion to
//! mp3/mp4 is delegated to a system `ffmpeg` binary when present; without it
//! the original bytes are kept and the request fails with a clear message.

use crate::api::RenderError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;

pub const DEFAULT_MEDIA_SCAN_TIMEOUT_MS: u64 = 60_000;
pub const MAX_MEDIA_SCAN_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MEDIA_SETTLE_MS: u64 = 1_200;
pub const MAX_MEDIA_ITEMS: usize = 1_000;
pub const MAX_MEDIA_URL_LENGTH: usize = 8_192;
pub const DEFAULT_MEDIA_DOWNLOAD_TIMEOUT_MS: u64 = 600_000;
pub const MAX_MEDIA_DOWNLOAD_TIMEOUT_MS: u64 = 3_600_000;
/// Hard cap on a single downloaded file (2 GiB).
pub const MAX_MEDIA_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    Audio,
    Image,
    Other,
}

/// `POST /sessions/{id}/media/scan`
#[derive(Debug, Clone, Deserialize)]
pub struct MediaScanRequest {
    pub url: String,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub include_images: Option<bool>,
    #[serde(default)]
    pub include_video: Option<bool>,
    #[serde(default)]
    pub include_audio: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MediaScanJob {
    pub url: Url,
    pub wait: Duration,
    pub include_images: bool,
    pub include_video: bool,
    pub include_audio: bool,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MediaItem {
    pub url: String,
    pub kind: MediaKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    pub source: String,
    pub downloadable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MediaScanResponse {
    pub page_url: String,
    pub final_url: String,
    pub items: Vec<MediaItem>,
    pub elapsed_ms: u64,
}

impl MediaScanRequest {
    pub fn validate(self) -> Result<MediaScanJob, RenderError> {
        let url = crate::api::validate_target_url(&self.url)?;
        let timeout = Duration::from_millis(
            self.timeout_ms
                .unwrap_or(DEFAULT_MEDIA_SCAN_TIMEOUT_MS)
                .clamp(5_000, MAX_MEDIA_SCAN_TIMEOUT_MS),
        );
        let wait = Duration::from_millis(
            self.wait_ms
                .unwrap_or(DEFAULT_MEDIA_SETTLE_MS)
                .min(30_000),
        );
        Ok(MediaScanJob {
            url,
            wait,
            include_images: self.include_images.unwrap_or(true),
            include_video: self.include_video.unwrap_or(true),
            include_audio: self.include_audio.unwrap_or(true),
            timeout,
        })
    }
}

/// Page-side scan definition. Kept as a raw string so the JavaScript is not
/// escape-processed; the caller injects the `CFG` object and invokes it.
/// The script uses only single-quoted strings and no backslashes.
const MEDIA_SCAN_DEFS: &str = r#"window.__rbMediaScanStart = function (CFG) {
  const S = window.__rbMediaScan = { done: false, items: [], error: null, final_url: location.href };
  try {
    const seen = {};
    const items = [];
    const abs = function (u) { try { return new URL(u, location.href).href; } catch (e) { return null; } };
    const extOf = function (u) {
      try {
        const p = new URL(u, location.href).pathname;
        const i = p.lastIndexOf('.');
        return i >= 0 ? p.slice(i + 1).toLowerCase() : '';
      } catch (e) { return ''; }
    };
    const VEX = ['mp4','webm','mkv','mov','m4v','ogv','m3u8','mpd'];
    const AEX = ['mp3','m4a','aac','ogg','oga','opus','wav','flac'];
    const IEX = ['png','jpg','jpeg','gif','webp','avif','bmp','svg','heic','ico'];
    const kindOf = function (u, hint) {
      if (hint) return hint;
      const e = extOf(u);
      if (VEX.indexOf(e) >= 0) return 'video';
      if (AEX.indexOf(e) >= 0) return 'audio';
      if (IEX.indexOf(e) >= 0) return 'image';
      return 'other';
    };
    const add = function (raw, kind, source, extra) {
      if (!raw) return;
      const url = abs(raw);
      if (!url) return;
      if (url.slice(0, 5).toLowerCase() === 'data:') return;
      if (seen[url]) return;
      seen[url] = true;
      const blocked = url.slice(0, 5) === 'blob:' || url.slice(0, 11) === 'mediasource:';
      const item = {
        url: url,
        kind: kindOf(url, kind),
        source: source,
        downloadable: !blocked,
        reason: blocked ? 'streamed via MediaSource / blob (not a direct file)' : null
      };
      if (extra) { for (const k in extra) { if (extra[k] !== null && extra[k] !== undefined) item[k] = extra[k]; } }
      items.push(item);
    };
    const srcsetBest = function (srcset) {
      if (!srcset) return null;
      let best = null, bestW = -1;
      const parts = srcset.split(',');
      for (let i = 0; i < parts.length; i++) {
        const seg = parts[i].trim().split(' ').filter(function (x) { return x.length > 0; });
        if (!seg.length) continue;
        let w = 0;
        if (seg.length > 1) {
          const d = seg[1];
          if (d.charAt(d.length - 1) === 'w') w = parseInt(d, 10) || 0;
        }
        if (w > bestW) { bestW = w; best = seg[0]; }
      }
      return best;
    };
    document.querySelectorAll('video').forEach(function (v) {
      const extra = { width: v.videoWidth || null, height: v.videoHeight || null,
        duration_secs: isFinite(v.duration) ? v.duration : null };
      if (v.currentSrc) add(v.currentSrc, 'video', 'dom-video', extra);
      if (v.src) add(v.src, 'video', 'dom-video', extra);
      v.querySelectorAll('source').forEach(function (s) { add(s.src, 'video', 'dom-video-source'); });
      if (v.poster) add(v.poster, 'image', 'video-poster');
    });
    document.querySelectorAll('audio').forEach(function (a) {
      const extra = { duration_secs: isFinite(a.duration) ? a.duration : null };
      if (a.currentSrc) add(a.currentSrc, 'audio', 'dom-audio', extra);
      if (a.src) add(a.src, 'audio', 'dom-audio', extra);
      a.querySelectorAll('source').forEach(function (s) { add(s.src, 'audio', 'dom-audio-source'); });
    });
    if (CFG.includeImages) {
      document.querySelectorAll('img').forEach(function (img) {
        const extra = { width: img.naturalWidth || null, height: img.naturalHeight || null };
        if (img.currentSrc) add(img.currentSrc, 'image', 'dom-img', extra);
        const best = srcsetBest(img.getAttribute('srcset'));
        if (best) add(best, 'image', 'dom-img-srcset', extra);
      });
      document.querySelectorAll('picture source').forEach(function (s) {
        const best = srcsetBest(s.getAttribute('srcset'));
        if (best) add(best, 'image', 'picture-source');
      });
      document.querySelectorAll('meta[property="og:image"], meta[name="og:image"], meta[name="twitter:image"]').forEach(function (m) {
        add(m.getAttribute('content'), 'image', 'meta-og');
      });
    }
    if (CFG.includeVideo) {
      document.querySelectorAll('meta[property="og:video"], meta[property="og:video:url"], meta[name="twitter:player:stream"]').forEach(function (m) {
        add(m.getAttribute('content'), 'video', 'meta-og-video');
      });
    }
    try {
      const entries = performance.getEntriesByType('resource');
      for (let i = 0; i < entries.length; i++) {
        const name = entries[i].name;
        const type = (entries[i].initiatorType || '').toLowerCase();
        const k = kindOf(name, null);
        if (k === 'video' || k === 'audio') add(name, k, 'resource-timing');
        else if (k === 'image' && CFG.includeImages && type === 'img') add(name, 'image', 'resource-timing');
      }
    } catch (e) {}
    const keep = function (it) {
      if (it.kind === 'image') return CFG.includeImages;
      if (it.kind === 'video') return CFG.includeVideo;
      if (it.kind === 'audio') return CFG.includeAudio;
      return true;
    };
    S.items = items.filter(keep).slice(0, 1000);
    S.final_url = location.href;
    S.done = true;
  } catch (e) {
    S.error = String(e && e.message ? e.message : e);
    S.done = true;
  }
};"#;

/// Build the setup script evaluated in the media tab. Defines and immediately
/// invokes the scan with the requested filters.
pub fn media_scan_setup_script(job: &MediaScanJob) -> String {
    let cfg = serde_json::to_string(&json!({
        "includeImages": job.include_images,
        "includeVideo": job.include_video,
        "includeAudio": job.include_audio,
    }))
    .unwrap_or_else(|_| "{}".into());
    format!("{MEDIA_SCAN_DEFS};window.__rbMediaScanStart({cfg});true;")
}

/// Returns the finished scan object, or `null` while it is still running.
pub fn media_scan_poll_script() -> &'static str {
    "(window.__rbMediaScan && window.__rbMediaScan.done) ? window.__rbMediaScan : null"
}

/// Convert the JSON written by the scan into typed items.
pub fn parse_media_items(value: &Value) -> Result<Vec<MediaItem>, String> {
    let arr = value
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "media scan returned no items".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for raw in arr {
        let url = raw
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if url.is_empty() || url.len() > MAX_MEDIA_URL_LENGTH {
            continue;
        }
        let kind = match raw.get("kind").and_then(Value::as_str).unwrap_or("other") {
            "video" => MediaKind::Video,
            "audio" => MediaKind::Audio,
            "image" => MediaKind::Image,
            _ => MediaKind::Other,
        };
        out.push(MediaItem {
            url,
            kind,
            mime: raw.get("mime").and_then(Value::as_str).map(str::to_string),
            width: json_u32(raw.get("width")),
            height: json_u32(raw.get("height")),
            duration_secs: raw.get("duration_secs").and_then(Value::as_f64),
            source: raw
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            downloadable: raw
                .get("downloadable")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            reason: raw.get("reason").and_then(Value::as_str).map(str::to_string),
        });
        if out.len() >= MAX_MEDIA_ITEMS {
            break;
        }
    }
    Ok(out)
}

fn json_u32(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n as u64)
        })
        .and_then(|n| u32::try_from(n).ok())
}

/// Output format for a download. `Original` keeps the source bytes; `Mp4` and
/// `Mp3` require a system `ffmpeg` to transcode or remux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadFormat {
    Original,
    Mp4,
    Mp3,
}

/// `POST /sessions/{id}/media/download`
#[derive(Debug, Clone, Deserialize)]
pub struct MediaDownloadRequest {
    pub url: String,
    #[serde(default)]
    pub page_url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub format: Option<DownloadFormat>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// A validated download (network + naming), with the output directory supplied
/// by the HTTP layer.
#[derive(Debug, Clone)]
pub struct ValidatedMediaDownload {
    pub url: Url,
    pub page_url: Option<Url>,
    pub filename: Option<String>,
    pub format: DownloadFormat,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaDownloadResult {
    pub url: String,
    pub saved_path: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub format: DownloadFormat,
    pub converted: bool,
    pub elapsed_ms: u64,
}

impl MediaDownloadRequest {
    pub fn validate(self) -> Result<ValidatedMediaDownload, RenderError> {
        let url = crate::api::validate_target_url(&self.url)?;
        let page_url = match self.page_url {
            Some(page) => Some(crate::api::validate_target_url(&page)?),
            None => None,
        };
        let filename = match self.filename {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.len() > 200
                    || trimmed.contains('/')
                    || trimmed.contains('\\')
                    || trimmed.contains("..")
                    || trimmed.chars().any(|c| c.is_control())
                {
                    return Err(RenderError::BadRequest("invalid filename".into()));
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => None,
        };
        let timeout = Duration::from_millis(
            self.timeout_ms
                .unwrap_or(DEFAULT_MEDIA_DOWNLOAD_TIMEOUT_MS)
                .clamp(10_000, MAX_MEDIA_DOWNLOAD_TIMEOUT_MS),
        );
        Ok(ValidatedMediaDownload {
            url,
            page_url,
            filename,
            format: self.format.unwrap_or(DownloadFormat::Original),
            timeout,
        })
    }
}

/// Download a media URL to `output_dir`, attaching the session's cookies and an
/// optional `Referer`. Blocking; callers run it on a dedicated thread.
pub fn download_media(
    job: &ValidatedMediaDownload,
    cookies: &[browser_ipc::CookieInfo],
    output_dir: &Path,
) -> Result<MediaDownloadResult, String> {
    let started = Instant::now();
    std::fs::create_dir_all(output_dir)
        .map_err(|e| format!("create {}: {e}", output_dir.display()))?;

    let client = reqwest::blocking::Client::builder()
        .timeout(job.timeout)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| format!("client: {e}"))?;

    let mut request = client.get(job.url.as_str());
    if let Some(page) = &job.page_url {
        request = request.header(reqwest::header::REFERER, page.as_str());
    }
    let cookie_header = crate::cookie_header(&job.url, cookies);
    if !cookie_header.is_empty() {
        request = request.header(reqwest::header::COOKIE, cookie_header);
    }
    let mut response = request
        .header(reqwest::header::ACCEPT, "*/*")
        .send()
        .map_err(|e| format!("request: {e}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(len) = response.content_length() {
        if len > MAX_MEDIA_DOWNLOAD_BYTES {
            return Err(format!("file is too large: {len} bytes"));
        }
    }

    let ext = guess_extension(&job.url, content_type.as_deref());
    let filename = sanitize_filename(job.filename.as_deref(), &job.url, &ext);
    let dest = unique_path(output_dir, &filename);
    let part = dest.with_extension(format!(
        "{}.part",
        dest.extension().and_then(|e| e.to_str()).unwrap_or("bin")
    ));

    let mut file = std::fs::File::create(&part)
        .map_err(|e| format!("create {}: {e}", part.display()))?;
    let written = std::io::copy(
        &mut std::io::Read::take(&mut response, MAX_MEDIA_DOWNLOAD_BYTES + 1),
        &mut file,
    )
    .map_err(|e| format!("download: {e}"))?;
    drop(file);
    if written > MAX_MEDIA_DOWNLOAD_BYTES {
        let _ = std::fs::remove_file(&part);
        return Err(format!(
            "file is larger than {MAX_MEDIA_DOWNLOAD_BYTES} bytes"
        ));
    }
    std::fs::rename(&part, &dest).map_err(|e| format!("rename: {e}"))?;

    let mut format_out = DownloadFormat::Original;
    let mut converted = false;
    let final_path = match job.format {
        DownloadFormat::Original => dest.clone(),
        DownloadFormat::Mp4 | DownloadFormat::Mp3 => match convert_with_ffmpeg(&dest, job.format) {
            Ok(path) => {
                converted = true;
                format_out = job.format;
                if path != dest {
                    let _ = std::fs::remove_file(&dest);
                }
                path
            }
            Err(e) => {
                return Err(format!(
                    "conversion failed: {e}; original saved at {}",
                    dest.display()
                ))
            }
        },
    };

    Ok(MediaDownloadResult {
        url: job.url.to_string(),
        saved_path: final_path.display().to_string(),
        bytes: written,
        content_type,
        format: format_out,
        converted,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn convert_with_ffmpeg(input: &Path, format: DownloadFormat) -> Result<PathBuf, String> {
    let ffmpeg = find_ffmpeg()
        .ok_or_else(|| "ffmpeg is not installed (needed for mp3/mp4 conversion)".to_string())?;
    let output = match format {
        DownloadFormat::Mp3 => input.with_extension("mp3"),
        DownloadFormat::Mp4 => input.with_extension("mp4"),
        DownloadFormat::Original => return Ok(input.to_path_buf()),
    };
    if output == input {
        return Ok(input.to_path_buf());
    }
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.arg("-y").arg("-i").arg(input);
    match format {
        DownloadFormat::Mp3 => {
            cmd.arg("-vn").arg("-acodec").arg("libmp3lame").arg("-q:a").arg("2");
        }
        DownloadFormat::Mp4 => {
            cmd.arg("-c").arg("copy").arg("-movflags").arg("+faststart");
        }
        DownloadFormat::Original => unreachable!(),
    }
    cmd.arg(&output)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let result = cmd.output().map_err(|e| format!("spawn ffmpeg: {e}"))?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(400)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return Err(format!("ffmpeg failed: {tail}"));
    }
    if !output.exists() {
        return Err("ffmpeg produced no output".into());
    }
    Ok(output)
}

fn find_ffmpeg() -> Option<PathBuf> {
    static FFMPEG: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FFMPEG
        .get_or_init(|| {
            let candidate = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
            let path = std::env::var_os("PATH")?;
            for dir in std::env::split_paths(&path) {
                let candidate_path = dir.join(candidate);
                if candidate_path.is_file() {
                    return Some(candidate_path);
                }
            }
            None
        })
        .clone()
}

fn guess_extension(url: &Url, content_type: Option<&str>) -> String {
    if let Some(ct) = content_type {
        let ct = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let ext = match ct.as_str() {
            "video/mp4" => "mp4",
            "video/webm" => "webm",
            "video/quicktime" => "mov",
            "audio/mpeg" | "audio/mp3" => "mp3",
            "audio/mp4" | "audio/x-m4a" => "m4a",
            "audio/ogg" => "ogg",
            "audio/wav" | "audio/x-wav" => "wav",
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/avif" => "avif",
            "image/svg+xml" => "svg",
            _ => "",
        };
        if !ext.is_empty() {
            return ext.to_string();
        }
    }
    url.path_segments()
        .and_then(|segments| segments.last())
        .and_then(|file| file.rsplit_once('.').map(|(_, ext)| ext))
        .map(|ext| ext.to_ascii_lowercase())
        .filter(|ext| ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "bin".into())
}

fn sanitize_filename(explicit: Option<&str>, url: &Url, ext: &str) -> String {
    let mut name = explicit.map(str::to_string).unwrap_or_else(|| {
        url.path_segments()
            .and_then(|segments| segments.last())
            .filter(|s| !s.is_empty())
            .unwrap_or("media")
            .to_string()
    });
    if let Some((_, last)) = name.rsplit_once('/') {
        name = last.to_string();
    }
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.trim().trim_start_matches('.').trim();
    if trimmed.is_empty() {
        format!("media.{ext}")
    } else if Path::new(trimmed).extension().is_none() {
        format!("{trimmed}.{ext}")
    } else {
        trimmed.to_string()
    }
}

fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("bin");
    for i in 1..10_000 {
        let p = dir.join(format!("{stem}-{i}.{ext}"));
        if !p.exists() {
            return p;
        }
    }
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("{stem}-{n}.{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(url: &str) -> MediaScanRequest {
        MediaScanRequest {
            url: url.into(),
            wait_ms: None,
            include_images: None,
            include_video: None,
            include_audio: None,
            timeout_ms: None,
        }
    }

    #[test]
    fn scan_validation_clamps_and_rejects_private() {
        assert!(scan("http://127.0.0.1/").validate().is_err());
        let job = MediaScanRequest {
            wait_ms: Some(999_999),
            timeout_ms: Some(u64::MAX),
            ..scan("https://example.com/")
        }
        .validate()
        .unwrap();
        assert_eq!(job.timeout, Duration::from_millis(MAX_MEDIA_SCAN_TIMEOUT_MS));
        assert_eq!(job.wait, Duration::from_millis(30_000));
        assert!(job.include_images && job.include_video && job.include_audio);
    }

    #[test]
    fn download_validation_rejects_bad_filenames() {
        let bad = MediaDownloadRequest {
            url: "https://example.com/a.mp4".into(),
            page_url: None,
            filename: Some("../evil".into()),
            format: None,
            timeout_ms: None,
        };
        assert!(bad.validate().is_err());

        let ok = MediaDownloadRequest {
            url: "https://example.com/a.mp4".into(),
            page_url: Some("https://example.com/".into()),
            filename: Some("clip.mp4".into()),
            format: Some(DownloadFormat::Mp3),
            timeout_ms: None,
        }
        .validate()
        .unwrap();
        assert_eq!(ok.format, DownloadFormat::Mp3);
        assert_eq!(ok.filename.as_deref(), Some("clip.mp4"));
    }

    #[test]
    fn parses_scan_items_and_filters_floats() {
        let value = json!({
            "final_url": "https://example.com/final",
            "items": [
                { "url": "https://cdn.example.com/v.mp4", "kind": "video", "width": 1920.0, "height": 1080.0, "source": "dom-video", "downloadable": true },
                { "url": "blob:https://example.com/abc", "kind": "video", "source": "dom-video", "downloadable": false, "reason": "streamed via MediaSource / blob (not a direct file)" },
                { "url": "https://cdn.example.com/a.jpg", "kind": "image", "source": "dom-img", "downloadable": true }
            ]
        });
        let items = parse_media_items(&value).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].width, Some(1920));
        assert_eq!(items[0].height, Some(1080));
        assert_eq!(items[1].kind, MediaKind::Video);
        assert!(!items[1].downloadable);
        assert_eq!(items[2].kind, MediaKind::Image);
    }

    #[test]
    fn extension_guessing() {
        let url = Url::parse("https://example.com/a.mp4?x=1").unwrap();
        assert_eq!(guess_extension(&url, None), "mp4");
        assert_eq!(guess_extension(&url, Some("audio/mpeg; charset=x")), "mp3");
        let no_ext = Url::parse("https://example.com/stream").unwrap();
        assert_eq!(guess_extension(&no_ext, Some("image/png")), "png");
        assert_eq!(guess_extension(&no_ext, None), "bin");
    }

    #[test]
    fn filename_sanitization_blocks_traversal() {
        let url = Url::parse("https://example.com/dir/clip.mp4").unwrap();
        let name = sanitize_filename(Some("../../etc/passwd"), &url, "mp4");
        assert!(!name.contains('/'));
        assert!(!name.starts_with('.'));

        assert_eq!(sanitize_filename(None, &url, "mp4"), "clip.mp4");
        assert_eq!(sanitize_filename(Some("clip.webm"), &url, "mp4"), "clip.webm");
    }

    #[test]
    fn setup_script_embeds_filters() {
        let job = MediaScanRequest {
            include_images: Some(false),
            include_video: Some(true),
            include_audio: Some(false),
            ..scan("https://example.com/")
        }
        .validate()
        .unwrap();
        let script = media_scan_setup_script(&job);
        assert!(script.contains("__rbMediaScanStart"));
        assert!(script.contains("includeImages\":false"));
        assert!(script.contains("includeVideo\":true"));
        assert!(script.contains("includeAudio\":false"));
    }
}
