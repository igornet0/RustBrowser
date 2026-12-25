use crate::migrations;
use browser_core::{BrowserError, BrowserResult};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use tracing::{error, info};
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DownloadId(pub Uuid);

impl DownloadId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for DownloadId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Queued,
    Downloading,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Download {
    pub id: DownloadId,
    pub url: Url,
    pub filename: String,
    pub destination: PathBuf,
    pub progress: f64,
    pub state: DownloadState,
    pub error: Option<String>,
}

/// Optional conversion after the original bytes are saved.
#[derive(Debug, Clone)]
pub enum DownloadPostprocess {
    None,
    ToMp4,
    ToMp3,
    /// Download a second URL and mux both into one MP4 (video + audio).
    MuxMp4 {
        audio_url: Url,
        audio_cookie_header: Option<String>,
    },
    /// Fetch a page URL with the system `yt-dlp` binary.
    YtDlp {
        format: YtDlpFormat,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YtDlpFormat {
    Original,
    Mp4,
    Mp3,
}

/// One download job: URL plus optional cookies, Referer and conversion.
#[derive(Debug, Clone)]
pub struct DownloadSpec {
    pub url: Url,
    pub filename: Option<String>,
    pub referer: Option<String>,
    pub cookie_header: Option<String>,
    pub postprocess: DownloadPostprocess,
}

/// Application-level download manager.
///
/// Servo 0.5.0 has no public Content-Disposition download callback.
/// Downloads are started explicitly (toolbar / URL).
pub struct DownloadManager {
    db_path: PathBuf,
    download_dir: Mutex<PathBuf>,
    items: Arc<Mutex<Vec<Download>>>,
}

impl DownloadManager {
    pub fn open(db_path: &Path, download_dir: PathBuf) -> BrowserResult<Self> {
        std::fs::create_dir_all(&download_dir)?;
        let conn =
            Connection::open(db_path).map_err(|e| BrowserError::database(e.to_string()))?;
        migrations::migrate(
            &conn,
            &[
                "CREATE TABLE IF NOT EXISTS downloads (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    destination TEXT NOT NULL,
                    progress REAL NOT NULL,
                    state TEXT NOT NULL,
                    error TEXT
                );",
            ],
        )?;

        let mut stmt = conn
            .prepare(
                "SELECT id, url, filename, destination, progress, state, error FROM downloads
                 ORDER BY rowid DESC",
            )
            .map_err(|e| BrowserError::database(e.to_string()))?;
        let rows = stmt
            .query_map([], map_download)
            .map_err(|e| BrowserError::database(e.to_string()))?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row.map_err(|e| BrowserError::database(e.to_string()))?);
        }

