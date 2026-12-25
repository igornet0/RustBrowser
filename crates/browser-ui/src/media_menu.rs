//! Toolbar media-download menu: detect started playback and offer format/quality.

use browser_profile::{DownloadPostprocess, DownloadSpec, YtDlpFormat};
use serde_json::Value;
use url::Url;

pub const MEDIA_PROBE_SCRIPT: &str =
    "window.__rbMediaPlayback ? window.__rbMediaPlayback() : null";
pub const MEDIA_EXPORT_POLL_SCRIPT: &str =
    "window.__rbMediaExportPoll ? window.__rbMediaExportPoll() : {status:'idle'}";

pub fn media_export_start_script(url: &str) -> String {
    format!(
        "window.__rbMediaExportStart ? window.__rbMediaExportStart({}) : false",
        serde_json::to_string(url).unwrap_or_else(|_| "''".into())
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaFormat {
    Original,
    Mp4,
    Mp3,
}

impl MediaFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Mp4 => "MP4",
            Self::Mp3 => "MP3",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaChoice {
    pub label: String,
    pub kind: MediaChoiceKind,
    pub url: String,
    pub audio_url: Option<String>,
    pub height: Option<u32>,
    pub via_blob: bool,
    pub via_ytdlp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaChoiceKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, Default)]
pub struct MediaPlayback {
    pub active: bool,
    pub page_url: String,
    pub title: String,
    pub choices: Vec<MediaChoice>,
}

pub fn parse_playback(value: &Value) -> MediaPlayback {
    let mut playback = MediaPlayback {
        active: value.get("active").and_then(Value::as_bool).unwrap_or(false),
        page_url: value
            .get("pageUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        choices: Vec::new(),
    };

    if let Some(youtube) = value.get("youtube").filter(|v| !v.is_null()) {
        if let Some(title) = youtube.get("title").and_then(Value::as_str) {
            if !title.is_empty() {
                playback.title = title.to_string();
            }
        }
        push_youtube_choices(&mut playback, youtube);
    }

    if playback.choices.is_empty() && youtube_page(&playback.page_url) {
        playback.choices.push(MediaChoice {
            label: "YouTube".into(),
            kind: MediaChoiceKind::Video,
            url: playback.page_url.clone(),
            audio_url: None,
            height: None,
            via_blob: false,
            via_ytdlp: true,
        });
    }

    if playback.choices.is_empty() {
        if let Some(items) = value.get("items").and_then(Value::as_array) {
            for item in items {
                push_element_choices(&mut playback, item);
            }
        }
    }

    playback.active = playback.active && !playback.choices.is_empty();
    playback
}

fn youtube_page(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("youtube.com/") || lower.contains("youtu.be/") || lower.contains("youtube-nocookie.com/")
}

fn push_youtube_choices(playback: &mut MediaPlayback, youtube: &Value) {
    if let Some(formats) = youtube.get("progressive").and_then(Value::as_array) {
        for fmt in formats {
            if let Some(choice) = choice_from_format(fmt, MediaChoiceKind::Video, None) {
                playback.choices.push(choice);
            }
        }
    }
    let audio = best_audio(youtube.get("audios").and_then(Value::as_array));
    if let Some(formats) = youtube.get("videos").and_then(Value::as_array) {
        for fmt in formats {
            if let Some(choice) =
                choice_from_format(fmt, MediaChoiceKind::Video, audio.as_deref())
            {
                if !playback.choices.iter().any(|existing| existing.url == choice.url) {
                    playback.choices.push(choice);
                }
            }
        }
    }
    if let Some(audios) = youtube.get("audios").and_then(Value::as_array) {
        for fmt in audios {
            if let Some(choice) = choice_from_format(fmt, MediaChoiceKind::Audio, None) {
                playback.choices.push(choice);
            }
        }
    }
    playback.choices.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| a.label.cmp(&b.label))
    });
}