        Ok(Self {
            db_path: db_path.to_path_buf(),
            download_dir: Mutex::new(download_dir),
            items: Arc::new(Mutex::new(items)),
        })
    }

    pub fn download_dir(&self) -> BrowserResult<PathBuf> {
        self.download_dir
            .lock()
            .map(|dir| dir.clone())
            .map_err(|_| BrowserError::database("downloads lock"))
    }

    pub fn set_download_dir(&self, dir: PathBuf) -> BrowserResult<()> {
        std::fs::create_dir_all(&dir)?;
        *self
            .download_dir
            .lock()
            .map_err(|_| BrowserError::database("downloads lock"))? = dir;
        Ok(())
    }

    pub fn list(&self) -> BrowserResult<Vec<Download>> {
        self.items
            .lock()
            .map(|g| g.clone())
            .map_err(|_| BrowserError::database("downloads lock"))
    }

    pub fn start(&self, url: Url) -> BrowserResult<DownloadId> {
        self.start_with(DownloadSpec {
            url,
            filename: None,
            referer: None,
            cookie_header: None,
            postprocess: DownloadPostprocess::None,
        })
    }

    pub fn start_with(&self, spec: DownloadSpec) -> BrowserResult<DownloadId> {
        let filename = spec.filename.clone().unwrap_or_else(|| {
            spec.url
                .path_segments()
                .and_then(|s| s.last())
                .filter(|s| !s.is_empty())
                .unwrap_or("download.bin")
                .to_string()
        });
        let download_dir = self.download_dir()?;
        let destination = unique_path(&download_dir, &filename);
        let id = DownloadId::new();
        let download = Download {
            id,
            url: spec.url.clone(),
            filename,
            destination: destination.clone(),
            progress: 0.0,
            state: DownloadState::Queued,
            error: None,
        };
        persist(&self.db_path, &download)?;
        {
            let mut items = self
                .items
                .lock()
                .map_err(|_| BrowserError::database("downloads lock"))?;
            items.insert(0, download);
        }

        let items = self.items.clone();
        let db_path = self.db_path.clone();
        thread::Builder::new()
            .name("download".into())
            .spawn(move || run_download(id, spec, destination, items, db_path))
            .map_err(|e| BrowserError::Other(e.to_string()))?;
        Ok(id)
    }

    /// Save already-fetched bytes (blob / page capture) and optionally convert.
    pub fn save_bytes(
        &self,
        url: Url,
        filename: String,
        bytes: Vec<u8>,
        postprocess: DownloadPostprocess,
    ) -> BrowserResult<DownloadId> {
        let download_dir = self.download_dir()?;
        let destination = unique_path(&download_dir, &filename);
        let id = DownloadId::new();
        let download = Download {
            id,
            url: url.clone(),
            filename,
            destination: destination.clone(),
            progress: 0.0,
            state: DownloadState::Queued,
            error: None,
        };
        persist(&self.db_path, &download)?;
        {
            let mut items = self
                .items
                .lock()
                .map_err(|_| BrowserError::database("downloads lock"))?;
            items.insert(0, download);
        }
        let items = self.items.clone();
        let db_path = self.db_path.clone();
        let spec = DownloadSpec {
            url,
            filename: None,
            referer: None,
            cookie_header: None,
            postprocess,
        };
        thread::Builder::new()
            .name("download".into())
            .spawn(move || run_saved_bytes(id, spec, destination, bytes, items, db_path))
            .map_err(|e| BrowserError::Other(e.to_string()))?;
        Ok(id)
    }

    pub fn cancel(&self, id: DownloadId) -> BrowserResult<()> {
        let mut items = self
            .items
            .lock()
            .map_err(|_| BrowserError::database("downloads lock"))?;
        if let Some(d) = items.iter_mut().find(|d| d.id == id) {
            if matches!(
                d.state,
                DownloadState::Queued | DownloadState::Downloading
            ) {
                d.state = DownloadState::Cancelled;
                persist(&self.db_path, d)?;
            }
        }
        Ok(())
    }
}

fn run_download(
    id: DownloadId,
    spec: DownloadSpec,
    destination: PathBuf,
    items: Arc<Mutex<Vec<Download>>>,
    db_path: PathBuf,
) {
    let set = |state: DownloadState, progress: f64, error: Option<String>| -> bool {
        let Ok(mut list) = items.lock() else {
            return true;
        };
        let Some(d) = list.iter_mut().find(|d| d.id == id) else {
            return true;
        };
        if d.state == DownloadState::Cancelled {
            return true;
        }
        d.state = state;
        d.progress = progress;
        d.error = error.clone();
        let _ = persist(&db_path, d);
        false
    };

    if set(DownloadState::Downloading, 0.05, None) {
        return;
    }

    if let DownloadPostprocess::YtDlp { format } = spec.postprocess {
        match run_ytdlp(
            &spec.url,
            &destination,
            format,
            spec.cookie_header.as_deref(),
            spec.referer.as_deref(),
        ) {
            Ok(final_path) => complete_download(id, &destination, final_path, &items, &db_path, &set),
            Err(e) => {
                error!(error = %e, "yt-dlp download errors");
                set(DownloadState::Failed, 0.0, Some(e));
            }
        }
        return;
    }

    let client = match reqwest::blocking::Client::builder().use_rustls_tls().build() {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "download errors");
            set(DownloadState::Failed, 0.0, Some(e.to_string()));
            return;
        }
    };

    let bytes = match fetch_bytes(
        &client,
        &spec.url,
        spec.referer.as_deref(),
        spec.cookie_header.as_deref(),
    ) {
        Ok(b) => b,
        Err(e) => {
            error!(error = %e, "download errors");
            set(DownloadState::Failed, 0.0, Some(e));
            return;
        }
    };

    if let Ok(list) = items.lock() {
        if list
            .iter()
            .find(|d| d.id == id)
            .is_some_and(|d| d.state == DownloadState::Cancelled)
        {
            return;
        }
    }

    if let Err(e) = std::fs::write(&destination, &bytes) {
        error!(error = %e, "download errors");
        set(DownloadState::Failed, 0.0, Some(e.to_string()));
        return;
    }

    match finish_download(&client, &spec, &destination) {
        Ok(final_path) => complete_download(id, &destination, final_path, &items, &db_path, &set),
        Err(e) => {
            // Keep the original bytes so a missing converter still leaves a usable file.
            error!(error = %e, "download conversion errors");
            set(
                DownloadState::Completed,
                1.0,
                Some(format!("{e}; original saved at {}", destination.display())),
            );
        }
    }
}