fn push_element_choices(playback: &mut MediaPlayback, item: &Value) {
    let kind = match item.get("kind").and_then(Value::as_str) {
        Some("audio") => MediaChoiceKind::Audio,
        _ => MediaChoiceKind::Video,
    };
    let height = json_u32(item.get("height"));
    if let Some(sources) = item.get("sources").and_then(Value::as_array) {
        for source in sources {
            let Some(url) = source.get("url").and_then(Value::as_str) else {
                continue;
            };
            if !downloadable(url) {
                continue;
            }
            let source_height = json_u32(source.get("height")).or(height);
            let mime = source.get("mime").and_then(Value::as_str).unwrap_or("");
            playback.choices.push(MediaChoice {
                label: quality_label(kind, source_height, mime),
                kind,
                url: url.to_string(),
                audio_url: None,
                height: source_height,
                via_blob: is_blob(url),
                via_ytdlp: false,
            });
        }
    }
    // Prefer direct files; keep a blob capture only when nothing else is available.
    if playback
        .choices
        .iter()
        .any(|choice| choice.kind == kind && !choice.via_blob)
    {
        playback.choices.retain(|choice| choice.kind != kind || !choice.via_blob);
    }
}

fn choice_from_format(
    fmt: &Value,
    kind: MediaChoiceKind,
    audio_url: Option<&str>,
) -> Option<MediaChoice> {
    let url = fmt.get("url").and_then(Value::as_str)?;
    if !downloadable(url) {
        return None;
    }
    let height = json_u32(fmt.get("height"));
    let mime = fmt.get("mime").and_then(Value::as_str).unwrap_or("");
    let quality = fmt
        .get("quality")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| quality_label(kind, height, mime));
    Some(MediaChoice {
        label: quality,
        kind,
        url: url.to_string(),
        audio_url: audio_url.map(str::to_string),
        height,
        via_blob: false,
        via_ytdlp: false,
    })
}

fn best_audio(audios: Option<&Vec<Value>>) -> Option<String> {
    let audios = audios?;
    audios
        .iter()
        .filter_map(|fmt| {
            let url = fmt.get("url").and_then(Value::as_str)?;
            if !downloadable(url) {
                return None;
            }
            let bitrate = fmt.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
            Some((bitrate, url.to_string()))
        })
        .max_by_key(|(bitrate, _)| *bitrate)
        .map(|(_, url)| url)
}

fn quality_label(kind: MediaChoiceKind, height: Option<u32>, mime: &str) -> String {
    match kind {
        MediaChoiceKind::Audio => {
            if mime.contains("mpeg") || mime.contains("mp3") {
                "Audio · MP3".into()
            } else if mime.contains("mp4") || mime.contains("m4a") {
                "Audio · M4A".into()
            } else if mime.contains("webm") {
                "Audio · WebM".into()
            } else {
                "Track".into()
            }
        }
        MediaChoiceKind::Video => height
            .map(|h| format!("{h}p"))
            .unwrap_or_else(|| "Current".into()),
    }
}

fn downloadable(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ((lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("blob:"))
        && Url::parse(url).is_ok())
        || lower.starts_with("blob:")
}

fn is_blob(url: &str) -> bool {
    url.to_ascii_lowercase().starts_with("blob:")
}

fn json_u32(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| value.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64))
        .and_then(|n| u32::try_from(n).ok())
}