fn run_saved_bytes(
    id: DownloadId,
    spec: DownloadSpec,
    destination: PathBuf,
    bytes: Vec<u8>,
    items: Arc<Mutex<Vec<Download>>>,
    db_path: PathBuf,
) {
    let set = |state: DownloadState, progress: f64, error: Option<String>| -> bool {
        let Ok(mut list) = items.lock() else {
            return true;
        };
        let Some(d) = list.iter_mut().find(|d| d.id == id) else {
            return true;
        };
        if d.state == DownloadState::Cancelled {
            return true;
        }
        d.state = state;
        d.progress = progress;
        d.error = error.clone();
        let _ = persist(&db_path, d);
        false
    };

    if set(DownloadState::Downloading, 0.4, None) {
        return;
    }
    if let Err(e) = std::fs::write(&destination, &bytes) {
        error!(error = %e, "download errors");
        set(DownloadState::Failed, 0.0, Some(e.to_string()));
        return;
    }
    let client = reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .build()
        .ok();
    let finish = match client.as_ref() {
        Some(client) => finish_download(client, &spec, &destination),
        None => Ok(destination.clone()),
    };
    match finish {
        Ok(final_path) => complete_download(id, &destination, final_path, &items, &db_path, &set),
        Err(e) => {
            error!(error = %e, "download conversion errors");
            set(
                DownloadState::Completed,
                1.0,
                Some(format!("{e}; original saved at {}", destination.display())),
            );
        }
    }
}

fn complete_download(
    id: DownloadId,
    destination: &Path,
    final_path: PathBuf,
    items: &Arc<Mutex<Vec<Download>>>,
    db_path: &Path,
    set: &dyn Fn(DownloadState, f64, Option<String>) -> bool,
) {
    if final_path != destination {
        if let Ok(mut list) = items.lock() {
            if let Some(d) = list.iter_mut().find(|d| d.id == id) {
                d.destination = final_path.clone();
                d.filename = final_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&d.filename)
                    .to_string();
                let _ = persist(db_path, d);
            }
        }
    }
    info!(file = %final_path.display(), "download completed");
    set(DownloadState::Completed, 1.0, None);
}

fn fetch_bytes(
    client: &reqwest::blocking::Client,
    url: &Url,
    referer: Option<&str>,
    cookie_header: Option<&str>,
) -> Result<Vec<u8>, String> {
    let mut request = client.get(url.as_str());
    if let Some(referer) = referer.filter(|value| !value.is_empty()) {
        request = request.header(reqwest::header::REFERER, referer);
    }
    if let Some(cookie) = cookie_header.filter(|value| !value.is_empty()) {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    let response = request
        .send()
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    response.bytes().map(|b| b.to_vec()).map_err(|e| e.to_string())
}

fn finish_download(
    client: &reqwest::blocking::Client,
    spec: &DownloadSpec,
    destination: &Path,
) -> Result<PathBuf, String> {
    match &spec.postprocess {
        DownloadPostprocess::None | DownloadPostprocess::YtDlp { .. } => {
            Ok(destination.to_path_buf())
        }
        DownloadPostprocess::ToMp4 => convert_with_ffmpeg(destination, "mp4", false),
        DownloadPostprocess::ToMp3 => convert_with_ffmpeg(destination, "mp3", true),
        DownloadPostprocess::MuxMp4 {
            audio_url,
            audio_cookie_header,
        } => {
            let audio_bytes = fetch_bytes(
                client,
                audio_url,
                spec.referer.as_deref(),
                audio_cookie_header
                    .as_deref()
                    .or(spec.cookie_header.as_deref()),
            )?;
            let audio_path = destination.with_extension("audio.part");
            std::fs::write(&audio_path, audio_bytes).map_err(|e| e.to_string())?;
            let output = destination.with_file_name(format!(
                "{}.mux.mp4",
                destination
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("media")
            ));
            let result = mux_with_ffmpeg(destination, &audio_path, &output);
            let _ = std::fs::remove_file(&audio_path);
            result?;
            let final_path = destination.with_extension("mp4");
            if output != final_path {
                let _ = std::fs::rename(&output, &final_path);
            }
            if destination != final_path {
                let _ = std::fs::remove_file(destination);
            }
            Ok(if final_path.exists() {
                final_path
            } else {
                output
            })
        }
    }
}

fn convert_with_ffmpeg(input: &Path, ext: &str, audio_only: bool) -> Result<PathBuf, String> {
    let ffmpeg = find_ffmpeg().ok_or_else(|| {
        "ffmpeg is not installed (needed for mp3/mp4 conversion)".to_string()
    })?;
    let desired = input.with_extension(ext);
    let output = if desired == input {
        input.with_file_name(format!(
            "{}.converted.{ext}",
            input.file_stem().and_then(|s| s.to_str()).unwrap_or("media")
        ))
    } else {
        desired.clone()
    };
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.arg("-y").arg("-i").arg(input);
    if audio_only {
        cmd.args(["-vn", "-acodec", "libmp3lame", "-q:a", "2"]);
    } else {
        cmd.args(["-c", "copy", "-movflags", "+faststart"]);
    }
    cmd.arg(&output)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    run_ffmpeg(cmd)?;
    if output != desired {
        let _ = std::fs::remove_file(input);
        std::fs::rename(&output, &desired).map_err(|e| e.to_string())?;
        return Ok(desired);
    }
    if output != input {
        let _ = std::fs::remove_file(input);
    }
    Ok(output)
}

fn mux_with_ffmpeg(video: &Path, audio: &Path, output: &Path) -> Result<(), String> {
    let ffmpeg = find_ffmpeg()
        .ok_or_else(|| "ffmpeg is not installed (needed to mux video and audio)".to_string())?;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(["-y", "-i"])
        .arg(video)
        .args(["-i"])
        .arg(audio)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(output)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    run_ffmpeg(cmd)
}

fn run_ffmpeg(mut cmd: std::process::Command) -> Result<(), String> {
    let result = cmd.output().map_err(|e| format!("spawn ffmpeg: {e}"))?;
    if result.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    let tail: String = stderr.chars().rev().take(400).collect::<String>().chars().rev().collect();
    Err(format!("ffmpeg failed: {tail}"))
}

fn find_ffmpeg() -> Option<PathBuf> {
    find_bin(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" })
}

fn find_ytdlp() -> Option<PathBuf> {
    find_bin(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" })
}

fn find_bin(candidate: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate_path = dir.join(candidate);
            if candidate_path.is_file() {
                return Some(candidate_path);
            }
        }
    }
    for dir in extra_bin_dirs() {
        let candidate_path = dir.join(candidate);
        if candidate_path.is_file() {
            return Some(candidate_path);
        }
    }
    None
}

fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if let Some(home) = directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) {
        dirs.push(home.join(".local/bin"));
    }
    dirs
}