pub fn download_spec(
    playback: &MediaPlayback,
    choice: &MediaChoice,
    format: MediaFormat,
    cookie_header: Option<String>,
) -> Result<DownloadSpec, String> {
    let url = Url::parse(&choice.url).or_else(|_| Url::parse(&playback.page_url)).map_err(|e| e.to_string())?;
    let stem = sanitize_stem(&playback.title);
    if choice.via_ytdlp {
        let ytdlp = match format {
            MediaFormat::Mp3 => YtDlpFormat::Mp3,
            MediaFormat::Mp4 => YtDlpFormat::Mp4,
            MediaFormat::Original => YtDlpFormat::Original,
        };
        let ext = if format == MediaFormat::Mp3 { "mp3" } else { "mp4" };
        return Ok(DownloadSpec {
            url,
            filename: Some(format!("{stem}.{ext}")),
            referer: if playback.page_url.is_empty() {
                None
            } else {
                Some(playback.page_url.clone())
            },
            cookie_header,
            postprocess: DownloadPostprocess::YtDlp { format: ytdlp },
        });
    }
    let postprocess = match (choice.kind, format, choice.audio_url.as_deref()) {
        (MediaChoiceKind::Audio, MediaFormat::Mp3, _) => DownloadPostprocess::ToMp3,
        (MediaChoiceKind::Audio, MediaFormat::Mp4, _) => DownloadPostprocess::ToMp4,
        (MediaChoiceKind::Video, MediaFormat::Mp3, _) => DownloadPostprocess::ToMp3,
        (MediaChoiceKind::Video, MediaFormat::Mp4, Some(audio)) => DownloadPostprocess::MuxMp4 {
            audio_url: Url::parse(audio).map_err(|e| e.to_string())?,
            audio_cookie_header: cookie_header.clone(),
        },
        (MediaChoiceKind::Video, MediaFormat::Mp4, None) => DownloadPostprocess::ToMp4,
        (MediaChoiceKind::Video, MediaFormat::Original, Some(audio)) => {
            DownloadPostprocess::MuxMp4 {
                audio_url: Url::parse(audio).map_err(|e| e.to_string())?,
                audio_cookie_header: cookie_header.clone(),
            }
        }
        _ => DownloadPostprocess::None,
    };
    let ext = match format {
        MediaFormat::Mp3 => "mp3",
        MediaFormat::Mp4 => "mp4",
        MediaFormat::Original => guess_ext(&choice.url, choice.kind),
    };
    let quality = choice
        .height
        .map(|h| format!(".{h}p"))
        .unwrap_or_default();
    Ok(DownloadSpec {
        url,
        filename: Some(format!("{stem}{quality}.{ext}")),
        referer: if playback.page_url.is_empty() {
            None
        } else {
            Some(playback.page_url.clone())
        },
        cookie_header,
        postprocess,
    })
}

fn guess_ext(url: &str, kind: MediaChoiceKind) -> &'static str {
    let lower = url.to_ascii_lowercase();
    if lower.contains(".webm") || lower.contains("mime=video%2fwebm") || lower.contains("mime=audio%2fwebm")
    {
        "webm"
    } else if kind == MediaChoiceKind::Audio {
        "m4a"
    } else {
        "mp4"
    }
}

fn sanitize_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "media".into()
    } else {
        trimmed.chars().take(80).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_started_video_sources() {
        let value = json!({
            "active": true,
            "pageUrl": "https://example.com/watch",
            "title": "Clip",
            "items": [{
                "kind": "video",
                "height": 720,
                "sources": [{ "url": "https://cdn.example.com/a.mp4", "mime": "video/mp4", "height": 720 }]
            }]
        });
        let playback = parse_playback(&value);
        assert!(playback.active);
        assert_eq!(playback.choices.len(), 1);
        assert_eq!(playback.choices[0].label, "720p");
    }

    #[test]
    fn youtube_adaptive_video_keeps_audio_pair() {
        let value = json!({
            "active": true,
            "pageUrl": "https://www.youtube.com/watch?v=abc",
            "title": "Song",
            "youtube": {
                "started": true,
                "title": "Song",
                "progressive": [],
                "videos": [{ "url": "https://googlevideo.example/v", "mime": "video/mp4", "height": 720, "quality": "720p" }],
                "audios": [{ "url": "https://googlevideo.example/a", "mime": "audio/mp4", "bitrate": 128000 }]
            }
        });
        let playback = parse_playback(&value);
        assert_eq!(playback.choices[0].audio_url.as_deref(), Some("https://googlevideo.example/a"));
    }

    #[test]
    fn blob_source_is_kept_when_no_http_url() {
        let value = json!({
            "active": true,
            "pageUrl": "https://example.com/watch",
            "title": "Clip",
            "items": [{
                "kind": "video",
                "height": 480,
                "sources": [{ "url": "blob:https://example.com/abc", "mime": "video/mp4", "height": 480 }]
            }]
        });
        let playback = parse_playback(&value);
        assert!(playback.active);
        assert!(playback.choices[0].via_blob);
    }

    #[test]
    fn youtube_without_catalog_uses_ytdlp() {
        let value = json!({
            "active": true,
            "pageUrl": "https://www.youtube.com/watch?v=abc",
            "title": "Song",
            "youtube": { "started": true, "title": "Song", "progressive": [], "videos": [], "audios": [] },
            "items": []
        });
        let playback = parse_playback(&value);
        assert!(playback.active);
        assert!(playback.choices[0].via_ytdlp);
    }
}