fn run_ytdlp(
    url: &Url,
    destination: &Path,
    format: YtDlpFormat,
    cookie_header: Option<&str>,
    referer: Option<&str>,
) -> Result<PathBuf, String> {
    let ytdlp = find_ytdlp().ok_or_else(|| {
        "yt-dlp is not installed (needed when the page does not expose a direct media URL)".to_string()
    })?;
    let output = match format {
        YtDlpFormat::Mp3 => destination.with_extension("mp3"),
        YtDlpFormat::Mp4 | YtDlpFormat::Original => destination.with_extension("mp4"),
    };
    let mut cmd = std::process::Command::new(ytdlp);
    cmd.args(["--no-playlist", "--no-warnings", "-o"])
        .arg(&output);
    match format {
        YtDlpFormat::Mp3 => {
            cmd.args(["-x", "--audio-format", "mp3"]);
        }
        YtDlpFormat::Mp4 => {
            cmd.args(["-f", "bv*+ba/b", "--merge-output-format", "mp4"]);
        }
        YtDlpFormat::Original => {
            cmd.args(["-f", "bv*+ba/b"]);
        }
    }
    if let Some(referer) = referer.filter(|value| !value.is_empty()) {
        cmd.args(["--referer", referer]);
    }
    if let Some(cookie) = cookie_header.filter(|value| !value.is_empty()) {
        cmd.args(["--add-header", &format!("Cookie:{cookie}")]);
    }
    cmd.arg(url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let result = cmd.output().map_err(|e| format!("spawn yt-dlp: {e}"))?;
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
        return Err(format!("yt-dlp failed: {tail}"));
    }
    if output.exists() {
        if destination != output && destination.exists() {
            let _ = std::fs::remove_file(destination);
        }
        return Ok(output);
    }
    // yt-dlp may rewrite the extension; pick the newest matching stem.
    let stem = output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    if let Some(parent) = output.parent() {
        if let Ok(entries) = std::fs::read_dir(parent) {
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.starts_with(stem))
                })
                .collect();
            found.sort();
            if let Some(path) = found.pop() {
                return Ok(path);
            }
        }
    }
    Err("yt-dlp produced no output".into())
}

fn persist(db_path: &Path, download: &Download) -> BrowserResult<()> {
    let conn = Connection::open(db_path).map_err(|e| BrowserError::database(e.to_string()))?;
    conn.execute(
        "INSERT INTO downloads (id, url, filename, destination, progress, state, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
            filename = excluded.filename,
            destination = excluded.destination,
            progress = excluded.progress,
            state = excluded.state,
            error = excluded.error",
        params![
            download.id.0.to_string(),
            download.url.as_str(),
            download.filename,
            download.destination.to_string_lossy(),
            download.progress,
            state_str(download.state),
            download.error,
        ],
    )
    .map_err(|e| BrowserError::database(e.to_string()))?;
    Ok(())
}

fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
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
    dir.join(format!("{stem}-{}.{ext}", Uuid::new_v4()))
}

fn state_str(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "queued",
        DownloadState::Downloading => "downloading",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Cancelled => "cancelled",
    }
}

fn parse_state(s: &str) -> DownloadState {
    match s {
        "downloading" => DownloadState::Downloading,
        "completed" => DownloadState::Completed,
        "failed" => DownloadState::Failed,
        "cancelled" => DownloadState::Cancelled,
        _ => DownloadState::Queued,
    }
}

fn map_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<Download> {
    let id: String = row.get(0)?;
    let url: String = row.get(1)?;
    let state: String = row.get(5)?;
    Ok(Download {
        id: DownloadId(Uuid::parse_str(&id).unwrap_or_default()),
        url: Url::parse(&url).unwrap_or_else(|_| Url::parse("about:blank").unwrap()),
        filename: row.get(2)?,
        destination: PathBuf::from(row.get::<_, String>(3)?),
        progress: row.get(4)?,
        state: parse_state(&state),
        error: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn create_queued_entry() {
        let dir = tempdir().unwrap();
        let mgr =
            DownloadManager::open(&dir.path().join("d.db"), dir.path().join("files")).unwrap();
        let id = mgr
            .start(Url::parse("https://example.com/file.txt").unwrap())
            .unwrap();
        let list = mgr.list().unwrap();
        assert!(list.iter().any(|d| d.id == id));
    }
}
