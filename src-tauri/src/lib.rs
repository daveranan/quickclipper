use chrono::Local;
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, State, WindowEvent,
};
use uuid::Uuid;

mod export_job;
mod hotkeys;
mod preview;
mod recovery;
use preview::{Preview, PreviewJobs};
use export_job::{ExportControl, ExportJobs};

struct AppState {
    recording: Mutex<Option<ActiveRecording>>,
    exports: ExportJobs,
    /// The open region selection on macOS: its generation (part of every
    /// selector window label) and where to deliver the result.
    #[cfg(target_os = "macos")]
    region_selection: Mutex<Option<(u64, mpsc::Sender<Option<RecordingRegion>>)>>,
}

// Windows draws the overlay from a PowerShell process; macOS uses a
// transparent webview window owned by this process.
#[cfg(not(target_os = "macos"))]
type RecordingOverlay = Child;
#[cfg(target_os = "macos")]
type RecordingOverlay = tauri::WebviewWindow;

struct ActiveRecording {
    nvenc: bool,
    child: Child,
    overlay_child: Option<RecordingOverlay>,
    audio: Option<LoopbackRecording>,
    /// Audio lead measured from FFmpeg's launch. Used only when the recorder's
    /// log never says when its first frame arrived.
    audio_lead_seconds: f64,
    log: Option<RecordingLog>,
    take: recovery::Take,
}

/// How many progress lines are read before the first frame's time is settled:
/// about two seconds' worth, so a slow first few frames on a busy machine
/// cannot make the video look like it started later than it did.
const FIRST_FRAME_PROGRESS_LINES: usize = 20;
const RECORDING_LOG_KEEP_BYTES: usize = 32 * 1024;

/// Reads the recorder's stderr while it runs, so a long recording can never
/// fill the pipe, and works out when the first frame was captured.
struct RecordingLog {
    thread: thread::JoinHandle<RecordingLogOutput>,
    /// Set as soon as FFmpeg reports having written a frame.
    saw_frame: Arc<AtomicBool>,
}

#[derive(Default)]
struct RecordingLogOutput {
    /// The start and the end of what FFmpeg printed.
    text: String,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    first_frame_at: Option<Instant>,
}

impl RecordingLog {
    /// Returns once FFmpeg has exited and closed its stderr.
    fn finish(self) -> RecordingLogOutput {
        self.thread.join().unwrap_or_default()
    }
}

/// Frames written and the timestamp of the last one, from an FFmpeg progress
/// line such as `frame=   12 fps=0.0 q=12.0 size=0KiB time=00:00:00.21 ...`.
fn parse_recording_progress(line: &str) -> Option<(u64, f64)> {
    let rest = line.trim_start().strip_prefix("frame=")?;
    let frames = rest.split_whitespace().next()?.parse::<u64>().ok()?;
    let time = rest.split("time=").nth(1)?.split_whitespace().next()?;
    let mut seconds = 0.0;
    for part in time.split(':') {
        let value = part.parse::<f64>().ok()?;
        if part.starts_with('-') || !value.is_finite() || value < 0.0 {
            return None;
        }
        seconds = seconds * 60.0 + value;
    }
    Some((frames, seconds))
}

/// FFmpeg needs a moment to deliver its first frame, and the file's timeline
/// starts at that frame, not at launch. A progress line printed at time `T`
/// reporting `time=t` means the first frame was captured at about `T - t`.
/// Encoding and printing only ever add delay, so the earliest of the first few
/// estimates is the closest. `on_first_frame` is called exactly once.
fn watch_recording_log<R: Read + Send + 'static>(
    mut stderr: R,
    on_first_frame: impl FnOnce(Option<Instant>) + Send + 'static,
) -> RecordingLog {
    let saw_frame = Arc::new(AtomicBool::new(false));
    let frame_seen = saw_frame.clone();
    let thread = thread::spawn(move || {
        let mut on_first_frame = Some(on_first_frame);
        let mut first_frame_at: Option<Instant> = None;
        let mut estimates = 0usize;
        let mut head: Vec<u8> = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        let mut dropped_middle = false;
        let mut line: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = match stderr.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let arrived = Instant::now();
            let chunk = &buffer[..read];
            let room = RECORDING_LOG_KEEP_BYTES.saturating_sub(head.len());
            let (for_head, for_tail) = chunk.split_at(room.min(chunk.len()));
            head.extend_from_slice(for_head);
            tail.extend_from_slice(for_tail);
            if tail.len() > RECORDING_LOG_KEEP_BYTES * 2 {
                let excess = tail.len() - RECORDING_LOG_KEEP_BYTES;
                tail.drain(..excess);
                dropped_middle = true;
            }
            if on_first_frame.is_none() {
                continue;
            }
            for &byte in chunk {
                if byte != b'\r' && byte != b'\n' {
                    if line.len() < 512 {
                        line.push(byte);
                    }
                    continue;
                }
                let progress = parse_recording_progress(&String::from_utf8_lossy(&line))
                    .filter(|(frames, _)| *frames > 0);
                line.clear();
                if progress.is_some() {
                    frame_seen.store(true, Ordering::SeqCst);
                }
                let estimate = progress
                    .and_then(|(_, seconds)| Duration::try_from_secs_f64(seconds).ok())
                    .and_then(|written| arrived.checked_sub(written));
                if let Some(estimate) = estimate {
                    first_frame_at =
                        Some(first_frame_at.map_or(estimate, |best| best.min(estimate)));
                    estimates += 1;
                }
            }
            if estimates >= FIRST_FRAME_PROGRESS_LINES {
                if let Some(notify) = on_first_frame.take() {
                    notify(first_frame_at);
                }
            }
        }
        if let Some(notify) = on_first_frame.take() {
            notify(first_frame_at);
        }
        let mut text = String::from_utf8_lossy(&head).into_owned();
        if dropped_middle {
            text.push_str("\n...\n");
        }
        text.push_str(&String::from_utf8_lossy(&tail));
        RecordingLogOutput {
            text,
            first_frame_at,
        }
    });
    RecordingLog { thread, saw_frame }
}

/// How long a recorder that has recorded nothing is given to quit when asked.
const EMPTY_RECORDER_QUIT_GRACE: Duration = Duration::from_secs(3);

/// Waits for a recorder that has been asked to quit. FFmpeg only reads that
/// request between frames, so a recorder still waiting for its first frame
/// (as can happen while the display is off) would never exit. If nothing has been
/// recorded by the end of `grace` it is ended instead, and the result is
/// `Ok(None)`. A stalled writer with frames gets more time to flush, then
/// leaves its complete fragments available for recovery.
fn wait_for_recorder_exit(
    child: &mut Child,
    has_recorded: impl Fn() -> bool,
    grace: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let asked_at = Instant::now();
    let mut started = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        started = started || has_recorded();
        let limit = if started { Duration::from_secs(15) } else { grace };
        if asked_at.elapsed() >= limit {
            let _ = child.kill();
            child.wait()?;
            if started {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut,
                    "Recorder stopped responding. Check Recover in the Media Pool."));
            }
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// How much earlier than the video the audio capture started.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn audio_lead_from_first_frame(
    first_frame_at: Option<Instant>,
    audio_started_at: Instant,
    fallback_seconds: f64,
) -> f64 {
    first_frame_at.map_or(fallback_seconds, |first_frame_at| {
        first_frame_at
            .checked_duration_since(audio_started_at)
            .unwrap_or_default()
            .as_secs_f64()
    })
}

impl Drop for AppState {
    fn drop(&mut self) {
        let active = self.recording.get_mut().ok().and_then(Option::take);
        if let Some(mut recording) = active {
            // Shutdown must not have the destructive semantics of Reset.
            interrupt_recording(&mut recording);
        }
    }
}

enum LoopbackAudio {
    /// Encoded while recording, already starting where the video starts.
    Aac(PathBuf),
    /// Everything captured, plus how long after capture it was played. It is
    /// trimmed to the video's start when it is muxed.
    Wav(PathBuf, f64),
}

#[cfg(test)]
impl LoopbackAudio {
    fn path(&self) -> &Path {
        match self {
            Self::Aac(path) | Self::Wav(path, _) => path,
        }
    }
}

struct LoopbackRecording {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    lead_sender: Option<mpsc::SyncSender<f64>>,
    thread: thread::JoinHandle<Result<Option<LoopbackAudio>, String>>,
    started_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct AppSettings {
    save_folder: String,
    ffmpeg_path: String,
    frame_rate: u32,
    capture_backend: CaptureBackend,
    max_megabytes: f64,
    #[serde(default = "default_true")]
    size_cap_enabled: bool,
    quality_target_kbps: u32,
    export_encoder_key: String,
    export_bitrate_scale: f64,
    audio_gain_db: f64,
    unsupported_encoder_keys: Vec<String>,
    encoder_benchmarks: Vec<EncoderBenchmark>,
    #[serde(default = "default_true")]
    include_video: bool,
    include_audio: bool,
    #[serde(default = "default_true")]
    best_audio: bool,
    #[serde(default = "default_audio_quality")]
    audio_quality: String,
    audio_device_name: String,
    start_with_windows: bool,
    #[serde(default = "default_true")]
    start_hidden_in_tray: bool,
    record_hotkey: String,
    picker_hotkey: String,
    alternate_picker_hotkey: String,
    reset_hotkey: String,
    github_repository_url: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        let save_folder = dirs::video_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
            .join("QuickClipper")
            .to_string_lossy()
            .to_string();

        Self {
            save_folder,
            ffmpeg_path: "ffmpeg".to_string(),
            frame_rate: 30,
            capture_backend: CaptureBackend::default(),
            max_megabytes: 9.8,
            size_cap_enabled: true,
            quality_target_kbps: 10000,
            export_encoder_key: "x264-medium".to_string(),
            export_bitrate_scale: 1.0,
            audio_gain_db: 0.0,
            unsupported_encoder_keys: Vec::new(),
            encoder_benchmarks: Vec::new(),
            include_video: true,
            include_audio: true,
            best_audio: true,
            audio_quality: "best".to_string(),
            audio_device_name: String::new(),
            start_with_windows: true,
            start_hidden_in_tray: true,
            record_hotkey: default_record_hotkey().to_string(),
            picker_hotkey: if cfg!(windows) { "Ctrl+Shift+3".into() } else { String::new() },
            alternate_picker_hotkey: if cfg!(windows) { "Win+Shift+3".into() } else { String::new() },
            reset_hotkey: default_reset_hotkey().to_string(),
            github_repository_url: "https://github.com/daveranan/clipper".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum CaptureBackend {
    DesktopDuplication,
    Gdi,
}

impl Default for CaptureBackend {
    fn default() -> Self {
        Self::DesktopDuplication
    }
}

// Super+Shift+4 is the macOS screenshot shortcut, and Cmd+Shift+R reloads
// pages in browsers, so macOS gets Control-based defaults.
fn default_record_hotkey() -> &'static str {
    if cfg!(target_os = "macos") {
        "Control+Shift+R"
    } else {
        "Super+Shift+R"
    }
}

fn default_reset_hotkey() -> &'static str {
    if cfg!(target_os = "macos") {
        "Control+Shift+4"
    } else {
        "Super+Shift+4"
    }
}

fn default_audio_quality() -> String {
    "best".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderBenchmark {
    encoder_key: String,
    encoder_label: String,
    seconds: f64,
    bytes: u64,
    tested_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoInfo {
    id: String,
    path: String,
    original_path: String,
    width: u32,
    height: u32,
    duration_seconds: f64,
    frame_rate: Option<f64>,
    browser_safe: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewCache {
    folder: String,
    fps: u32,
    frames: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveformPeakData {
    duration_seconds: f64,
    sample_rate: u32,
    channels: Vec<WaveformPeakChannel>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveformPeakChannel {
    minimums: Vec<f32>,
    maximums: Vec<f32>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Crop {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CutRange {
    start: f64,
    end: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    input_path: String,
    output_path: String,
    start: f64,
    end: f64,
    audio_start: f64,
    audio_end: f64,
    crop: Crop,
    output_width: u32,
    output_height: u32,
    auto_fit720: bool,
    cuts: Vec<CutRange>,
    audio_cuts: Vec<CutRange>,
    #[serde(default)]
    speed_ranges: Vec<SpeedRange>,
    settings: AppSettings,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SpeedRange {
    start: f64,
    end: f64,
    speed: f64,
    #[serde(default)]
    mute_audio: bool,
}

/// A kept stretch of source time and the rate it plays at in the export.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SpeedPiece {
    start: f64,
    end: f64,
    speed: f64,
    mute_audio: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    path: String,
    bytes: u64,
    seconds: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkResult {
    encoder_key: String,
    encoder_label: String,
    path: String,
    bytes: u64,
    seconds: f64,
    success: bool,
    error: String,
}

struct ExportAttemptResult {
    path: PathBuf,
    bytes: u64,
    kbps: u32,
}

#[derive(Clone, Copy)]
struct AudioWavProfile {
    codec: &'static str,
    sample_rate: u32,
    channels: u32,
    kbps: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotResult {
    width: u32,
    height: u32,
}

#[tauri::command]
async fn copy_video_frame(input_path: String, seconds_at: f64, settings: AppSettings) -> Result<ScreenshotResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let frame = extract_screenshot(&input_path, seconds_at, &settings)?;
        let result = ScreenshotResult { width: frame.width(), height: frame.height() };
        let mut clipboard = arboard::Clipboard::new()
            .map_err(|error| format!("Could not open clipboard: {error}"))?;
        clipboard.set_image(arboard::ImageData {
            width: result.width as usize,
            height: result.height as usize,
            bytes: std::borrow::Cow::Owned(frame.into_raw()),
        }).map_err(|error| format!("Could not copy screenshot: {error}"))?;
        Ok(result)
    }).await.map_err(|error| format!("Screenshot worker failed: {error}"))?
}

fn extract_screenshot(input_path: &str, seconds_at: f64, settings: &AppSettings) -> Result<image::RgbaImage, String> {
    if !seconds_at.is_finite() {
        return Err("Invalid screenshot time.".into());
    }
    let folder = tempfile::Builder::new()
        .prefix("quickclipper-frame-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let path = folder.path().join("frame.png");
    extract_active_frame_file(
        input_path,
        seconds_at,
        &path,
        &["-c:v", "png", "-pix_fmt", "rgba"],
        settings,
        "Screenshot failed",
        &ExportControl::default(),
    )?;
    let png = fs::read(&path).map_err(|_| "No video frame was available at this position.".to_string())?;
    image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map(|image| image.into_rgba8())
        .map_err(|error| format!("Could not decode screenshot: {error}"))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingRequest {
    #[serde(default)]
    full_screen: bool,
    #[serde(default)]
    hwnd: usize,
    #[serde(default)]
    pid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    settings: AppSettings,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingRegion {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[tauri::command]
fn load_settings() -> Result<AppSettings, String> {
    let path = settings_path()?;
    if !path.exists() {
        return Ok(AppSettings::default());
    }

    let json = fs::read_to_string(path).map_err(|error| error.to_string())?;
    parse_settings(&json).map_err(|error| error.to_string())
}

fn parse_settings(json: &str) -> serde_json::Result<AppSettings> {
    let mut saved: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json)?;
    // Upgrade the old Windows default once. A custom or cleared picker
    // shortcut must never silently acquire another global binding.
    if cfg!(windows) && !saved.contains_key("alternatePickerHotkey") {
        match saved.get("pickerHotkey").and_then(|v| v.as_str()) {
            Some("Super+Shift+3") => { saved.remove("pickerHotkey"); }
            Some(_) => { saved.insert("alternatePickerHotkey".into(), "".into()); }
            None => {}
        }
    }
    serde_json::from_value(saved.into())
}

#[tauri::command]
fn save_settings(app: tauri::AppHandle, settings: AppSettings) -> Result<hotkeys::Status, String> {
    let path = settings_path()?;
    ensure_parent(&path)?;
    let json = serde_json::to_string_pretty(&settings).map_err(|error| error.to_string())?;
    hotkeys::configure(&app, &settings, Some(|| fs::write(path, json).map_err(|error| error.to_string())))
}

const SUPPORTED_VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "mkv", "webm", "avi", "wmv", "m4v", "gif", "flv", "ts", "m2ts", "mts", "mpg",
    "mpeg", "ogv", "3gp", "mxf",
];

fn is_supported_video_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    let lower = extension.to_ascii_lowercase();
    SUPPORTED_VIDEO_EXTENSIONS.iter().any(|allowed| *allowed == lower)
}

fn validate_video_source_path(source_path: &Path) -> Result<(), String> {
    if !source_path.exists() {
        return Err("Video file not found.".to_string());
    }
    if !source_path.is_file() {
        return Err("Drop a video file, not a folder.".to_string());
    }
    if !is_supported_video_path(source_path) {
        return Err("Unsupported file type. Drop a video file.".to_string());
    }
    Ok(())
}

fn open_video_file(settings: &AppSettings, source_path: &Path) -> Result<VideoInfo, String> {
    validate_video_source_path(source_path)?;
    let Some(mut info) = probe_video_file(settings, source_path, source_path)? else {
        return Err("Could not read a valid video stream from this file.".to_string());
    };
    let imported = import_to_workspace(source_path)?;
    info.path = imported.to_string_lossy().to_string();
    Ok(info)
}

#[tauri::command]
fn open_video_dialog(settings: AppSettings) -> Result<Option<VideoInfo>, String> {
    let Some(source_path) = rfd::FileDialog::new()
        .add_filter("Video", SUPPORTED_VIDEO_EXTENSIONS)
        .pick_file()
    else {
        return Ok(None);
    };

    open_video_file(&settings, &source_path).map(Some)
}

#[tauri::command]
async fn open_video_path(path: String, settings: AppSettings) -> Result<VideoInfo, String> {
    tauri::async_runtime::spawn_blocking(move || open_video_file(&settings, Path::new(&path)))
        .await
        .map_err(|error| format!("Video open worker failed: {error}"))?
}

#[tauri::command]
async fn prepare_preview_cache(
    preview_id: String,
    state: State<'_, PreviewJobs>,
    input_path: String,
    fps: u32,
    max_seconds: f64,
    settings: AppSettings,
) -> Result<PreviewCache, String> {
    let preview = state.get(&preview_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        prepare_preview_cache_sync(input_path, fps, max_seconds, settings, &preview)
    })
    .await
    .map_err(|error| format!("Preview cache worker failed: {error}"))?
}

fn collect_preview_frames(folder: &Path) -> Result<Vec<String>, String> {
    let mut frames: Vec<String> = fs::read_dir(folder)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jpg"))
        .map(|path| path.to_string_lossy().to_string())
        .collect();
    frames.sort();
    Ok(frames)
}

fn count_showinfo_frames(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.contains("Parsed_showinfo") && line.contains(" n:"))
        .count()
}

fn prepare_preview_cache_sync(
    input_path: String,
    fps: u32,
    max_seconds: f64,
    settings: AppSettings,
    preview: &Preview,
) -> Result<PreviewCache, String> {
    preview.control.check()?;
    let folder = preview.folder.path().join("thumbnails");
    fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let pattern = folder.join("frame_%06d.jpg");
    let pattern_str = pattern.to_string_lossy().to_string();
    let fps = fps.clamp(1, 12);
    let keyframe_filter = format!("showinfo,fps={}:round=up,scale=240:-2", fps);

    // Fast path: decode keyframes only at 240px across the whole clip.
    let output = preview.control.output(hidden_command(&settings.ffmpeg_path)
        .args([
            "-hide_banner",
            "-y",
            "-skip_frame",
            "nokey",
            "-i",
            &input_path,
            "-vf",
            &keyframe_filter,
            "-q:v",
            "5",
            &pattern_str,
        ]), "Preview cache failed")?;

    let mut frames = if output.status.success() {
        collect_preview_frames(&folder)?
    } else {
        Vec::new()
    };

    let keyframes_decoded = count_showinfo_frames(&String::from_utf8_lossy(&output.stderr));
    let clip_seconds = if max_seconds.is_finite() && max_seconds > 0.0 {
        max_seconds
    } else {
        frames.len() as f64 / fps as f64
    };
    let sparse_keyframes = clip_seconds >= 10.0
        && (keyframes_decoded as f64) < (clip_seconds / 15.0).max(2.0);

    // Fall back to full decode at low rate if keyframes were missing or too sparse.
    if frames.is_empty() || sparse_keyframes {
        preview.control.check()?;
        for frame in &frames {
            preview.control.check()?;
            let _ = fs::remove_file(frame);
        }
        let fallback_filter = format!("fps={}:round=up,scale=240:-2", fps);
        preview.control.run(
            &settings.ffmpeg_path,
            &[
                "-hide_banner",
                "-y",
                "-i",
                &input_path,
                "-vf",
                &fallback_filter,
                "-q:v",
                "5",
                &pattern_str,
            ],
            "Preview cache failed",
        )?;
        frames = collect_preview_frames(&folder)?;
    }

    preview.control.check()?;
    Ok(PreviewCache {
        folder: folder.to_string_lossy().to_string(),
        fps,
        frames,
    })
}

#[tauri::command]
async fn prepare_playback_source(
    preview_id: String,
    state: State<'_, PreviewJobs>,
    input_path: String,
    settings: AppSettings,
) -> Result<String, String> {
    let preview = state.get(&preview_id)?;
    tauri::async_runtime::spawn_blocking(move || prepare_playback_source_sync(input_path, settings, &preview))
        .await
        .map_err(|error| format!("Playback proxy worker failed: {error}"))?
}

fn prepare_playback_source_sync(input_path: String, settings: AppSettings, preview: &Preview) -> Result<String, String> {
    if is_browser_safe_playback(&settings, Path::new(&input_path), &preview.control)? {
        return Ok(input_path);
    }

    let proxy = preview.folder.path().join("playback.mp4");
    let args = [
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-i".to_string(),
        input_path,
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        "veryfast".to_string(),
        "-crf".to_string(),
        "12".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-b:a".to_string(),
        "128k".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        proxy.to_string_lossy().to_string(),
    ];
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = preview.control.run(&settings.ffmpeg_path, &refs, "Playback proxy failed") {
        let _ = fs::remove_file(&proxy);
        return Err(error);
    }
    Ok(proxy.to_string_lossy().to_string())
}

fn extract_active_frame_file(
    input_path: &str,
    seconds_at: f64,
    output_path: &Path,
    encode_args: &[&str],
    settings: &AppSettings,
    error_context: &str,
    control: &export_job::ProcessControl,
) -> Result<(), String> {
    if !seconds_at.is_finite() {
        return Err("Invalid frame time.".into());
    }
    let target = seconds_at.max(0.0);
    // Small epsilon absorbs microsecond rounding of k/fps without crossing into the next frame.
    const EPS: f64 = 0.0001;
    const FAST_WINDOW: f64 = 0.12;
    let seek_start = (target - FAST_WINDOW).max(0.0);
    let trim_filter = format!("trim=end={:.6}", target + EPS);
    let output_arg = output_path.to_string_lossy().to_string();
    let file_ready = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.len() > 0);
    let mut first_error: Option<String> = None;

    let mut try_ffmpeg = |before_input: &[&str], after_map: &[&str]| -> bool {
        let _ = fs::remove_file(output_path);
        let mut args: Vec<&str> = vec!["-hide_banner", "-loglevel", "error", "-nostdin", "-y"];
        args.extend_from_slice(before_input);
        args.extend_from_slice(&["-i", input_path, "-map", "0:v:0", "-an", "-sn", "-dn"]);
        args.extend_from_slice(after_map);
        args.extend_from_slice(encode_args);
        args.push(&output_arg);
        match control.run(&settings.ffmpeg_path, &args, error_context) {
            Ok(()) if file_ready(output_path) => true,
            Ok(()) => {
                remove_empty_file(output_path);
                false
            }
            Err(error) => {
                remove_empty_file(output_path);
                if first_error.is_none() {
                    first_error = Some(error);
                }
                false
            }
        }
    };

    let seek_start_str = format!("{seek_start:.6}");
    let target_str = format!("{target:.6}");
    let passthrough_tail = [
        "-vf",
        trim_filter.as_str(),
        "-fps_mode",
        "passthrough",
        "-update",
        "1",
    ];

    // Attempt 1: fast accurate seek over a tiny window up to target + EPS; -update 1 retains the last frame <= target.
    if try_ffmpeg(
        &["-copyts", "-start_at_zero", "-ss", &seek_start_str],
        &passthrough_tail,
    ) {
        return Ok(());
    }

    // Attempt 2: keyframe seek at target for sparse/VFR gaps wider than FAST_WINDOW.
    if try_ffmpeg(
        &[
            "-copyts",
            "-start_at_zero",
            "-noaccurate_seek",
            "-ss",
            &target_str,
        ],
        &passthrough_tail,
    ) {
        return Ok(());
    }

    // Attempt 3: past-EOF or tail clamp -> last frame in stream.
    if target > 0.0
        && try_ffmpeg(
            &["-sseof", "-1", "-noaccurate_seek"],
            &["-fps_mode", "passthrough", "-update", "1"],
        )
    {
        return Ok(());
    }

    // Attempt 4: target before first frame PTS -> first frame in stream.
    if try_ffmpeg(&[], &["-frames:v", "1"]) {
        return Ok(());
    }

    Err(first_error
        .unwrap_or_else(|| format!("{error_context}: No video frame was available at this position.")))
}

fn extract_exact_frame_to_path(
    input_path: &str,
    seconds_at: f64,
    frame_path: &Path,
    settings: &AppSettings,
    preview: &Preview,
) -> Result<(), String> {
    extract_active_frame_file(
        input_path,
        seconds_at,
        frame_path,
        &["-f", "image2", "-q:v", "2"],
        settings,
        "Exact frame failed",
        &preview.control,
    )
}

#[tauri::command]
async fn extract_exact_frame(
    preview_id: String,
    state: State<'_, PreviewJobs>,
    input_path: String,
    seconds_at: f64,
    settings: AppSettings,
) -> Result<String, String> {
    if !seconds_at.is_finite() {
        return Err("Invalid frame time.".into());
    }
    let preview = state.get(&preview_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        preview.control.check()?;
        let folder = preview.folder.path().join("exact");
        fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
        let frame_path = folder.join(format!(
            "frame-{}-{}.jpg",
            Uuid::new_v4(),
            millis(seconds_at.max(0.0))
        ));
        extract_exact_frame_to_path(&input_path, seconds_at, &frame_path, &settings, &preview)?;
        Ok(frame_path.to_string_lossy().to_string())
    })
    .await
    .map_err(|error| format!("Exact frame worker failed: {error}"))?
}

#[tauri::command]
async fn generate_waveform(
    preview_id: String,
    state: State<'_, PreviewJobs>,
    input_path: String,
    points: u32,
    settings: AppSettings,
) -> Result<WaveformPeakData, String> {
    let preview = state.get(&preview_id)?;
    tauri::async_runtime::spawn_blocking(move || generate_waveform_sync(input_path, points, settings, &preview))
        .await
        .map_err(|error| format!("Waveform worker failed: {error}"))?
}

fn generate_waveform_sync(
    input_path: String,
    points: u32,
    settings: AppSettings,
    preview: &Preview,
) -> Result<WaveformPeakData, String> {
    let probe = probe_video_file_with_control(&settings, Path::new(&input_path), Path::new(&input_path), &preview.control)?
        .ok_or_else(|| "Could not read media duration.".to_string())?;
    let sample_rate = 24_000_u32;
    let points = points.clamp(512, 65_536);
    let sample_count = ((probe.duration_seconds.max(0.1) * sample_rate as f64).ceil() as usize)
        .max(points as usize);
    let samples_per_peak = (sample_count as f64 / points as f64).ceil().max(1.0) as usize;
    let mut command = hidden_command(&settings.ffmpeg_path);
    command.args([
        "-hide_banner",
        "-v",
        "error",
        "-i",
        &input_path,
        "-map",
        "0:a:0?",
        "-ac",
        "1",
        "-ar",
        &sample_rate.to_string(),
        "-f",
        "f32le",
        "-",
    ]);
    preview.control.check()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Waveform generation failed: {}", error))?;
    let pcm = child.stdout.take().expect("piped waveform output");
    // Keep the cancellation watcher responsive even when the pipe is stalled.
    let (status, channel) = thread::scope(|scope| -> Result<_, String> {
        let reader = scope.spawn(move || read_waveform_peaks(pcm, samples_per_peak));
        let status = preview.control.wait(&mut child, "Waveform generation failed")?;
        let channel = reader.join().map_err(|_| "Waveform reader failed")?
            .map_err(|error| format!("Waveform read failed: {error}"))?;
        preview.control.check()?;
        Ok((status, channel))
    })?;
    let channels = if status.success() && !channel.minimums.is_empty() {
        vec![channel]
    } else {
        Vec::new()
    };

    Ok(WaveformPeakData {
        duration_seconds: probe.duration_seconds,
        sample_rate,
        channels,
    })
}

// Keep only the displayed peaks. A pipe read can split both an f32 sample
// and a peak, so carry unfinished values across reads.
fn read_waveform_peaks(mut pcm: impl Read, samples_per_peak: usize) -> std::io::Result<WaveformPeakChannel> {
    let mut peaks = WaveformPeakChannel { minimums: Vec::new(), maximums: Vec::new() };
    let mut buffer = [0u8; 32 * 1024];
    let mut leftover = 0;
    let mut count = 0;
    let (mut low, mut high) = (0.0_f32, 0.0_f32);
    loop {
        let end = match pcm.read(&mut buffer[leftover..]) {
            Ok(0) => break,
            Ok(n) => leftover + n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        for bytes in buffer[..end].chunks_exact(4) {
            let sample = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).clamp(-1.0, 1.0);
            low = low.min(sample);
            high = high.max(sample);
            count += 1;
            if count == samples_per_peak {
                peaks.minimums.push(low);
                peaks.maximums.push(high);
                (low, high, count) = (0.0, 0.0, 0);
            }
        }
        leftover = end % 4;
        buffer.copy_within(end - leftover..end, 0);
    }
    if count != 0 {
        peaks.minimums.push(low);
        peaks.maximums.push(high);
    }
    Ok(peaks)
}

#[tauri::command]
fn choose_export_path(save_folder: String, file_name: String) -> Result<Option<String>, String> {
    fs::create_dir_all(&save_folder).map_err(|error| error.to_string())?;
    let path = rfd::FileDialog::new()
        .set_directory(save_folder)
        .set_file_name(file_name)
        .add_filter("MP4 Video", &["mp4"])
        .save_file();
    Ok(path.map(|path| path.to_string_lossy().to_string()))
}

#[tauri::command]
fn choose_save_folder(current: String) -> Result<Option<String>, String> {
    let mut dialog = rfd::FileDialog::new();
    if !current.trim().is_empty() {
        dialog = dialog.set_directory(current);
    }
    Ok(dialog
        .pick_folder()
        .map(|path| path.to_string_lossy().to_string()))
}

#[tauri::command]
fn choose_ffmpeg_path() -> Result<Option<String>, String> {
    let dialog = rfd::FileDialog::new();
    #[cfg(windows)]
    let dialog = dialog.add_filter("FFmpeg", &["exe"]).set_file_name("ffmpeg.exe");
    Ok(dialog
        .pick_file()
        .map(|path| path.to_string_lossy().to_string()))
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn list_audio_devices(settings: AppSettings) -> Result<Vec<String>, String> {
    let output = hidden_command(&settings.ffmpeg_path)
        .args([
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ])
        .output()
        .map_err(|error| format!("Audio device scan failed: {}", error))?;
    let text = String::from_utf8_lossy(&output.stderr);
    let mut devices = Vec::new();
    let mut in_audio_section = false;
    for line in text.lines() {
        if line.contains("AVFoundation audio devices:") {
            in_audio_section = true;
            continue;
        }
        if line.contains("AVFoundation video devices:") {
            in_audio_section = false;
            continue;
        }
        if !in_audio_section {
            continue;
        }
        // Lines look like "[AVFoundation indev @ 0x...] [0] MacBook Pro Microphone".
        if let Some((_, rest)) = line.split_once("] [") {
            if let Some((_, name)) = rest.split_once("] ") {
                let name = name.trim().to_string();
                if !name.is_empty() && !devices.contains(&name) {
                    devices.push(name);
                }
            }
        }
    }
    Ok(devices)
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn list_audio_devices(settings: AppSettings) -> Result<Vec<String>, String> {
    let output = hidden_command(&settings.ffmpeg_path)
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .output()
        .map_err(|error| format!("Audio device scan failed: {}", error))?;
    let text = String::from_utf8_lossy(&output.stderr);
    let mut devices = Vec::new();
    for line in text.lines() {
        if !line.contains("(audio)") {
            continue;
        }
        if let Some(start) = line.find('"') {
            if let Some(end) = line[start + 1..].find('"') {
                let name = line[start + 1..start + 1 + end].to_string();
                if !devices.contains(&name) {
                    devices.push(name);
                }
            }
        }
    }
    Ok(devices)
}

#[cfg(windows)]
mod area_picker;

#[cfg(windows)]
#[tauri::command]
async fn open_region_selector() -> Result<Option<RecordingRegion>, String> {
    // Own the Win32 message loop on a dedicated thread, including its DPI context.
    let (send, mut receive) = tauri::async_runtime::channel(1);
    thread::Builder::new().name("record-area".into()).spawn(move || {
        let _ = send.blocking_send(area_picker::select());
    }).map_err(|error| error.to_string())?;
    receive.recv().await.ok_or_else(|| "Area picker stopped unexpectedly.".to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
#[tauri::command]
fn open_region_selector() -> Result<Option<RecordingRegion>, String> {
    Err("Area recording requires Windows or macOS.".into())
}

#[cfg(target_os = "macos")]
const REGION_SELECTOR_LABEL: &str = "region-selector";

/// Covers every display with a transparent selector window and waits for the
/// user to drag a region on one of them. The region is returned in global
/// display points (top-left origin of the main display), which is what
/// CoreGraphics and window positioning on macOS use.
#[cfg(target_os = "macos")]
#[tauri::command]
async fn open_region_selector(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<RecordingRegion>, String> {
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let (sender, receiver) = mpsc::channel();
    {
        let mut pending = state
            .region_selection
            .lock()
            .map_err(|_| "Region selector lock failed.".to_string())?;
        if let Some((_, previous)) = pending.replace((generation, sender)) {
            let _ = previous.send(None);
        }
    }
    close_region_selectors(&app);

    let monitors = app
        .available_monitors()
        .map_err(|error| format!("Could not list displays: {error}"))?;
    if monitors.is_empty() {
        return Err("No displays are available for recording.".to_string());
    }
    // Started from the hotkey or the menu bar while another app (usually a
    // game) is in front. Activating the selector would bring the editor into
    // view behind it, so keep the editor hidden until the recording stops, as
    // on Windows, and give focus back to that app once a region is chosen.
    let previous_app = on_main_thread(&app, || unsafe { frontmost_other_app() }).flatten();
    if previous_app.is_some() {
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.hide();
        }
    }
    let restore = |app: &tauri::AppHandle| {
        if let Some(pid) = previous_app {
            on_main_thread(app, move || unsafe { activate_app(pid) });
        }
    };

    if let Err(error) = open_region_selector_windows(&app, generation, &monitors) {
        let _ = state.region_selection.lock().map(|mut pending| pending.take());
        close_region_selectors(&app);
        restore(&app);
        return Err(error);
    }
    // Take keyboard focus so Escape reaches the selector instead of the game.
    on_main_thread(&app, || unsafe { activate_current_app() });

    let selection = tauri::async_runtime::spawn_blocking(move || receiver.recv().ok().flatten())
        .await
        .map_err(|error| format!("Region selector failed: {error}"))?;
    close_region_selectors(&app);
    restore(&app);
    Ok(selection)
}

/// Runs `task` on the AppKit main thread and waits for its result. Must not
/// be called from the main thread itself.
#[cfg(target_os = "macos")]
fn on_main_thread<T: Send + 'static>(
    app: &tauri::AppHandle,
    task: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = sender.send(task());
    })
    .ok()?;
    receiver.recv_timeout(Duration::from_secs(2)).ok()
}

/// The process id of the frontmost app, unless that is QuickClipper.
#[cfg(target_os = "macos")]
unsafe fn frontmost_other_app() -> Option<i32> {
    use objc2::{class, msg_send, runtime::AnyObject};
    let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
    let frontmost: *mut AnyObject = msg_send![workspace, frontmostApplication];
    if frontmost.is_null() {
        return None;
    }
    let pid: i32 = msg_send![frontmost, processIdentifier];
    (pid != std::process::id() as i32).then_some(pid)
}

#[cfg(target_os = "macos")]
unsafe fn activate_app(pid: i32) {
    use objc2::{class, msg_send, runtime::AnyObject};
    let app: *mut AnyObject =
        msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
    if !app.is_null() {
        let _: bool = msg_send![app, activateWithOptions: 0_usize];
    }
}

#[cfg(target_os = "macos")]
unsafe fn activate_current_app() {
    use objc2::{class, msg_send, runtime::AnyObject};
    let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    let _: () = msg_send![ns_app, activateIgnoringOtherApps: true];
}

#[cfg(target_os = "macos")]
fn open_region_selector_windows(
    app: &tauri::AppHandle,
    generation: u64,
    monitors: &[tauri::Monitor],
) -> Result<(), String> {
    let cursor = app.cursor_position().ok();
    for (index, monitor) in monitors.iter().enumerate() {
        let scale = monitor.scale_factor();
        let origin = monitor.position().to_logical::<f64>(scale);
        let size = monitor.size().to_logical::<f64>(scale);
        let url = format!(
            "index.html?selector=1&originX={}&originY={}",
            origin.x, origin.y
        );
        let contains_cursor = cursor.is_some_and(|point| {
            let point = point.to_logical::<f64>(scale);
            point.x >= origin.x
                && point.y >= origin.y
                && point.x < origin.x + size.width
                && point.y < origin.y + size.height
        });
        let window = tauri::WebviewWindowBuilder::new(
            app,
            format!("{REGION_SELECTOR_LABEL}-{generation}-{index}"),
            tauri::WebviewUrl::App(url.into()),
        )
        .title("QuickClipper Region")
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(contains_cursor || index == 0)
        .inner_size(size.width, size.height)
        .position(origin.x, origin.y)
        .build()
        .map_err(|error| format!("Region selector failed: {error}"))?;
        raise_above_menu_bar(&window);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn finish_region_selection(
    region: Option<RecordingRegion>,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    deliver_region_selection(&state, window.label(), region);
    Ok(())
}

/// Hands the result to the selection that opened `label`, ignoring selector
/// windows left over from an earlier selection.
#[cfg(target_os = "macos")]
fn deliver_region_selection(state: &AppState, label: &str, region: Option<RecordingRegion>) {
    let Some(generation) = label
        .strip_prefix(REGION_SELECTOR_LABEL)
        .and_then(|rest| rest.split('-').nth(1))
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return;
    };
    let Ok(mut pending) = state.region_selection.lock() else {
        return;
    };
    if pending.as_ref().is_some_and(|(current, _)| *current == generation) {
        if let Some((_, sender)) = pending.take() {
            let _ = sender.send(region);
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn finish_region_selection(_region: Option<RecordingRegion>) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn close_region_selectors(app: &tauri::AppHandle) {
    for (label, window) in app.webview_windows() {
        if label.starts_with(REGION_SELECTOR_LABEL) {
            let _ = window.destroy();
        }
    }
}

/// Floating windows sit below the menu bar and Dock, and stay out of other
/// apps' full-screen Spaces. The selector and the recording overlay have to
/// reach every pixel a region can include, including full-screen games (this
/// also relies on QuickClipper being an accessory, menu-bar app).
#[cfg(target_os = "macos")]
fn raise_above_menu_bar(window: &tauri::WebviewWindow) {
    const NS_STATUS_WINDOW_LEVEL: isize = 25;
    const CAN_JOIN_ALL_SPACES: usize = 1 << 0;
    const STATIONARY: usize = 1 << 4;
    const IGNORES_CYCLE: usize = 1 << 6;
    const FULL_SCREEN_AUXILIARY: usize = 1 << 8;
    let Ok(ns_window) = window.ns_window() else {
        return;
    };
    let ns_window = ns_window as usize;
    let _ = window.run_on_main_thread(move || unsafe {
        let ns_window = ns_window as *mut objc2::runtime::AnyObject;
        let _: () = objc2::msg_send![ns_window, setLevel: NS_STATUS_WINDOW_LEVEL];
        let behavior = CAN_JOIN_ALL_SPACES | STATIONARY | IGNORES_CYCLE | FULL_SCREEN_AUXILIARY;
        let _: () = objc2::msg_send![ns_window, setCollectionBehavior: behavior];
        // Re-order so the new behavior moves the window into the Space that
        // is showing on its display right now.
        let _: () = objc2::msg_send![ns_window, orderFrontRegardless];
    });
}

#[tauri::command]
fn begin_export(state: State<'_, AppState>) -> Result<String, String> {
    state.exports.reserve()
}

#[tauri::command]
fn cancel_export(job_id: String, state: State<'_, AppState>) -> Result<bool, String> {
    state.exports.cancel(&job_id)
}

#[tauri::command]
async fn export_clip(request: ExportRequest, job_id: String, state: State<'_, AppState>) -> Result<ExportResult, String> {
    let job = state.exports.claim(&job_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let encoder_key = request.settings.export_encoder_key.clone();
        let output_path = request.output_path.clone();
        export_with_encoder(&request, &encoder_key, &output_path, &job.control)
    })
    .await
    .map_err(|error| format!("Export worker failed: {}", error))?
}

fn effective_audio_quality(settings: &AppSettings) -> &str {
    match settings.audio_quality.as_str() {
        "best" | "optimized" | "standard" => settings.audio_quality.as_str(),
        _ if settings.best_audio => "best",
        _ => "standard",
    }
}

fn determine_audio_kbps(settings: &AppSettings, duration: f64, has_audio_output: bool) -> u32 {
    if !has_audio_output {
        return 0;
    }
    let quality = effective_audio_quality(settings);
    let target = if quality == "standard" { 160 } else { 320 };
    if !settings.size_cap_enabled {
        return target;
    }
    let total_kbps =
        ((settings.max_megabytes.max(0.1) * 8192.0 * 0.985) / duration.max(0.5)) as u32;
    let cap_target = if quality == "standard" { 128 } else { 320 };
    cap_target.min(total_kbps.saturating_sub(250)).max(64)
}

fn export_with_encoder(
    request: &ExportRequest,
    encoder_key: &str,
    output_path: &str,
    control: &ExportControl,
) -> Result<ExportResult, String> {
    control.check()?;
    let output = Path::new(output_path);
    ensure_parent(output)?;
    let parent = output.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // Keep attempts on the destination volume, then publish only a complete export.
    let staging = tempfile::Builder::new().prefix(".quickclipper-export-").tempdir_in(parent)
        .map_err(|error| error.to_string())?;
    let staged_path = staging.path().join(output.file_name().ok_or("Invalid export filename")?);
    let mut result = export_to_path(request, encoder_key, &staged_path.to_string_lossy(), control)?;
    control.publish(&staged_path, output)?;
    result.path = output_path.to_string();
    Ok(result)
}

fn export_to_path(
    request: &ExportRequest,
    encoder_key: &str,
    output_path: &str,
    control: &ExportControl,
) -> Result<ExportResult, String> {
    let started = Instant::now();
    ensure_parent(Path::new(output_path))?;
    if !request.settings.include_video {
        let bytes = export_audio_only(request, Path::new(output_path), control)?;
        return Ok(ExportResult {
            path: output_path.to_string(),
            bytes,
            seconds: started.elapsed().as_secs_f64(),
        });
    }

    let duration = output_duration(&speed_pieces(
        &kept_segments(request.start, request.end, &request.cuts),
        &request.speed_ranges,
    ));
    if duration <= 0.01 {
        return Err("Trim range is empty.".to_string());
    }

    let source_path = Path::new(&request.input_path);
    let source_info = probe_video_file_with_control(&request.settings, source_path, source_path, control)?
        .ok_or_else(|| "Could not read source video.".to_string())?;
    let source_width = source_info.width;
    let source_height = source_info.height;
    let source_duration = source_info.duration_seconds;
    let source_has_audio = source_has_audio_with_control(&request.settings, source_path, control)?;
    let export_crop = clamp_export_crop(&request.crop, source_width, source_height);

    let audio_kept = if request.settings.include_audio {
        kept_segments(request.audio_start, request.audio_end, &request.audio_cuts)
    } else {
        Vec::new()
    };
    let has_audio_output = source_has_audio && !audio_kept.is_empty();
    let audio_kbps = determine_audio_kbps(&request.settings, duration, has_audio_output);

    let bytes = if request.settings.size_cap_enabled {
        export_size_capped(
            request,
            encoder_key,
            Path::new(output_path),
            &export_crop,
            source_width,
            source_height,
            source_has_audio,
            duration,
            audio_kbps,
            control,
        )?
    } else if can_copy_source_export(
        request,
        &export_crop,
        source_width,
        source_height,
        source_duration,
        source_has_audio,
    ) {
        control.copy(source_path, Path::new(output_path))?
    } else {
        export_once(
            request,
            encoder_key,
            Path::new(output_path),
            &export_crop,
            source_width,
            source_height,
            source_has_audio,
            None,
            audio_kbps,
            control,
        )?
    };

    Ok(ExportResult {
        path: output_path.to_string(),
        bytes,
        seconds: started.elapsed().as_secs_f64(),
    })
}

fn export_audio_only(request: &ExportRequest, output_path: &Path, control: &ExportControl) -> Result<u64, String> {
    if !request.settings.include_audio {
        return Err("Audio-only export needs Audio enabled.".to_string());
    }
    let source_path = Path::new(&request.input_path);
    if !source_has_audio_with_control(&request.settings, source_path, control)? {
        return Err("Source has no audio stream.".to_string());
    }
    let audio_kept = kept_segments(request.audio_start, request.audio_end, &request.audio_cuts);
    let duration = output_duration(&speed_pieces(&audio_kept, &request.speed_ranges));
    if duration <= 0.01 {
        return Err("Audio trim range is empty.".to_string());
    }

    let profile = choose_audio_wav_profile(&request.settings, duration);
    let args = build_audio_only_export_args(request, output_path, &audio_kept, profile, duration);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = control.run(&request.settings.ffmpeg_path, &arg_refs, "Audio export failed") {
        remove_empty_file(output_path);
        return Err(error);
    }
    let bytes = fs::metadata(output_path)
        .map(|metadata| metadata.len())
        .map_err(|error| error.to_string())?;
    if request.settings.size_cap_enabled && bytes > target_size_bytes(request.settings.max_megabytes) {
        let _ = fs::remove_file(output_path);
        return Err(format!(
            "Audio WAV exceeds {:.1} MB. Trim audio or raise Max MB.",
            request.settings.max_megabytes
        ));
    }
    Ok(bytes)
}

fn build_audio_only_export_args(
    request: &ExportRequest,
    output_path: &Path,
    audio_kept: &[(f64, f64)],
    profile: AudioWavProfile,
    duration: f64,
) -> Vec<String> {
    let mut args = vec!["-hide_banner".to_string(), "-y".to_string()];
    if request.audio_cuts.is_empty() && request.speed_ranges.is_empty() {
        if request.audio_start > 0.000_5 {
            args.extend(["-ss".to_string(), seconds(request.audio_start)]);
        }
        args.extend([
            "-i".to_string(),
            request.input_path.clone(),
            "-t".to_string(),
            seconds(duration),
            "-map".to_string(),
            "0:a:0".to_string(),
        ]);
        if request.settings.audio_gain_db.abs() > 0.01 {
            args.extend([
                "-af".to_string(),
                format!("volume={:.6}", db_to_linear(request.settings.audio_gain_db)),
            ]);
        }
    } else {
        let seek_offset = seek_seconds(audio_kept.first().map(|(start, _)| *start).unwrap_or(0.0));
        if seek_offset > 0.000_5 {
            args.extend(["-ss".to_string(), seconds(seek_offset)]);
        }
        args.extend([
            "-i".to_string(),
            request.input_path.clone(),
            "-filter_complex".to_string(),
            build_audio_only_filter(request, audio_kept, seek_offset),
            "-map".to_string(),
            "[outa]".to_string(),
        ]);
    }
    args.extend([
        "-vn".to_string(),
        "-sn".to_string(),
        "-dn".to_string(),
        "-c:a".to_string(),
        profile.codec.to_string(),
        "-ar".to_string(),
        profile.sample_rate.to_string(),
        "-ac".to_string(),
        profile.channels.to_string(),
        output_path.to_string_lossy().to_string(),
    ]);
    args
}

fn build_audio_only_filter(
    request: &ExportRequest,
    audio_kept: &[(f64, f64)],
    seek_offset: f64,
) -> String {
    let pieces = speed_pieces(audio_kept, &request.speed_ranges);
    let mut parts = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        let output = if pieces.len() == 1 {
            "[outa]".to_string()
        } else {
            format!("[a{}]", index)
        };
        parts.push(format!(
            "{}{}",
            audio_piece_filter(piece, request.settings.audio_gain_db, seek_offset),
            output
        ));
    }
    if pieces.len() > 1 {
        let inputs = (0..pieces.len())
            .map(|index| format!("[a{}]", index))
            .collect::<Vec<_>>()
            .join("");
        parts.push(format!("{}concat=n={}:v=0:a=1[outa]", inputs, pieces.len()));
    }
    parts.join(";")
}

/// Trims one piece of source audio and retimes it so it lasts as long as its video.
fn audio_piece_filter(piece: &SpeedPiece, gain_db: f64, seek_offset: f64) -> String {
    let mut filter = format!(
        "[0:a]atrim=start={}:end={},asetpts=PTS-STARTPTS",
        seconds((piece.start - seek_offset).max(0.0)),
        seconds((piece.end - seek_offset).max(0.0))
    );
    for factor in atempo_factors(piece.speed) {
        filter.push_str(&format!(",atempo={:.6}", factor));
    }
    if piece.mute_audio && (piece.speed - 1.0).abs() > 1e-6 {
        filter.push_str(",volume=0");
    } else if gain_db.abs() > 0.01 {
        filter.push_str(&format!(",volume={:.6}", db_to_linear(gain_db)));
    }
    filter
}

/// atempo only accepts 0.5..=2 on older ffmpeg builds, so larger changes are chained.
fn atempo_factors(speed: f64) -> Vec<f64> {
    let mut factors = Vec::new();
    if (speed - 1.0).abs() <= 1e-6 {
        return factors;
    }
    let mut remaining = speed;
    while remaining > 2.0 {
        factors.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        factors.push(0.5);
        remaining /= 0.5;
    }
    if (remaining - 1.0).abs() > 1e-6 {
        factors.push(remaining);
    }
    factors
}

fn export_size_capped(
    request: &ExportRequest,
    encoder_key: &str,
    output_path: &Path,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
    source_has_audio: bool,
    duration: f64,
    audio_kbps: u32,
    control: &ExportControl,
) -> Result<u64, String> {
    let target_bytes = target_size_bytes(request.settings.max_megabytes);
    let minimum_target_bytes = (target_bytes as f64 * 0.94).round() as u64;
    let max_quality_kbps = request.settings.quality_target_kbps.clamp(500, 50_000);
    let mut low = 250_u32;
    let mut high = max_quality_kbps.max(low);
    let base_kbps =
        calculate_video_bitrate(request.settings.max_megabytes, duration, audio_kbps, high);
    let mut next_kbps = ((base_kbps as f64 * 1.03).round() as u32).clamp(low, high);
    let mut best_under: Option<ExportAttemptResult> = None;
    let mut smallest_over: Option<ExportAttemptResult> = None;
    let mut last_error: Option<String> = None;
    let mut attempts = Vec::new();

    for attempt in 0..5 {
        let attempt_path = attempt_output_path(output_path, attempt);
        attempts.push(attempt_path.clone());
        match export_once(
            request,
            encoder_key,
            &attempt_path,
            crop,
            source_width,
            source_height,
            source_has_audio,
            Some(next_kbps),
            audio_kbps,
            control,
        ) {
            Ok(bytes) => {
                let result = ExportAttemptResult {
                    path: attempt_path,
                    bytes,
                    kbps: next_kbps,
                };
                if bytes <= target_bytes {
                    if best_under.as_ref().map_or(true, |best| bytes > best.bytes) {
                        best_under = Some(result);
                    }
                    if bytes >= minimum_target_bytes {
                        break;
                    }
                    low = next_kbps.saturating_add(1).min(high);
                    if low >= high {
                        break;
                    }
                    let ratio = target_bytes as f64 / bytes.max(1) as f64;
                    next_kbps =
                        ((next_kbps as f64 * ratio * 0.995).round() as u32).clamp(low, high);
                } else {
                    if smallest_over
                        .as_ref()
                        .map_or(true, |best| bytes < best.bytes)
                    {
                        smallest_over = Some(result);
                    }
                    high = next_kbps.saturating_sub(1).max(low);
                    if low >= high {
                        break;
                    }
                    let ratio = target_bytes as f64 / bytes.max(1) as f64;
                    next_kbps =
                        ((next_kbps as f64 * ratio * 0.985).round() as u32).clamp(low, high);
                }
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }

    // Cancellation must discard even a successful earlier size-cap attempt.
    control.check()?;
    if let Some(best) = best_under {
        control.copy(&best.path, output_path)?;
        cleanup_attempts(&attempts, Some(&best.path));
        return Ok(fs::metadata(output_path)
            .map_err(|error| error.to_string())?
            .len());
    }

    cleanup_attempts(&attempts, None);
    if let Some(over) = smallest_over {
        return Err(format!(
            "Export could not fit under {:.1} MB after 5 tries. Smallest result was {} at {} kbps.",
            request.settings.max_megabytes,
            format_bytes_raw(over.bytes),
            over.kbps
        ));
    }
    Err(last_error
        .unwrap_or_else(|| "Export failed before producing a size-capped file.".to_string()))
}

fn export_once(
    request: &ExportRequest,
    encoder_key: &str,
    output_path: &Path,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
    source_has_audio: bool,
    video_kbps: Option<u32>,
    audio_kbps: u32,
    control: &ExportControl,
) -> Result<u64, String> {
    let args = build_export_args(
        request,
        encoder_key,
        &output_path.to_string_lossy(),
        crop,
        source_width,
        source_height,
        source_has_audio,
        video_kbps,
        audio_kbps,
    );
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = control.run(&request.settings.ffmpeg_path, &arg_refs, "Export failed") {
        remove_empty_file(output_path);
        return Err(error);
    }
    fs::metadata(output_path)
        .map(|metadata| metadata.len())
        .map_err(|error| error.to_string())
}

fn build_export_args(
    request: &ExportRequest,
    encoder_key: &str,
    output_path: &str,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
    source_has_audio: bool,
    video_kbps: Option<u32>,
    audio_kbps: u32,
) -> Vec<String> {
    let duration = kept_duration(request.start, request.end, &request.cuts);
    let video_kept = kept_segments(request.start, request.end, &request.cuts);
    let audio_kept = if request.settings.include_audio {
        kept_segments(request.audio_start, request.audio_end, &request.audio_cuts)
    } else {
        Vec::new()
    };
    let has_audio_output = source_has_audio && !audio_kept.is_empty();
    let audio_edit_matches_video = ranges_equal(&video_kept, &audio_kept);
    let mut args = vec!["-hide_banner".to_string(), "-y".to_string()];

    if request.cuts.is_empty()
        && request.speed_ranges.is_empty()
        && (!has_audio_output || audio_edit_matches_video)
    {
        if request.start > 0.000_5 {
            args.extend(["-ss".to_string(), seconds(request.start)]);
        }
        args.extend([
            "-i".to_string(),
            request.input_path.clone(),
            "-t".to_string(),
            seconds(duration),
        ]);
        let filters = build_filters(request, crop, source_width, source_height);
        if !filters.is_empty() {
            args.extend(["-vf".to_string(), filters]);
        }
        args.extend(["-map".to_string(), "0:v:0".to_string()]);
        if has_audio_output {
            args.extend([
                "-map".to_string(),
                "0:a?".to_string(),
                "-c:a".to_string(),
                "aac".to_string(),
                "-b:a".to_string(),
                format!("{}k", audio_kbps.max(64)),
            ]);
            if request.settings.audio_gain_db.abs() > 0.01 {
                args.extend([
                    "-af".to_string(),
                    format!("volume={:.6}", db_to_linear(request.settings.audio_gain_db)),
                ]);
            }
        } else {
            args.push("-an".to_string());
        }
    } else {
        let earliest_video = video_kept.first().map(|(start, _)| *start);
        let earliest_audio = if has_audio_output {
            audio_kept.first().map(|(start, _)| *start)
        } else {
            None
        };
        let seek_offset = seek_seconds(match (earliest_video, earliest_audio) {
            (Some(video_start), Some(audio_start)) => video_start.min(audio_start),
            (Some(video_start), None) => video_start,
            (None, Some(audio_start)) => audio_start,
            (None, None) => 0.0,
        });
        if seek_offset > 0.000_5 {
            args.extend(["-ss".to_string(), seconds(seek_offset)]);
        }
        args.extend(["-i".to_string(), request.input_path.clone()]);
        let (filter_complex, has_audio) = build_cut_filter(
            request,
            crop,
            source_width,
            source_height,
            source_has_audio,
            seek_offset,
        );
        args.extend(["-filter_complex".to_string(), filter_complex]);
        if has_audio {
            args.extend([
                "-map".to_string(),
                "[outv]".to_string(),
                "-map".to_string(),
                "[outa]".to_string(),
                "-c:a".to_string(),
                "aac".to_string(),
                "-b:a".to_string(),
                format!("{}k", audio_kbps.max(64)),
            ]);
        } else {
            args.extend(["-map".to_string(), "[outv]".to_string(), "-an".to_string()]);
        }
    }

    args.extend([
        "-r".to_string(),
        request.settings.frame_rate.clamp(5, 60).to_string(),
    ]);
    args.extend(encoder_args(encoder_key));
    if let Some(kbps) = video_kbps {
        args.extend([
            "-b:v".to_string(),
            format!("{}k", kbps),
            "-maxrate".to_string(),
            format!("{}k", kbps),
            "-bufsize".to_string(),
            format!("{}k", kbps.saturating_mul(2)),
        ]);
    } else {
        args.extend(preserve_quality_args(encoder_key));
    }
    args.extend([
        "-movflags".to_string(),
        "+faststart".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        output_path.to_string(),
    ]);
    args
}

fn can_copy_source_export(
    request: &ExportRequest,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
    source_duration: f64,
    source_has_audio: bool,
) -> bool {
    let video_is_full_source = request.start <= 0.001
        && request.cuts.is_empty()
        && request.speed_ranges.is_empty()
        && (request.end - source_duration).abs() <= 0.05;
    let audio_is_full_source = !source_has_audio
        || (request.settings.include_audio
            && request.audio_start <= 0.001
            && request.audio_cuts.is_empty()
            && (request.audio_end - request.end).abs() <= 0.05
            && request.settings.audio_gain_db.abs() <= 0.01);
    let transform_is_source = crop.x == 0
        && crop.y == 0
        && crop.width == source_width
        && crop.height == source_height
        && !request.auto_fit720
        && make_even(request.output_width) == source_width
        && make_even(request.output_height) == source_height;
    video_is_full_source && audio_is_full_source && transform_is_source
}

#[tauri::command]
async fn benchmark_encoders(request: ExportRequest, job_id: String, state: State<'_, AppState>) -> Result<Vec<BenchmarkResult>, String> {
    let job = state.exports.claim(&job_id)?;
    tauri::async_runtime::spawn_blocking(move || benchmark_encoders_sync(request, &job.control))
        .await
        .map_err(|error| format!("Benchmark worker failed: {}", error))?
}

fn benchmark_encoders_sync(request: ExportRequest, control: &ExportControl) -> Result<Vec<BenchmarkResult>, String> {
    let mut results = Vec::new();
    let output = PathBuf::from(&request.output_path);
    let folder = output
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = output
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("benchmark");

    for (encoder_key, encoder_label) in encoder_presets() {
        control.check()?;
        if request
            .settings
            .unsupported_encoder_keys
            .iter()
            .any(|key| key == encoder_key)
        {
            continue;
        }
        let path = folder.join(format!("{}-{}.mp4", stem, encoder_key));
        match export_with_encoder(&request, encoder_key, &path.to_string_lossy(), control) {
            Ok(result) => results.push(BenchmarkResult {
                encoder_key: encoder_key.to_string(),
                encoder_label: encoder_label.to_string(),
                path: result.path,
                bytes: result.bytes,
                seconds: result.seconds,
                success: true,
                error: String::new(),
            }),
            Err(error) => results.push(BenchmarkResult {
                encoder_key: encoder_key.to_string(),
                encoder_label: encoder_label.to_string(),
                path: path.to_string_lossy().to_string(),
                bytes: 0,
                seconds: 0.0,
                success: false,
                error,
            }),
        }
    }

    control.check()?;
    if results.iter().all(|result| !result.success) {
        return Err(results
            .iter()
            .map(|result| format!("{}: {}", result.encoder_label, result.error))
            .collect::<Vec<_>>()
            .join("\n"));
    }

    Ok(results)
}

#[cfg(windows)]
mod recording_picker;
#[cfg(windows)]
mod sources;

#[cfg(windows)]
#[tauri::command]
async fn recording_sources() -> Result<Vec<sources::Source>, String> {
    tauri::async_runtime::spawn_blocking(sources::sources).await.map_err(|e| e.to_string())
}

#[cfg(windows)]
#[tauri::command]
async fn recording_preview(hwnd: usize, pid: u32, region: sources::Region) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || sources::preview(hwnd, pid, region)).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn start_recording(
    request: RecordingRequest,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let mut recording = state
        .recording
        .lock()
        .map_err(|_| "Recording lock failed.".to_string())?;
    if recording.is_some() {
        return Err("Recording is already running.".to_string());
    }

    let active = spawn_recording(request, &app)?;
    let encoder = if active.nvenc { "NVENC" } else { "x264" };
    *recording = Some(active);
    Ok(encoder.into())
}

fn spawn_recording(request: RecordingRequest, app: &tauri::AppHandle) -> Result<ActiveRecording, String> {
    let mut active = start_capture(&request)?;
    let width = make_even(request.width).max(2);
    let height = make_even(request.height).max(2);
    if request.hwnd == 0 && !request.full_screen {
        active.overlay_child =
            start_recording_overlay(app, std::process::id(), request.x, request.y, width, height).ok();
    }
    set_recording_indicator(app, true);
    Ok(active)
}

/// Starts the screen recorder and the system-audio capture that goes with it.
fn start_capture(request: &RecordingRequest) -> Result<ActiveRecording, String> {
    let nvenc = cfg!(windows)
        && (request.hwnd != 0 || request.settings.capture_backend == CaptureBackend::DesktopDuplication);
    start_capture_with_encoder(request, nvenc)
}

fn capture_encoder_args(nvenc: bool) -> Vec<String> {
    let options = if nvenc {
        // Keep D3D11 textures on the capture device. No lookahead or frame reordering.
        "-c:v h264_nvenc -preset p3 -tune ll -rc constqp -qp 17 -bf 0"
    } else {
        "-c:v libx264 -preset ultrafast -crf 12 -pix_fmt yuv420p -tune zerolatency"
    };
    options.split_whitespace().map(String::from).collect()
}

fn start_capture_with_encoder(request: &RecordingRequest, nvenc: bool) -> Result<ActiveRecording, String> {
    let width = make_even(request.width).max(2);
    let height = make_even(request.height).max(2);
    let mut args = vec!["-hide_banner".into(), "-stats_period".into(), "0.1".into(), "-y".into()];
    args.extend(recording_input_args(request, width, height, nvenc)?);
    let fps = request.settings.frame_rate.clamp(5, 60);
    args.push("-an".into());
    args.extend(capture_encoder_args(nvenc));
    // Bound how far the viewer must decode after a random timeline seek.
    let keyframe_interval = if cfg!(windows) { fps.div_ceil(2) } else { fps * 2 };
    #[allow(unused_mut)]
    let mut take = recovery::Take::create(&media_root()?)?;
    args.extend(["-g".into(), keyframe_interval.to_string()]);
    args.extend(recovery::VIDEO_FLAGS.map(str::to_owned));
    args.push(take.video().to_string_lossy().into_owned());

    // Make audio readiness part of recording startup. This both guarantees that
    // every master has audio and gives muxing/live encoding a measured lead to trim.
    let mut audio = start_loopback_recording(&request.settings.ffmpeg_path, &take.folder)
        .map_err(|error| {
            let _ = take.discard();
            format!("Could not start system audio capture: {error}")
        })?;
    let mut command = hidden_command(&request.settings.ffmpeg_path);
    let mut child = match command
        .args(args)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let _ = stop_loopback_recording(Some(audio));
            let _ = take.discard();
            return Err(format!("Could not start FFmpeg: {}", error));
        }
    };
    #[cfg(windows)]
    if let Err(error) = take.track(&child) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stop_loopback_recording(Some(audio));
        let _ = take.discard();
        return Err(format!("Could not attach the recording process: {error}"));
    }
    let video_started_at = Instant::now();
    let audio_lead_seconds = video_started_at
        .checked_duration_since(audio.started_at)
        .unwrap_or_default()
        .as_secs_f64();
    // The live audio encoder is told where the video starts as soon as the
    // recorder's log shows when its first frame arrived.
    #[cfg(windows)]
    let on_first_frame = {
        let sender = audio.lead_sender.take();
        let audio_started_at = audio.started_at;
        move |first_frame_at: Option<Instant>| {
            if let Some(sender) = sender {
                let _ = sender.send(audio_lead_from_first_frame(
                    first_frame_at,
                    audio_started_at,
                    audio_lead_seconds,
                ));
            }
        }
    };
    #[cfg(not(windows))]
    let on_first_frame = {
        let trim = take.folder.join("trim.txt");
        let started = audio.started_at;
        move |at| {
            let lead = audio_lead_from_first_frame(at, started, audio_lead_seconds);
            let _ = fs::write(trim, lead.to_string());
        }
    };
    let log = match child.stderr.take() {
        Some(stderr) => Some(watch_recording_log(stderr, on_first_frame)),
        None => {
            on_first_frame(None);
            None
        }
    };
    let audio = Some(audio);

    // Catch driver/session failures before reporting a successful hardware start.
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(if nvenc { 1200 } else { 250 }) {
        if log.as_ref().is_some_and(|l| l.saw_frame.load(Ordering::SeqCst))
            || child.try_wait().ok().flatten().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if child
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        let _ = stop_loopback_recording(audio);
        let stderr = log.map(RecordingLog::finish).unwrap_or_default().text;
        if !fs::metadata(take.video()).is_ok_and(|f| f.len() > 0) {
            let _ = take.discard();
        }
        if nvenc && stderr.to_lowercase().contains("nvenc") {
            log::warn!("NVENC unavailable, retrying with x264: {stderr}");
            return start_capture_with_encoder(request, false);
        }
        return Err(format!("Recording failed to start: {}", stderr.trim()));
    }

    Ok(ActiveRecording {
        nvenc,
        child,
        overlay_child: None,
        audio,
        audio_lead_seconds,
        log,
        take,
    })
}

#[derive(Debug, Clone, Copy)]
struct CaptureDisplay {
    output_idx: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(target_os = "macos")]
fn recording_input_args(
    request: &RecordingRequest,
    _width: u32,
    _height: u32,
    _nvenc: bool,
) -> Result<Vec<String>, String> {
    avfoundation_input_args(request, request.settings.frame_rate.clamp(5, 60))
}

#[cfg(not(target_os = "macos"))]
fn recording_input_args(
    request: &RecordingRequest,
    width: u32,
    height: u32,
    nvenc: bool,
) -> Result<Vec<String>, String> {
    let fps = request.settings.frame_rate.clamp(5, 60);
    let transfer = if nvenc { "" } else { ",hwdownload,format=bgra" };
    #[cfg(windows)]
    if request.hwnd != 0 {
        if !sources::valid_window(request.hwnd, request.pid) {
            return Err("The selected window closed or was minimized. Select it again.".into());
        }
        ensure_capture_filter(&request.settings.ffmpeg_path, "gfxcapture")?;
        return Ok(vec![
            "-filter_complex".into(),
            format!("gfxcapture=hwnd={}:max_framerate={fps}:width=-2:height=-2:resize_mode=scale_aspect:display_border=1{transfer}", request.hwnd),
        ]);
    }
    match request.settings.capture_backend {
        CaptureBackend::Gdi => Ok(vec![
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            fps.to_string(),
            "-offset_x".into(),
            request.x.to_string(),
            "-offset_y".into(),
            request.y.to_string(),
            "-video_size".into(),
            format!("{width}x{height}"),
            "-i".into(),
            "desktop".into(),
        ]),
        CaptureBackend::DesktopDuplication => {
            ensure_capture_filter(&request.settings.ffmpeg_path, "ddagrab")?;
            let displays = desktop_duplication_displays()?;
            let (output_idx, offset_x, offset_y) = select_desktop_duplication_display(
                request.x,
                request.y,
                width,
                height,
                &displays,
            )?;
            Ok(vec![
                "-filter_complex".into(),
                format!(
                    "ddagrab=output_idx={output_idx}:framerate={fps}:video_size={width}x{height}:offset_x={offset_x}:offset_y={offset_y}{transfer}"
                ),
            ])
        }
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn ensure_capture_filter(ffmpeg_path: &str, filter: &str) -> Result<(), String> {
    let output = hidden_command(ffmpeg_path)
        .args(["-hide_banner", "-h", &format!("filter={filter}")])
        .output()
        .map_err(|error| format!("Could not check FFmpeg capture support: {error}"))?;
    let help = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() && help.contains(&format!("Filter {filter}")) {
        Ok(())
    } else if filter == "gfxcapture" {
        Err("Application recording needs FFmpeg with gfxcapture. Select FFmpeg 8.1 or later in Settings, or choose Entire Screen or Area.".into())
    } else {
        Err("This FFmpeg build does not support Desktop Duplication (ddagrab). Choose GDI in Capture Method or select a newer FFmpeg build.".to_string())
    }
}

fn select_desktop_duplication_display(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    displays: &[CaptureDisplay],
) -> Result<(u32, i32, i32), String> {
    let right = i64::from(x) + i64::from(width);
    let bottom = i64::from(y) + i64::from(height);
    for display in displays {
        if x >= display.left
            && y >= display.top
            && right <= i64::from(display.right)
            && bottom <= i64::from(display.bottom)
        {
            let offset_x = i32::try_from(i64::from(x) - i64::from(display.left))
                .map_err(|_| "Recording region coordinates are too large.".to_string())?;
            let offset_y = i32::try_from(i64::from(y) - i64::from(display.top))
                .map_err(|_| "Recording region coordinates are too large.".to_string())?;
            return Ok((
                display.output_idx,
                offset_x,
                offset_y,
            ));
        }
    }
    Err("Desktop Duplication needs the recording region to fit within one display. Select a region on one monitor or choose GDI in Capture Method.".to_string())
}

#[cfg(windows)]
fn desktop_duplication_displays() -> Result<Vec<CaptureDisplay>, String> {
    use windows::{
        core::Interface,
        Win32::{
            Graphics::{
                Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                Direct3D11::{
                    D3D11CreateDevice, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, ID3D11Device,
                },
                Dxgi::IDXGIDevice,
            },
            UI::HiDpi::{
                SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
        },
    };

    struct RestoreDpiContext(DPI_AWARENESS_CONTEXT);
    impl Drop for RestoreDpiContext {
        fn drop(&mut self) {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }

    // The region selector and FFmpeg use physical pixels. DXGI output bounds
    // are virtualized for DPI-unaware callers unless this thread is DPI aware.
    let previous_dpi_context =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let _restore_dpi_context = RestoreDpiContext(previous_dpi_context);

    let mut device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|error| format!("Could not identify the Desktop Duplication display: {error}"))?;
    let device = device.ok_or("Direct3D did not return a capture device.")?;
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|error| format!("Could not identify the graphics adapter: {error}"))?;
    let adapter = unsafe { dxgi_device.GetAdapter() }
        .map_err(|error| format!("Could not identify the graphics adapter: {error}"))?;
    let mut displays = Vec::new();
    for output_idx in 0..32 {
        let output = match unsafe { adapter.EnumOutputs(output_idx) } {
            Ok(output) => output,
            Err(_) => break,
        };
        let desc = unsafe { output.GetDesc() }
            .map_err(|error| format!("Could not read a display's bounds: {error}"))?;
        if desc.AttachedToDesktop.as_bool() {
            let rect = desc.DesktopCoordinates;
            displays.push(CaptureDisplay {
                output_idx,
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        }
    }
    if displays.is_empty() {
        return Err("Desktop Duplication found no active displays on the capture adapter.".to_string());
    }
    Ok(displays)
}

#[cfg(not(windows))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn desktop_duplication_displays() -> Result<Vec<CaptureDisplay>, String> {
    Err("Desktop Duplication is only available on Windows.".to_string())
}

/// macOS records through FFmpeg's AVFoundation screen input. Regions arrive in
/// global display points; the capture runs at the display's backing pixel
/// resolution, so the crop is scaled into pixels of the chosen screen.
#[cfg(target_os = "macos")]
fn avfoundation_input_args(request: &RecordingRequest, fps: u32) -> Result<Vec<String>, String> {
    let screens = macos_capture_screens()?;
    let displays: Vec<CaptureDisplay> = screens.iter().map(|screen| screen.bounds).collect();
    let (screen_index, offset_x, offset_y) = select_desktop_duplication_display(
        request.x,
        request.y,
        request.width,
        request.height,
        &displays,
    )
    .map_err(|_| "The recording region has to fit within one display. Select a region on one screen.".to_string())?;
    let screen = screens
        .iter()
        .find(|screen| screen.bounds.output_idx == screen_index)
        .ok_or("The selected display is no longer available.")?;
    let to_pixels = |points: f64| (points * screen.scale).round().max(0.0) as u32;
    let crop_x = to_pixels(f64::from(offset_x)).min(screen.pixel_width.saturating_sub(2));
    let crop_y = to_pixels(f64::from(offset_y)).min(screen.pixel_height.saturating_sub(2));
    let crop_width = make_even(to_pixels(f64::from(request.width)).min(screen.pixel_width - crop_x)).max(2);
    let crop_height = make_even(to_pixels(f64::from(request.height)).min(screen.pixel_height - crop_y)).max(2);
    Ok(vec![
        "-f".into(),
        "avfoundation".into(),
        "-capture_cursor".into(),
        "1".into(),
        "-framerate".into(),
        fps.to_string(),
        "-pixel_format".into(),
        "nv12".into(),
        "-i".into(),
        format!("Capture screen {screen_index}:none"),
        "-vf".into(),
        format!("crop={crop_width}:{crop_height}:{crop_x}:{crop_y}"),
    ])
}

/// Reads the host-clock time of the first captured frame from FFmpeg's input
/// summary ("Input #0, avfoundation, ..." followed by "Duration: N/A, start: 1234.5, ...").
#[cfg(target_os = "macos")]
fn avfoundation_start_seconds(stderr: &str) -> Option<f64> {
    let mut lines = stderr.lines().skip_while(|line| !line.contains("Input #0, avfoundation"));
    lines.next()?;
    lines.take(3).find_map(|line| {
        let (_, rest) = line.split_once("start: ")?;
        rest.split(',').next()?.trim().parse().ok()
    })
}

#[cfg(target_os = "macos")]
struct MacCaptureScreen {
    /// Bounds in global points, indexed like FFmpeg's "Capture screen N".
    bounds: CaptureDisplay,
    scale: f64,
    pixel_width: u32,
    pixel_height: u32,
}

#[cfg(target_os = "macos")]
fn macos_capture_screens() -> Result<Vec<MacCaptureScreen>, String> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
        fn CGDisplayModeRelease(mode: *mut c_void);
    }

    // FFmpeg numbers "Capture screen N" in CGGetActiveDisplayList order.
    let mut ids = [0_u32; 32];
    let mut count = 0_u32;
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 {
        return Err(format!("Could not list displays (CoreGraphics error {status})."));
    }
    let mut screens = Vec::new();
    for (index, id) in ids.iter().take(count as usize).enumerate() {
        let bounds = unsafe { CGDisplayBounds(*id) };
        let (pixel_width, pixel_height) = unsafe {
            let mode = CGDisplayCopyDisplayMode(*id);
            if mode.is_null() {
                (bounds.size.width as usize, bounds.size.height as usize)
            } else {
                let size = (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode));
                CGDisplayModeRelease(mode);
                size
            }
        };
        if bounds.size.width <= 0.0 || pixel_width == 0 || pixel_height == 0 {
            continue;
        }
        let left = bounds.origin.x.round() as i32;
        let top = bounds.origin.y.round() as i32;
        screens.push(MacCaptureScreen {
            bounds: CaptureDisplay {
                output_idx: index as u32,
                left,
                top,
                right: left + bounds.size.width.round() as i32,
                bottom: top + bounds.size.height.round() as i32,
            },
            scale: pixel_width as f64 / bounds.size.width,
            pixel_width: pixel_width as u32,
            pixel_height: pixel_height as u32,
        });
    }
    if screens.is_empty() {
        return Err("No active displays are available for recording.".to_string());
    }
    Ok(screens)
}

#[tauri::command]
fn recording_ended(state: State<'_, AppState>) -> bool {
    state.recording.lock().ok().and_then(|mut guard| {
        guard.as_mut()?.child.try_wait().ok().flatten()
    }).is_some()
}

#[tauri::command]
async fn stop_recording(
    app: tauri::AppHandle,
    settings: AppSettings,
    state: State<'_, AppState>,
) -> Result<VideoInfo, String> {
    let recording = {
        let mut guard = state
            .recording
            .lock()
            .map_err(|_| "Recording lock failed.".to_string())?;
        let Some(recording) = guard.take() else {
            return Err("No recording is running.".to_string());
        };
        recording
    };
    set_recording_indicator(&app, false);
    tauri::async_runtime::spawn_blocking(move || stop_recording_sync(recording, settings))
        .await
        .map_err(|error| format!("Stop recording worker failed: {error}"))?
}

fn stop_recording_sync(
    mut recording: ActiveRecording,
    settings: AppSettings,
) -> Result<VideoInfo, String> {
    stop_recording_overlay(&mut recording.overlay_child);
    #[cfg(target_os = "macos")]
    let audio_host_started_at = recording
        .audio
        .as_ref()
        .map(|audio| host_time_seconds() - audio.started_at.elapsed().as_secs_f64());
    // Audio keeps capturing until FFmpeg has written its last frame, so the
    // audio is never shorter than the video and `-shortest` cannot cut frames.
    let mut stop_signal_error = None;
    if let Some(stdin) = recording.child.stdin.as_mut() {
        if let Err(error) = stdin.write_all(b"q\n") {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                stop_signal_error = Some(error.to_string());
            }
        }
    }
    // Either sign is enough: the log shows a written frame, or the file has
    // its header, which FFmpeg writes once the first frame has arrived.
    let saw_frame = recording.log.as_ref().map(|log| log.saw_frame.clone());
    let has_recorded = || {
        saw_frame
            .as_ref()
            .is_some_and(|seen| seen.load(Ordering::SeqCst))
            || fs::metadata(recording.take.video()).is_ok_and(|file| file.len() > 0)
    };
    let exit = wait_for_recorder_exit(
        &mut recording.child,
        &has_recorded,
        EMPTY_RECORDER_QUIT_GRACE,
    );
    // Reading the log to its end also hands the audio its start position if a
    // very short recording has not done so yet, so do it before audio stops.
    let log = match recording.log.take() {
        Some(log) if exit.is_ok() || recording.child.try_wait().ok().flatten().is_some() => log.finish(),
        _ => RecordingLogOutput::default(),
    };
    #[cfg(not(target_os = "macos"))]
    let audio_started_at = recording.audio.as_ref().map(|audio| audio.started_at);
    let audio_result = stop_loopback_recording(recording.audio.take());

    let status = match exit {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = recording.take.discard();
            return Err("Nothing was recorded: the screen sent no picture. Is the display on?".into());
        }
        Err(error) => return Err(error.to_string()),
    };
    if !status.success() {
        return Err(format!("Recording failed: {}", log.text));
    }
    if let Some(error) = stop_signal_error {
        return Err(error);
    }
    // AVFoundation takes most of a second to deliver its first frame. Its
    // timestamps share the host clock with the audio capture, so measure the
    // lead from the first frame instead of from process start.
    #[cfg(target_os = "macos")]
    let audio_lead_seconds = audio_host_started_at
        .zip(avfoundation_start_seconds(&log.text))
        .map(|(audio_start, video_start)| (video_start - audio_start).max(0.0))
        .unwrap_or(recording.audio_lead_seconds);
    // The same value the live audio encoder was given while recording.
    #[cfg(not(target_os = "macos"))]
    let audio_lead_seconds = audio_started_at.map_or(recording.audio_lead_seconds, |started_at| {
        audio_lead_from_first_frame(log.first_frame_at, started_at, recording.audio_lead_seconds)
    });
    let audio = audio_result?;
    if let Some(LoopbackAudio::Wav(_, delay)) = &audio {
        let _ = fs::write(recording.take.folder.join("trim.txt"), (audio_lead_seconds - delay).to_string());
    }
    recording.take.publish(&settings, audio.as_ref(), audio_lead_seconds, false)
}

#[tauri::command]
fn reset_recording(
    request: RecordingRequest,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let mut guard = state
        .recording
        .lock()
        .map_err(|_| "Recording lock failed.".to_string())?;
    if guard.is_none() {
        return Err("No recording is running.".into());
    }
    set_recording_indicator(&app, false);
    if let Some(mut recording) = guard.take() {
        // The take being replaced is thrown away, so FFmpeg is ended rather
        // than asked to finish a file nobody will open.
        terminate_active_recording(&mut recording);
    }

    let active = spawn_recording(request, &app)?;
    let encoder = if active.nvenc { "NVENC" } else { "x264" };
    *guard = Some(active);
    Ok(encoder.into())
}

#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let target = PathBuf::from(path);
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        if target.is_file() {
            command.arg("-R");
        }
        command.arg(&target);
        command
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = Command::new("explorer.exe");
    #[cfg(not(target_os = "macos"))]
    if target.is_file() {
        command.arg(format!("/select,{}", target.to_string_lossy()));
    } else {
        command.arg(target);
    }
    command.spawn().map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
fn copy_file_to_clipboard(path: String) -> Result<(), String> {
    let path = PathBuf::from(path);
    if !path.is_file() {
        return Err("Export file does not exist.".to_string());
    }
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| format!("Could not open clipboard: {}", error))?;
    clipboard
        .set()
        .file_list(&[path])
        .map_err(|error| format!("Could not copy file to clipboard: {}", error))
}

fn parse_frame_rate(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rate = if let Some((num_str, den_str)) = trimmed.split_once('/') {
        let num = num_str.trim().parse::<f64>().ok()?;
        let den = den_str.trim().parse::<f64>().ok()?;
        if !den.is_finite() || den <= 0.0 {
            return None;
        }
        num / den
    } else {
        trimmed.parse::<f64>().ok()?
    };
    if rate.is_finite() && (0.5..=240.0).contains(&rate) {
        Some(rate)
    } else {
        None
    }
}

fn probe_video_file(
    settings: &AppSettings,
    media_path: &Path,
    original_path: &Path,
) -> Result<Option<VideoInfo>, String> {
    probe_video_file_with_control(settings, media_path, original_path, &ExportControl::default())
}

fn probe_video_file_with_control(
    settings: &AppSettings,
    media_path: &Path,
    original_path: &Path,
    control: &ExportControl,
) -> Result<Option<VideoInfo>, String> {
    let ffprobe = sibling_tool(&settings.ffmpeg_path, FFPROBE);
    let output = control.output(hidden_command(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate,codec_name,pix_fmt:format=duration",
            "-of",
            "default=noprint_wrappers=1",
            &media_path.to_string_lossy(),
        ]), "Could not read video")?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut width = 0;
    let mut height = 0;
    let mut duration_seconds = 0.0;
    let mut avg_frame_rate: Option<f64> = None;
    let mut r_frame_rate: Option<f64> = None;
    let mut codec_name = String::new();
    let mut pix_fmt = String::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("width=") {
            width = value.parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("height=") {
            height = value.parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("duration=") {
            duration_seconds = value.parse().unwrap_or(0.0);
        } else if let Some(value) = line.strip_prefix("avg_frame_rate=") {
            avg_frame_rate = parse_frame_rate(value);
        } else if let Some(value) = line.strip_prefix("r_frame_rate=") {
            r_frame_rate = parse_frame_rate(value);
        } else if let Some(value) = line.strip_prefix("codec_name=") {
            codec_name = value.to_string();
        } else if let Some(value) = line.strip_prefix("pix_fmt=") {
            pix_fmt = value.to_string();
        }
    }

    if width == 0 || height == 0 || duration_seconds <= 0.0 {
        return Ok(None);
    }

    let extension = media_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let browser_safe = (extension == "mp4" || extension == "m4v")
        && codec_name == "h264"
        && pix_fmt == "yuv420p";

    Ok(Some(VideoInfo {
        id: Uuid::new_v4().to_string(),
        path: media_path.to_string_lossy().to_string(),
        original_path: original_path.to_string_lossy().to_string(),
        width,
        height,
        duration_seconds,
        frame_rate: avg_frame_rate.or(r_frame_rate),
        browser_safe,
    }))
}

fn is_browser_safe_playback(settings: &AppSettings, media_path: &Path, control: &export_job::ProcessControl) -> Result<bool, String> {
    let extension = media_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension != "mp4" && extension != "m4v" {
        return Ok(false);
    }

    let ffprobe = sibling_tool(&settings.ffmpeg_path, FFPROBE);
    let output = control.output(hidden_command(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,pix_fmt",
            "-of",
            "default=noprint_wrappers=1",
            &media_path.to_string_lossy(),
        ]), "Could not probe playback format")?;
    if !output.status.success() {
        return Ok(false);
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut codec = String::new();
    let mut pix_fmt = String::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("codec_name=") {
            codec = value.to_string();
        } else if let Some(value) = line.strip_prefix("pix_fmt=") {
            pix_fmt = value.to_string();
        }
    }
    Ok(codec == "h264" && pix_fmt == "yuv420p")
}

fn source_has_audio_with_control(settings: &AppSettings, media_path: &Path, control: &ExportControl) -> Result<bool, String> {
    let ffprobe = sibling_tool(&settings.ffmpeg_path, FFPROBE);
    control.output(hidden_command(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=index",
            "-of",
            "csv=p=0",
            &media_path.to_string_lossy(),
        ]), "Could not read audio")
        .map(|output| {
            output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
        })
}

fn import_to_workspace(source: &Path) -> Result<PathBuf, String> {
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_alphanumeric()))
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "mp4".to_string());
    let suffix = Uuid::new_v4().simple().to_string();
    let destination = media_root()?.join(format!("source-{}-{}.{}", timestamp(), &suffix[..8], extension));
    fs::copy(source, &destination).map_err(|error| error.to_string())?;
    Ok(destination)
}

fn settings_path() -> Result<PathBuf, String> {
    Ok(app_root()?.join("settings.json"))
}

fn app_root() -> Result<PathBuf, String> {
    // Keep preview and settings fixtures out of the running user's profile.
    #[cfg(test)]
    if let Some(root) = std::env::var_os("QUICKCLIPPER_TEST_MEDIA") {
        return Ok(PathBuf::from(root));
    }
    let path = dirs::data_local_dir()
        .ok_or_else(|| "Could not resolve local app data directory.".to_string())?
        .join("QuickClipper");
    fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

fn media_root() -> Result<PathBuf, String> {
    #[cfg(test)]
    let path = std::env::var_os("QUICKCLIPPER_TEST_MEDIA")
        .map(PathBuf::from)
        .unwrap_or(app_root()?.join("Media"));
    #[cfg(not(test))]
    let path = app_root()?.join("Media");
    fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

fn preview_root() -> Result<PathBuf, String> {
    let path = app_root()?.join("Preview");
    fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

/// What an earlier run left in the preview cache. Listed once, up front, so
/// that deleting it later cannot touch anything this run creates.
fn stale_preview_entries(dir: &Path) -> Vec<PathBuf> {
    let list = |folder: &Path| -> Vec<PathBuf> {
        fs::read_dir(folder)
            .map(|entries| entries.filter_map(Result::ok).map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    let mut stale = Vec::new();
    for path in list(dir) {
        // Exact frames from every run share one folder, so only the frames
        // already in it are stale, not the folder.
        if path.is_dir() && path.file_name().is_some_and(|name| name == "exact") {
            stale.extend(list(&path));
        } else {
            stale.push(path);
        }
    }
    stale
}

fn remove_preview_entries(entries: &[PathBuf]) {
    for path in entries {
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
fn prune_preview_cache_dir(dir: &Path) {
    remove_preview_entries(&stale_preview_entries(dir));
}

/// Clears the previous runs' thumbnails, proxies and exact frames in the
/// background. Recordings in the media folder are never touched.
fn prune_preview_cache() {
    if let Ok(dir) = preview_root() {
        let stale = stale_preview_entries(&dir);
        thread::spawn(move || remove_preview_entries(&stale));
    }
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    Ok(())
}

const FFPROBE: &str = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

fn sibling_tool(ffmpeg_path: &str, tool: &str) -> String {
    let ffmpeg = Path::new(ffmpeg_path);
    if ffmpeg.is_absolute() {
        if let Some(parent) = ffmpeg.parent() {
            let sibling = parent.join(tool);
            if sibling.exists() {
                return sibling.to_string_lossy().to_string();
            }
        }
    }
    tool.to_string()
}

fn hidden_command(program: &str) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = Command::new(resolve_program(program));
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x00004000;
        let program_name = Path::new(program)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let flags = if program_name.contains("ffmpeg") {
            CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        } else {
            CREATE_NO_WINDOW
        };
        command.creation_flags(flags);
    }
    command
}

/// Apps started from Finder or at login get a minimal PATH without Homebrew,
/// so bare tool names such as "ffmpeg" fall back to the Homebrew locations.
#[cfg(target_os = "macos")]
fn resolve_program(program: &str) -> PathBuf {
    let path = Path::new(program);
    if path.components().count() != 1 {
        return path.to_path_buf();
    }
    let search_path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&search_path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
        .map(|folder| folder.join(program))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| path.to_path_buf())
}

#[cfg(not(target_os = "macos"))]
fn resolve_program(program: &str) -> PathBuf {
    #[cfg(windows)]
    if matches!(program, "ffmpeg" | "ffprobe" | "ffprobe.exe") {
        if let Ok(exe) = std::env::current_exe() {
            let bundled = exe.with_file_name(program).with_extension("exe");
            if bundled.is_file() {
                return bundled;
            }
        }
    }
    PathBuf::from(program)
}

#[cfg(windows)]
fn start_loopback_recording(ffmpeg_path: &str, folder: &Path) -> Result<LoopbackRecording, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let ffmpeg_path = ffmpeg_path.to_string();
    let folder = folder.to_owned();
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let (lead_sender, lead_receiver) = mpsc::sync_channel(1);
    let thread = thread::spawn(move || {
        capture_loopback_to_audio(worker_stop, ffmpeg_path, folder, lead_receiver, ready_sender)
    });
    match ready_receiver.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(started_at)) => Ok(LoopbackRecording {
            stop,
            lead_sender: Some(lead_sender),
            thread,
            started_at,
        }),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            Err("Timed out while starting system audio capture.".to_string())
        }
    }
}

#[cfg(target_os = "macos")]
fn start_loopback_recording(_ffmpeg_path: &str, folder: &Path) -> Result<LoopbackRecording, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let path = folder.join("audio.wav");
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let thread = thread::spawn(move || capture_loopback_to_wav(worker_stop, path, ready_sender));
    match ready_receiver.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(started_at)) => Ok(LoopbackRecording {
            stop,
            thread,
            started_at,
        }),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            Err("Timed out while starting system audio capture.".to_string())
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn start_loopback_recording(_ffmpeg_path: &str, _folder: &Path) -> Result<LoopbackRecording, String> {
    Err("System audio capture is only available on Windows and macOS.".to_string())
}

fn stop_loopback_recording(
    recording: Option<LoopbackRecording>,
) -> Result<Option<LoopbackAudio>, String> {
    let Some(recording) = recording else {
        return Ok(None);
    };
    recording.stop.store(true, Ordering::SeqCst);
    #[cfg(windows)]
    drop(recording.lead_sender);
    recording
        .thread
        .join()
        .map_err(|_| "Audio capture thread panicked.".to_string())?
}

#[cfg(windows)]
fn wasapi_pcm_format(
    format: &windows::Win32::Media::Audio::WAVEFORMATEX,
    format_bytes: &[u8],
) -> Option<&'static str> {
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    const SUBTYPE_PCM: [u8; 16] = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    const SUBTYPE_IEEE_FLOAT: [u8; 16] = [
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];

    let bits = format.wBitsPerSample;
    match format.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT if bits == 32 => Some("f32le"),
        WAVE_FORMAT_PCM => match bits {
            16 => Some("s16le"),
            24 => Some("s24le"),
            32 => Some("s32le"),
            _ => None,
        },
        WAVE_FORMAT_EXTENSIBLE if format_bytes.len() >= 40 => {
            let subtype = &format_bytes[24..40];
            if subtype == SUBTYPE_IEEE_FLOAT && bits == 32 {
                Some("f32le")
            } else if subtype == SUBTYPE_PCM {
                match bits {
                    16 => Some("s16le"),
                    24 => Some("s24le"),
                    32 => Some("s32le"),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// How many recent packets (10 ms each) the playout delay is judged from.
#[cfg(windows)]
const PLAYOUT_DELAY_PACKETS: usize = 100;

/// Drivers that report more than this are not trusted with the difference.
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_PLAYOUT_DELAY_SECONDS: f64 = 0.15;

/// How long after it is captured the system's audio is actually played: the
/// median of what recent packets reported, so one late packet cannot skew it.
#[cfg_attr(not(windows), allow(dead_code))]
fn typical_playout_delay(delays: &std::collections::VecDeque<f64>) -> f64 {
    let mut sorted: Vec<f64> = delays.iter().copied().filter(|delay| delay.is_finite()).collect();
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2].clamp(0.0, MAX_PLAYOUT_DELAY_SECONDS)
}

/// The system performance counter in 100 ns units, the clock WASAPI stamps
/// captured packets with.
#[cfg(windows)]
fn performance_counter_100ns() -> Option<i64> {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let mut counter = 0i64;
    let mut frequency = 0i64;
    unsafe {
        QueryPerformanceCounter(&mut counter).ok()?;
        QueryPerformanceFrequency(&mut frequency).ok()?;
    }
    (frequency > 0).then(|| (counter as i128 * 10_000_000 / frequency as i128) as i64)
}

/// The most audio held while waiting to learn where the video starts: a few
/// minutes of it. The wait is normally well under a second.
#[cfg(windows)]
const MAX_HELD_AUDIO_BYTES: usize = 64 * 1024 * 1024;

/// Where captured PCM goes on Windows: into an FFmpeg process that encodes it
/// to AAC while recording, so stopping only has to stream-copy the result, or,
/// when that process cannot start, into a WAV that is encoded at stop.
#[cfg(windows)]
enum LiveAudioSink {
    LiveAac {
        child: Child,
        sender: mpsc::Sender<Vec<u8>>,
        /// Feeds the encoder. Capture never waits on the encoder's pipe, so a
        /// busy machine cannot make the capture buffer overflow.
        writer: thread::JoinHandle<bool>,
        path: PathBuf,
        /// PCM held back until the video's start is known.
        pending: Option<Vec<u8>>,
        /// The recorder produced no frame for minutes, so the audio was given
        /// up rather than held in memory without limit.
        abandoned: bool,
        drop_bytes_remaining: usize,
        bytes_sent: u64,
    },
    Wav {
        file: fs::File,
        path: PathBuf,
        data_bytes: u32,
        playout_delay_seconds: f64,
    },
}

#[cfg(windows)]
impl LiveAudioSink {
    /// Called before capture starts, so starting the encoder cannot stall it.
    fn open(
        ffmpeg_path: &str,
        folder: &Path,
        pcm_format: Option<&str>,
        sample_rate: u32,
        channels: u16,
        format_bytes: &[u8],
    ) -> Result<Self, String> {
        if let Some(sink) = pcm_format
            .and_then(|format| Self::open_live_aac(ffmpeg_path, folder, format, sample_rate, channels))
        {
            return Ok(sink);
        }
        let path = folder.join("audio.wav");
        let mut file = fs::File::create(&path).map_err(|error| error.to_string())?;
        write_wave_header(&mut file, format_bytes, 0)?;
        Ok(Self::Wav {
            file,
            path,
            data_bytes: 0,
            playout_delay_seconds: 0.0,
        })
    }

    fn open_live_aac(
        ffmpeg_path: &str,
        folder: &Path,
        pcm_format: &str,
        sample_rate: u32,
        channels: u16,
    ) -> Option<Self> {
        let path = folder.join("audio.m4a");
        let mut child = hidden_command(ffmpeg_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                pcm_format,
                "-probesize",
                "32",
                "-analyzeduration",
                "1",
                "-ar",
                &sample_rate.to_string(),
                "-ac",
                &channels.to_string(),
                "-i",
                "pipe:0",
                "-c:a",
                "aac",
                "-b:a",
                "320k",
            ])
            .args(recovery::AUDIO_FLAGS)
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&path);
            return None;
        };
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        let writer = thread::spawn(move || {
            let mut delivered = true;
            for chunk in receiver {
                // Keep draining after a failure so capture is never blocked.
                if delivered && stdin.write_all(&chunk).is_err() {
                    delivered = false;
                }
            }
            delivered
        });
        Some(Self::LiveAac {
            child,
            sender,
            writer,
            path,
            pending: Some(Vec::new()),
            abandoned: false,
            drop_bytes_remaining: 0,
            bytes_sent: 0,
        })
    }

    /// The audio capture started `lead_seconds` before the video, and what it
    /// captures is played `playout_delay_seconds` later. The encoder gets the
    /// audio that was heard from the video's start on; a WAV is trimmed the
    /// same way when it is muxed.
    fn set_video_start(
        &mut self,
        lead_seconds: f64,
        playout_delay_seconds: f64,
        sample_rate: u32,
        frame_bytes: usize,
    ) {
        let (pending, drop_bytes_remaining) = match self {
            Self::Wav {
                playout_delay_seconds: stored,
                path,
                ..
            } => {
                let _ = fs::write(path.with_file_name("trim.txt"), (lead_seconds - playout_delay_seconds).to_string());
                *stored = playout_delay_seconds;
                return;
            }
            Self::LiveAac {
                abandoned: true, ..
            } => return,
            Self::LiveAac {
                pending,
                drop_bytes_remaining,
                ..
            } => (pending, drop_bytes_remaining),
        };
        let Some(held) = pending.take() else {
            return;
        };
        let skip_seconds = lead_seconds.max(0.0) - playout_delay_seconds;
        let frames = (skip_seconds.abs() * sample_rate as f64).round() as usize;
        if skip_seconds >= 0.0 {
            *drop_bytes_remaining = frames.saturating_mul(frame_bytes);
        } else {
            // The video started before this audio was heard: begin with silence.
            let _ = self.write_bytes(&vec![0u8; frames.saturating_mul(frame_bytes)]);
        }
        let _ = self.write_bytes(&held);
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self {
            Self::LiveAac {
                sender,
                pending,
                abandoned,
                drop_bytes_remaining,
                bytes_sent,
                ..
            } => {
                if let Some(held) = pending {
                    if held.len() + bytes.len() > MAX_HELD_AUDIO_BYTES {
                        *abandoned = true;
                        *held = Vec::new();
                    }
                    if !*abandoned {
                        held.extend_from_slice(bytes);
                    }
                    return Ok(());
                }
                if *drop_bytes_remaining >= bytes.len() {
                    *drop_bytes_remaining -= bytes.len();
                    return Ok(());
                }
                let kept = &bytes[*drop_bytes_remaining..];
                *drop_bytes_remaining = 0;
                // A dead encoder is reported by finish(); the video is still good.
                let _ = sender.send(kept.to_vec());
                *bytes_sent = bytes_sent.saturating_add(kept.len() as u64);
                Ok(())
            }
            Self::Wav {
                file, data_bytes, ..
            } => {
                file.write_all(bytes).map_err(|error| error.to_string())?;
                *data_bytes = data_bytes.saturating_add(bytes.len() as u32);
                Ok(())
            }
        }
    }

    fn write_silence(
        &mut self,
        frame_bytes: usize,
        mut frames: u64,
        sample_rate: u64,
    ) -> Result<(), String> {
        if frames == 0 || frame_bytes == 0 {
            return Ok(());
        }
        let max_chunk_frames = (sample_rate / 10).max(1);
        let zeros = vec![0u8; max_chunk_frames as usize * frame_bytes];
        while frames > 0 {
            let chunk_frames = frames.min(max_chunk_frames);
            let bytes = chunk_frames as usize * frame_bytes;
            self.write_bytes(&zeros[..bytes])?;
            frames -= chunk_frames;
        }
        Ok(())
    }

    fn finish(self) -> Result<Option<LoopbackAudio>, String> {
        match self {
            Self::LiveAac {
                mut child,
                sender,
                writer,
                path,
                pending,
                bytes_sent,
                ..
            } => {
                // Closing the channel ends the writer, which closes the
                // encoder's input so it can finish the file.
                drop(sender);
                let delivered = writer.join().unwrap_or(false);
                let encoded = child.wait().is_ok_and(|status| status.success());
                // Audio still held back never learned where the video starts.
                let usable = pending.is_none()
                    && delivered
                    && encoded
                    && bytes_sent > 0
                    && fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) > 64;
                if usable {
                    Ok(Some(LoopbackAudio::Aac(path)))
                } else if bytes_sent > 0 && fs::metadata(&path).is_ok_and(|f| f.len() > 64) {
                    // The encoder may have completed some fragments before it failed.
                    Err("Audio encoding stopped early. Check Recover in the Media Pool.".into())
                } else {
                    let _ = fs::remove_file(&path);
                    Ok(None)
                }
            }
            Self::Wav {
                mut file,
                path,
                data_bytes,
                playout_delay_seconds,
            } => {
                finalize_wave_header(&mut file, data_bytes)?;
                if data_bytes == 0 {
                    let _ = fs::remove_file(&path);
                    Ok(None)
                } else {
                    Ok(Some(LoopbackAudio::Wav(path, playout_delay_seconds)))
                }
            }
        }
    }
}

#[cfg(windows)]
fn capture_loopback_to_audio(
    stop: Arc<AtomicBool>,
    ffmpeg_path: String,
    folder: PathBuf,
    lead_receiver: mpsc::Receiver<f64>,
    ready_sender: mpsc::SyncSender<Result<Instant, String>>,
) -> Result<Option<LoopbackAudio>, String> {
    use std::{ptr::null_mut, slice};
    use windows::Win32::{
        Media::Audio::{
            eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
            IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
                COINIT_MULTITHREADED,
            },
            Threading::Sleep,
        },
    };

    let mut ready_sender = Some(ready_sender);
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(|error| error.to_string())?;
        let result = (|| -> Result<Option<LoopbackAudio>, String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|error| error.to_string())?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|error| error.to_string())?;
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|error| error.to_string())?;
            let mix_format = audio_client
                .GetMixFormat()
                .map_err(|error| error.to_string())?;
            if mix_format.is_null() {
                return Err("Windows returned an empty audio mix format.".to_string());
            }

            let format = *mix_format;
            let frame_bytes = format.nBlockAlign as usize;
            if frame_bytes == 0 {
                CoTaskMemFree(Some(mix_format.cast()));
                return Err("Windows returned an invalid audio block alignment.".to_string());
            }

            // Keep-alive silent render stream: keeps Windows WASAPI audio engine mixer active
            // even when no other applications are playing sound.
            let keepalive_render: Option<(IAudioClient, IAudioRenderClient, u32)> = (|| {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        0,
                        1_000_000,
                        0,
                        mix_format,
                        None,
                    )
                    .ok()?;
                let render_service: IAudioRenderClient = client.GetService().ok()?;
                let buffer_frames = client.GetBufferSize().ok()?;
                let data = render_service.GetBuffer(buffer_frames).ok()?;
                std::ptr::write_bytes(data, 0, buffer_frames as usize * frame_bytes);
                render_service
                    .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .ok()?;
                client.Start().ok()?;
                Some((client, render_service, buffer_frames))
            })();

            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    1_000_000,
                    0,
                    mix_format,
                    None,
                )
                .map_err(|error| error.to_string())?;

            let capture_client: IAudioCaptureClient = audio_client
                .GetService()
                .map_err(|error| error.to_string())?;
            let format_bytes = slice::from_raw_parts(
                mix_format.cast::<u8>(),
                std::mem::size_of::<WAVEFORMATEX>() + format.cbSize as usize,
            )
            .to_vec();
            let pcm_format = wasapi_pcm_format(&format, &format_bytes);
            let mut sink = LiveAudioSink::open(
                &ffmpeg_path,
                &folder,
                pcm_format,
                format.nSamplesPerSec,
                format.nChannels,
                &format_bytes,
            )?;
            let mut lead_known = false;
            let mut playout_delays: std::collections::VecDeque<f64> =
                std::collections::VecDeque::with_capacity(PLAYOUT_DELAY_PACKETS);

            let start_instant = Instant::now();
            let start_counter = performance_counter_100ns();
            audio_client.Start().map_err(|error| error.to_string())?;
            if let Some(sender) = ready_sender.take() {
                let _ = sender.send(Ok(start_instant));
            }

            let sample_rate = format.nSamplesPerSec as u64;
            let mut total_frames_written: u64 = 0;
            // The endpoint's device position can predate this capture stream.
            // Anchor the file timeline to the first packet instead of turning
            // that pre-existing device time into leading silence.
            let mut next_device_position: Option<u64> = None;

            loop {
                if !lead_known {
                    if let Ok(lead_seconds) = lead_receiver.try_recv() {
                        sink.set_video_start(
                            lead_seconds,
                            typical_playout_delay(&playout_delays),
                            format.nSamplesPerSec,
                            frame_bytes,
                        );
                        lead_known = true;
                    }
                }

                // Top up silent keep-alive buffer if running
                if let Some((ref render_cl, ref render_srv, buf_size)) = keepalive_render {
                    if let Ok(padding) = render_cl.GetCurrentPadding() {
                        let to_write = buf_size.saturating_sub(padding);
                        if to_write > 0 {
                            if let Ok(data) = render_srv.GetBuffer(to_write) {
                                std::ptr::write_bytes(data, 0, to_write as usize * frame_bytes);
                                let _ = render_srv
                                    .ReleaseBuffer(to_write, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                            }
                        }
                    }
                }

                let mut next_packet_frames = capture_client
                    .GetNextPacketSize()
                    .map_err(|error| error.to_string())?;

                if next_packet_frames == 0 {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    Sleep(5);
                    continue;
                }

                while next_packet_frames > 0 {
                    let mut data = null_mut();
                    let mut frames = 0u32;
                    let mut flags = Default::default();
                    let mut device_position = 0_u64;
                    let mut played_at_counter = 0_u64;
                    capture_client
                        .GetBuffer(
                            &mut data,
                            &mut frames,
                            &mut flags,
                            Some(&mut device_position),
                            Some(&mut played_at_counter),
                        )
                        .map_err(|error| error.to_string())?;

                    let timestamp_valid =
                        (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32) == 0;
                    let (gap_frames, overlap_frames, following_device_position) =
                        capture_packet_alignment(
                            next_device_position,
                            device_position,
                            frames,
                            timestamp_valid,
                        );
                    if gap_frames > 0 {
                        sink.write_silence(frame_bytes, gap_frames, sample_rate)?;
                        total_frames_written = total_frames_written.saturating_add(gap_frames);
                    }

                    // Windows hands audio over before the device plays it and
                    // stamps each packet with when that will be. Compare that
                    // with where the packet lands in the captured audio.
                    if let (true, Some(start_counter)) = (timestamp_valid, start_counter) {
                        let played_after_start = (played_at_counter as i64 - start_counter) as f64
                            / 10_000_000.0
                            + overlap_frames as f64 / sample_rate as f64;
                        let captured_after_start = total_frames_written as f64 / sample_rate as f64;
                        if playout_delays.len() == PLAYOUT_DELAY_PACKETS {
                            playout_delays.pop_front();
                        }
                        playout_delays.push_back(played_after_start - captured_after_start);
                    }

                    let writable_frames = frames as u64 - overlap_frames;
                    let bytes = writable_frames as usize * frame_bytes;
                    if bytes > 0 {
                        if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                            sink.write_bytes(&vec![0u8; bytes])?;
                        } else {
                            let byte_offset = overlap_frames as usize * frame_bytes;
                            sink.write_bytes(slice::from_raw_parts(
                                data.cast::<u8>().add(byte_offset),
                                bytes,
                            ))?;
                        }
                        total_frames_written = total_frames_written.saturating_add(writable_frames);
                    }
                    next_device_position = following_device_position;
                    capture_client
                        .ReleaseBuffer(frames)
                        .map_err(|error| error.to_string())?;
                    next_packet_frames = capture_client
                        .GetNextPacketSize()
                        .map_err(|error| error.to_string())?;
                }
            }

            // A recording stopped right after it started learns the video's
            // start only now; without it the audio could not be placed.
            if !lead_known {
                if let Ok(lead_seconds) = lead_receiver.try_recv() {
                    sink.set_video_start(
                        lead_seconds,
                        typical_playout_delay(&playout_delays),
                        format.nSamplesPerSec,
                        frame_bytes,
                    );
                }
            }

            // All queued packets have been drained. Wall-clock padding is safe
            // only now, because no delayed packet can overlap the inserted tail.
            let final_elapsed = start_instant.elapsed().as_secs_f64();
            let final_expected = (final_elapsed * sample_rate as f64) as u64;
            if final_expected > total_frames_written {
                sink.write_silence(
                    frame_bytes,
                    final_expected - total_frames_written,
                    sample_rate,
                )?;
            }

            let _ = audio_client.Stop();
            if let Some((render_cl, _, _)) = keepalive_render {
                let _ = render_cl.Stop();
            }
            CoTaskMemFree(Some(mix_format.cast()));
            sink.finish()
        })();
        if let Some(sender) = ready_sender.take() {
            let error = result
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| "System audio capture stopped before startup completed.".to_string());
            let _ = sender.send(Err(error));
        }
        CoUninitialize();
        result
    }
}

/// Captures system audio through ScreenCaptureKit and writes it as 32-bit
/// float WAV on the same timeline contract as the Windows loopback capture:
/// the file starts at the moment capture is reported ready, gaps are filled
/// with silence, and the tail is padded to wall-clock length.
#[cfg(target_os = "macos")]
fn capture_loopback_to_wav(
    stop: Arc<AtomicBool>,
    path: PathBuf,
    ready_sender: mpsc::SyncSender<Result<Instant, String>>,
) -> Result<Option<LoopbackAudio>, String> {
    use screencapturekit::{cm::CMSampleBuffer, prelude::*};

    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: usize = 2;
    // Packet timestamps within this many frames of the expected position are
    // treated as contiguous, so timestamp rounding never becomes a click.
    const JITTER_FRAMES: u64 = 96;

    let mut ready_sender = Some(ready_sender);
    let result = (|| -> Result<Option<LoopbackAudio>, String> {
        let content = SCShareableContent::get()
            .map_err(|error| screen_capture_permission_error(&error.to_string()))?;
        let display = content
            .displays()
            .into_iter()
            .next()
            .ok_or("No display is available for system audio capture.")?;
        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build();
        // Only the audio of this stream is used; keep its video tiny and slow.
        let config = SCStreamConfiguration::new()
            .with_width(2)
            .with_height(2)
            .with_minimum_frame_interval(&CMTime::new(1, 1))
            .with_captures_audio(true)
            .with_sample_rate(SAMPLE_RATE as i32)
            .with_channel_count(CHANNELS as i32);

        let (packet_sender, packets) = mpsc::channel::<(f64, Vec<f32>)>();
        let mut stream = SCStream::new(&filter, &config);
        stream
            .add_output_handler(
                move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                    if !matches!(of_type, SCStreamOutputType::Audio) {
                        return;
                    }
                    if let Some(packet) = interleaved_audio_packet(&sample, CHANNELS) {
                        let _ = packet_sender.send(packet);
                    }
                },
                SCStreamOutputType::Audio,
            )
            .ok_or("Could not attach the system audio output.")?;

        let mut file = fs::File::create(&path).map_err(|error| error.to_string())?;
        write_wave_header(&mut file, &float_wave_format(SAMPLE_RATE, CHANNELS as u16), 0)?;

        let start_host_seconds = host_time_seconds();
        let start_instant = Instant::now();
        stream
            .start_capture()
            .map_err(|error| screen_capture_permission_error(&error.to_string()))?;
        if let Some(sender) = ready_sender.take() {
            let _ = sender.send(Ok(start_instant));
        }

        let frame_bytes = CHANNELS * std::mem::size_of::<f32>();
        let sample_rate = u64::from(SAMPLE_RATE);
        let mut next_position = Some(0_u64);
        let mut total_frames_written = 0_u64;
        let mut data_bytes = 0_u32;
        let mut write_packet = |file: &mut fs::File, (pts, samples): (f64, Vec<f32>)| -> Result<(), String> {
            let frames = (samples.len() / CHANNELS) as u64;
            if frames == 0 {
                return Ok(());
            }
            let mut position = ((pts - start_host_seconds) * sample_rate as f64).round().max(0.0) as u64;
            if let Some(expected) = next_position {
                if position.abs_diff(expected) <= JITTER_FRAMES {
                    position = expected;
                }
            }
            let (gap_frames, overlap_frames, following_position) =
                capture_packet_alignment(next_position, position, frames as u32, true);
            if gap_frames > 0 {
                write_silence_frames(file, frame_bytes, gap_frames, sample_rate, &mut data_bytes)?;
                total_frames_written = total_frames_written.saturating_add(gap_frames);
            }
            let writable = &samples[overlap_frames as usize * CHANNELS..];
            if !writable.is_empty() {
                let bytes: Vec<u8> = writable.iter().flat_map(|sample| sample.to_le_bytes()).collect();
                file.write_all(&bytes).map_err(|error| error.to_string())?;
                data_bytes = data_bytes.saturating_add(bytes.len() as u32);
                total_frames_written = total_frames_written.saturating_add((writable.len() / CHANNELS) as u64);
            }
            next_position = following_position;
            Ok(())
        };

        while !stop.load(Ordering::SeqCst) {
            match packets.recv_timeout(Duration::from_millis(20)) {
                Ok(packet) => write_packet(&mut file, packet)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let final_elapsed = start_instant.elapsed().as_secs_f64();
        let _ = stream.stop_capture();
        while let Ok(packet) = packets.try_recv() {
            write_packet(&mut file, packet)?;
        }

        let final_expected = (final_elapsed * sample_rate as f64) as u64;
        if final_expected > total_frames_written {
            write_silence_frames(
                &mut file,
                frame_bytes,
                final_expected - total_frames_written,
                sample_rate,
                &mut data_bytes,
            )?;
        }
        finalize_wave_header(&mut file, data_bytes)?;
        if data_bytes == 0 {
            let _ = fs::remove_file(&path);
            Ok(None)
        } else {
            Ok(Some(LoopbackAudio::Wav(path, 0.0)))
        }
    })();
    if let Some(sender) = ready_sender.take() {
        let error = result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "System audio capture stopped before startup completed.".to_string());
        let _ = sender.send(Err(error));
    }
    result
}

/// Returns the packet's presentation time in host-clock seconds and its
/// samples interleaved as `channels`-channel float frames.
#[cfg(target_os = "macos")]
fn interleaved_audio_packet(
    sample: &screencapturekit::cm::CMSampleBuffer,
    channels: usize,
) -> Option<(f64, Vec<f32>)> {
    let pts = sample.presentation_timestamp().as_seconds()?;
    let list = sample.audio_buffer_list()?;
    let floats = |data: &[u8]| -> Vec<f32> {
        data.chunks_exact(4)
            .map(|bytes| f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect()
    };
    let first = list.get(0)?;
    if list.num_buffers() == 1 && first.number_channels as usize == channels {
        return Some((pts, floats(first.data())));
    }
    // ScreenCaptureKit delivers non-interleaved float32: one buffer per channel.
    let planes: Vec<Vec<f32>> = (0..list.num_buffers())
        .filter_map(|index| list.get(index))
        .map(|buffer| floats(buffer.data()))
        .collect();
    let frames = planes.iter().map(Vec::len).min()?;
    let mut interleaved = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        for channel in 0..channels {
            let plane = &planes[channel.min(planes.len() - 1)];
            interleaved.push(plane[frame]);
        }
    }
    Some((pts, interleaved))
}

/// WAVEFORMATEX for IEEE float PCM.
#[cfg(target_os = "macos")]
fn float_wave_format(sample_rate: u32, channels: u16) -> Vec<u8> {
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    let block_align = channels * 4;
    let mut format = Vec::with_capacity(18);
    format.extend_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes());
    format.extend_from_slice(&channels.to_le_bytes());
    format.extend_from_slice(&sample_rate.to_le_bytes());
    format.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    format.extend_from_slice(&block_align.to_le_bytes());
    format.extend_from_slice(&32_u16.to_le_bytes());
    format.extend_from_slice(&0_u16.to_le_bytes());
    format
}

/// Seconds on the host clock that ScreenCaptureKit timestamps samples with.
#[cfg(target_os = "macos")]
fn host_time_seconds() -> f64 {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }
    let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
    let ticks = unsafe {
        mach_timebase_info(&mut info);
        mach_absolute_time()
    };
    if info.denom == 0 {
        return 0.0;
    }
    ticks as f64 * f64::from(info.numer) / f64::from(info.denom) / 1_000_000_000.0
}

#[cfg(target_os = "macos")]
fn screen_capture_permission_error(detail: &str) -> String {
    format!(
        "QuickClipper needs Screen & System Audio Recording permission. Allow it in System Settings > Privacy & Security > Screen & System Audio Recording, then reopen QuickClipper. ({detail})"
    )
}

#[cfg(target_os = "macos")]
fn write_silence_frames(
    file: &mut fs::File,
    frame_bytes: usize,
    frames: u64,
    sample_rate: u64,
    data_bytes: &mut u32,
) -> Result<(), String> {
    let chunk_frames = sample_rate.max(1);
    let silence = vec![0_u8; chunk_frames as usize * frame_bytes];
    let mut remaining = frames;
    while remaining > 0 {
        let frames_now = remaining.min(chunk_frames);
        let bytes_now = frames_now as usize * frame_bytes;
        file.write_all(&silence[..bytes_now])
            .map_err(|error| error.to_string())?;
        *data_bytes = data_bytes.saturating_add(bytes_now as u32);
        remaining -= frames_now;
    }
    Ok(())
}

fn capture_packet_alignment(
    next_device_position: Option<u64>,
    packet_device_position: u64,
    packet_frames: u32,
    timestamp_valid: bool,
) -> (u64, u64, Option<u64>) {
    let Some(next_device_position) = next_device_position else {
        let following_device_position = timestamp_valid
            .then(|| packet_device_position.saturating_add(packet_frames as u64));
        return (0, 0, following_device_position);
    };
    if !timestamp_valid {
        return (
            0,
            0,
            Some(next_device_position.saturating_add(packet_frames as u64)),
        );
    }

    let gap_frames = packet_device_position.saturating_sub(next_device_position);
    let overlap_frames = next_device_position
        .saturating_sub(packet_device_position)
        .min(packet_frames as u64);
    let following_device_position = next_device_position.max(
        packet_device_position.saturating_add(packet_frames as u64),
    );
    (gap_frames, overlap_frames, Some(following_device_position))
}

fn write_wave_header(
    file: &mut fs::File,
    format_bytes: &[u8],
    data_bytes: u32,
) -> Result<(), String> {
    let riff_bytes = 4u32
        .saturating_add(8)
        .saturating_add(format_bytes.len() as u32)
        .saturating_add(8)
        .saturating_add(data_bytes);
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    file.write_all(b"RIFF").map_err(|error| error.to_string())?;
    file.write_all(&riff_bytes.to_le_bytes())
        .map_err(|error| error.to_string())?;
    file.write_all(b"WAVEfmt ")
        .map_err(|error| error.to_string())?;
    file.write_all(&(format_bytes.len() as u32).to_le_bytes())
        .map_err(|error| error.to_string())?;
    file.write_all(format_bytes)
        .map_err(|error| error.to_string())?;
    file.write_all(b"data").map_err(|error| error.to_string())?;
    file.write_all(&data_bytes.to_le_bytes())
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn finalize_wave_header(file: &mut fs::File, data_bytes: u32) -> Result<(), String> {
    file.flush().map_err(|error| error.to_string())?;
    let current = file.stream_position().map_err(|error| error.to_string())?;
    file.seek(SeekFrom::Start(4))
        .map_err(|error| error.to_string())?;
    file.write_all(&(current.saturating_sub(8) as u32).to_le_bytes())
        .map_err(|error| error.to_string())?;
    let data_size_offset = current.saturating_sub(data_bytes as u64).saturating_sub(4);
    file.seek(SeekFrom::Start(data_size_offset))
        .map_err(|error| error.to_string())?;
    file.write_all(&data_bytes.to_le_bytes())
        .map_err(|error| error.to_string())?;
    file.seek(SeekFrom::End(0))
        .map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn start_recording_overlay(
    _app: &tauri::AppHandle,
    parent_pid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RecordingOverlay, String> {
    let script = r#"
$ParentPid = __PARENT_PID__
$X = __X__
$Y = __Y__
$W = __W__
$H = __H__
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class NativeWindowStyles {
  [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr hWnd, int nIndex);
  [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr hWnd, int nIndex, int dwNewLong);
  [DllImport("user32.dll", SetLastError=true)] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, UInt32 uFlags);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
  [DllImport("user32.dll", SetLastError=true)] public static extern bool SetWindowDisplayAffinity(IntPtr hWnd, UInt32 dwAffinity);
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
try { [NativeWindowStyles]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null } catch { try { [NativeWindowStyles]::SetProcessDPIAware() | Out-Null } catch {} }
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$script:parentProcess = $null
try {
  $script:parentProcess = [System.Diagnostics.Process]::GetProcessById($ParentPid)
  $null = $script:parentProcess.Handle
} catch {
  exit 0
}
$transparent = [System.Drawing.Color]::FromArgb(255, 255, 0, 255)
$record = [System.Drawing.Color]::FromArgb(229, 72, 77)
$window = New-Object System.Windows.Forms.Form
$window.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$window.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$window.Bounds = New-Object System.Drawing.Rectangle -ArgumentList ($X - 3), ($Y - 36), ($W + 6), ($H + 42)
$window.TopMost = $true
$window.ShowInTaskbar = $false
$window.BackColor = $transparent
$window.TransparencyKey = $transparent
$timerText = New-Object System.Windows.Forms.Label
$timerText.Text = '00:00'
$timerText.AutoSize = $true
$timerText.Padding = New-Object System.Windows.Forms.Padding -ArgumentList 8, 4, 8, 4
$timerText.BackColor = [System.Drawing.Color]::FromArgb(204, 17, 17, 17)
$timerText.ForeColor = [System.Drawing.Color]::White
$timerText.Font = New-Object System.Drawing.Font -ArgumentList $timerText.Font, ([System.Drawing.FontStyle]::Bold)
$timerText.Location = New-Object System.Drawing.Point -ArgumentList 0, 0
$window.Controls.Add($timerText)
foreach ($panel in @(
  @{ X = 0; Y = 33; W = $W + 6; H = 3 },
  @{ X = 0; Y = 33; W = 3; H = $H + 6 },
  @{ X = $W + 3; Y = 33; W = 3; H = $H + 6 },
  @{ X = 0; Y = $H + 36; W = $W + 6; H = 3 }
)) {
  $edge = New-Object System.Windows.Forms.Panel
  $edge.BackColor = $record
  $edge.Bounds = New-Object System.Drawing.Rectangle -ArgumentList $panel.X, $panel.Y, $panel.W, $panel.H
  $window.Controls.Add($edge)
}
$script:HWND_TOPMOST = [IntPtr](-1)
$script:SWP_NOSIZE = 0x0001
$script:SWP_NOMOVE = 0x0002
$script:SWP_NOACTIVATE = 0x0010
$script:SWP_FRAMECHANGED = 0x0020
$script:SWP_SHOWWINDOW = 0x0040
$script:SWP_NOOWNERZORDER = 0x0200
$script:SW_SHOWNOACTIVATE = 4
$script:WDA_EXCLUDEFROMCAPTURE = [uint32]0x11
$script:overlayEnabled = $true
function Test-ParentAlive {
  if ($null -eq $script:parentProcess) { return $false }
  try { return -not $script:parentProcess.HasExited } catch { return $false }
}
function Set-OverlayTopMost {
  if ($script:overlayEnabled -and $window -and -not $window.IsDisposed -and $window.IsHandleCreated) {
    [NativeWindowStyles]::ShowWindow($window.Handle, $script:SW_SHOWNOACTIVATE) | Out-Null
    $flags = [uint32]($script:SWP_NOSIZE -bor $script:SWP_NOMOVE -bor $script:SWP_NOACTIVATE -bor $script:SWP_SHOWWINDOW -bor $script:SWP_NOOWNERZORDER)
    [NativeWindowStyles]::SetWindowPos($window.Handle, $script:HWND_TOPMOST, 0, 0, 0, 0, $flags) | Out-Null
  }
}
$started = [DateTime]::Now
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$timer.Add_Tick({
  if (-not (Test-ParentAlive)) {
    $window.Close()
    return
  }
  $elapsed = [DateTime]::Now - $started
  if ($elapsed.TotalHours -ge 1) { $timerText.Text = $elapsed.ToString('hh\:mm\:ss') } else { $timerText.Text = $elapsed.ToString('mm\:ss') }
  Set-OverlayTopMost
})
$window.Add_Shown({
  $hwnd = $window.Handle
  $style = [NativeWindowStyles]::GetWindowLong($hwnd, -20)
  # WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE.
  # This keeps the overlay click-through, out of Alt-Tab, and unable to lose
  # focus on behalf of the application beneath it.
  [NativeWindowStyles]::SetWindowLong($hwnd, -20, $style -bor 0x20 -bor 0x80 -bor 0x80000 -bor 0x08000000) | Out-Null
  # The overlay is positioned over the capture region, so a desktop capture
  # would otherwise record its timer and border. Hide it if this Windows
  # version cannot exclude the window from screen capture.
  if (-not [NativeWindowStyles]::SetWindowDisplayAffinity($hwnd, $script:WDA_EXCLUDEFROMCAPTURE)) {
    $script:overlayEnabled = $false
    $window.Close()
    return
  }
  $frameFlags = [uint32]($script:SWP_NOSIZE -bor $script:SWP_NOMOVE -bor $script:SWP_NOACTIVATE -bor $script:SWP_FRAMECHANGED -bor $script:SWP_SHOWWINDOW -bor $script:SWP_NOOWNERZORDER)
  [NativeWindowStyles]::SetWindowPos($hwnd, $script:HWND_TOPMOST, 0, 0, 0, 0, $frameFlags) | Out-Null
  Set-OverlayTopMost
  $timer.Start()
})
$window.Add_Deactivate({ Set-OverlayTopMost })
$window.Add_VisibleChanged({ if ($window.Visible) { Set-OverlayTopMost } })
$window.Add_Closed({ $timer.Stop(); if ($script:parentProcess) { $script:parentProcess.Dispose() } })
[void]$window.ShowDialog()
"#
    .replace("__PARENT_PID__", &parent_pid.to_string())
    .replace("__X__", &x.to_string())
    .replace("__Y__", &y.to_string())
    .replace("__W__", &width.to_string())
    .replace("__H__", &height.to_string());
    hidden_command("powershell.exe")
        .args([
            "-NoProfile",
            "-STA",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .spawn()
        .map_err(|error| format!("Recording overlay failed: {}", error))
}

#[cfg(not(target_os = "macos"))]
fn stop_recording_overlay(child: &mut Option<RecordingOverlay>) {
    if let Some(mut overlay) = child.take() {
        let _ = overlay.kill();
        let _ = overlay.wait();
    }
}

#[cfg(target_os = "macos")]
const RECORDING_OVERLAY_LABEL: &str = "recording-overlay";

/// The timer and border sit just outside the region, in a click-through
/// window that is also excluded from screen capture.
#[cfg(target_os = "macos")]
fn start_recording_overlay(
    app: &tauri::AppHandle,
    _parent_pid: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RecordingOverlay, String> {
    if let Some(previous) = app.get_webview_window(RECORDING_OVERLAY_LABEL) {
        let _ = previous.destroy();
    }
    let window = tauri::WebviewWindowBuilder::new(
        app,
        RECORDING_OVERLAY_LABEL,
        tauri::WebviewUrl::App("index.html?overlay=1".into()),
    )
    .title("QuickClipper Recording")
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .resizable(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .visible_on_all_workspaces(true)
    .content_protected(true)
    .focused(false)
    .inner_size(f64::from(width) + 6.0, f64::from(height) + 42.0)
    .position(f64::from(x) - 3.0, f64::from(y) - 36.0)
    .build()
    .map_err(|error| format!("Recording overlay failed: {error}"))?;
    let _ = window.set_ignore_cursor_events(true);
    raise_above_menu_bar(&window);
    Ok(window)
}

#[cfg(target_os = "macos")]
fn stop_recording_overlay(overlay: &mut Option<RecordingOverlay>) {
    if let Some(window) = overlay.take() {
        let _ = window.destroy();
    }
}

fn interrupt_recording(recording: &mut ActiveRecording) {
    stop_recording_overlay(&mut recording.overlay_child);
    let _ = recording.child.kill();
    let _ = recording.child.wait();
    if let Some(log) = recording.log.take() {
        let _ = log.finish();
    }
    let _ = stop_loopback_recording(recording.audio.take());
}

fn terminate_active_recording(recording: &mut ActiveRecording) {
    interrupt_recording(recording);
    if let Err(error) = recording.take.discard() {
        log::warn!("Could not remove discarded recording: {error}");
    }
}

fn run_command(exe: &str, args: &[&str], label: &str) -> Result<(), String> {
    let output = hidden_command(exe)
        .args(args)
        .output()
        .map_err(|error| format!("{}: {}", label, error))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error_message(
            label,
            &String::from_utf8_lossy(&output.stderr),
        ))
    }
}

fn command_error_message(label: &str, stderr: &str) -> String {
    let lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let preferred = lines
        .iter()
        .rev()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("invalid")
                || lower.contains("error")
                || lower.contains("failed")
                || lower.contains("could not")
                || lower.contains("nothing was written")
                || lower.contains("conversion failed")
        })
        .or_else(|| {
            lines.iter().rev().find(|line| {
                !line.starts_with("Input #")
                    && !line.starts_with("Metadata:")
                    && !line.starts_with("Duration:")
                    && !line.starts_with("Stream #")
                    && !line.starts_with("Press [q]")
                    && !line.starts_with("frame=")
            })
        })
        .copied()
        .unwrap_or("process exited with an error");
    format!("{}: {}", label, preferred)
}

fn remove_empty_file(path: &Path) {
    if fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(1)
        == 0
    {
        let _ = fs::remove_file(path);
    }
}

fn clamp_export_crop(crop: &Crop, source_width: u32, source_height: u32) -> Crop {
    let x = even_floor(crop.x.min(source_width.saturating_sub(2)));
    let y = even_floor(crop.y.min(source_height.saturating_sub(2)));
    let max_width = source_width.saturating_sub(x).max(2);
    let max_height = source_height.saturating_sub(y).max(2);
    Crop {
        x,
        y,
        width: make_even(crop.width.min(max_width).max(2)),
        height: make_even(crop.height.min(max_height).max(2)),
    }
}

fn build_filters(
    request: &ExportRequest,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
) -> String {
    let mut filters = Vec::new();
    let cropped =
        crop.x > 0 || crop.y > 0 || crop.width != source_width || crop.height != source_height;
    let mut current_width = source_width;
    let mut current_height = source_height;
    if cropped && crop.width > 0 && crop.height > 0 {
        filters.push(format!(
            "crop={}:{}:{}:{}",
            make_even(crop.width),
            make_even(crop.height),
            crop.x,
            crop.y
        ));
        current_width = make_even(crop.width);
        current_height = make_even(crop.height);
    }

    if request.auto_fit720 {
        filters.push("crop=min(iw\\,ih*16/9):min(ih\\,iw*9/16):(iw-ow)/2:(ih-oh)/2".to_string());
        filters.push("scale=1280:720".to_string());
    } else if request.output_width > 0
        && request.output_height > 0
        && (make_even(request.output_width) != current_width
            || make_even(request.output_height) != current_height)
    {
        filters.push(format!(
            "scale={}:{}",
            make_even(request.output_width),
            make_even(request.output_height)
        ));
    }

    filters.join(",")
}

fn build_cut_filter(
    request: &ExportRequest,
    crop: &Crop,
    source_width: u32,
    source_height: u32,
    source_has_audio: bool,
    seek_offset: f64,
) -> (String, bool) {
    let video_kept = kept_segments(request.start, request.end, &request.cuts);
    let audio_kept = if request.settings.include_audio && source_has_audio {
        kept_segments(request.audio_start, request.audio_end, &request.audio_cuts)
    } else {
        Vec::new()
    };
    let video_pieces = speed_pieces(&video_kept, &request.speed_ranges);
    let audio_pieces = speed_pieces(&audio_kept, &request.speed_ranges);
    let filters = build_filters(request, crop, source_width, source_height);
    let target_fps = request.settings.frame_rate.clamp(5, 60);
    let has_audio = !audio_pieces.is_empty();
    let mut parts = Vec::new();
    for (index, piece) in video_pieces.iter().enumerate() {
        let pts = if (piece.speed - 1.0).abs() > 1e-6 {
            format!("(PTS-STARTPTS)/{:.6}", piece.speed)
        } else {
            "PTS-STARTPTS".to_string()
        };
        let mut video = format!(
            "[0:v]trim=start={}:end={},setpts={}",
            seconds((piece.start - seek_offset).max(0.0)),
            seconds((piece.end - seek_offset).max(0.0)),
            pts
        );
        // Drop excess frames before scaling on sped-up pieces.
        if piece.speed > 1.0 + 1e-6 {
            video.push_str(&format!(",fps={target_fps}"));
        }
        if !filters.is_empty() {
            video.push(',');
            video.push_str(&filters);
        }
        video.push_str(&format!("[v{}]", index));
        parts.push(video);
    }

    let video_inputs = (0..video_pieces.len())
        .map(|index| format!("[v{}]", index))
        .collect::<Vec<_>>()
        .join("");
    parts.push(format!(
        "{}concat=n={}:v=1:a=0[outv]",
        video_inputs,
        video_pieces.len()
    ));

    if has_audio {
        for (index, piece) in audio_pieces.iter().enumerate() {
            parts.push(format!(
                "{}[a{}]",
                audio_piece_filter(piece, request.settings.audio_gain_db, seek_offset),
                index
            ));
        }
        let audio_inputs = (0..audio_pieces.len())
            .map(|index| format!("[a{}]", index))
            .collect::<Vec<_>>()
            .join("");
        parts.push(format!(
            "{}concat=n={}:v=0:a=1[outa]",
            audio_inputs,
            audio_pieces.len()
        ));
    }
    (parts.join(";"), has_audio)
}

fn kept_segments(start: f64, end: f64, cuts: &[CutRange]) -> Vec<(f64, f64)> {
    let mut ranges = cuts.to_vec();
    ranges.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut cursor = start;
    let mut kept = Vec::new();
    for cut in ranges {
        let cut_start = cut.start.max(start);
        let cut_end = cut.end.min(end);
        if cut_end <= cut_start {
            continue;
        }
        if cut_start > cursor {
            kept.push((cursor, cut_start));
        }
        cursor = cursor.max(cut_end);
    }
    if cursor < end {
        kept.push((cursor, end));
    }
    kept
}

/// Splits kept source stretches wherever a speed range begins or ends.
fn speed_pieces(kept: &[(f64, f64)], ranges: &[SpeedRange]) -> Vec<SpeedPiece> {
    let mut ranges: Vec<&SpeedRange> = ranges
        .iter()
        .filter(|range| range.end > range.start && range.speed.is_finite() && range.speed > 0.0)
        .collect();
    ranges.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    let mut pieces = Vec::new();
    let mut push = |start: f64, end: f64, speed: f64, mute_audio: bool| {
        if end - start > 0.000_5 {
            pieces.push(SpeedPiece { start, end, speed, mute_audio });
        }
    };
    for &(start, end) in kept {
        let mut cursor = start;
        for range in &ranges {
            let range_start = range.start.max(start).max(cursor);
            let range_end = range.end.min(end);
            if range_end <= range_start {
                continue;
            }
            push(cursor, range_start, 1.0, false);
            push(range_start, range_end, range.speed.clamp(0.05, 1000.0), range.mute_audio);
            cursor = range_end;
        }
        push(cursor, end, 1.0, false);
    }
    pieces
}

fn output_duration(pieces: &[SpeedPiece]) -> f64 {
    pieces.iter().map(|piece| (piece.end - piece.start) / piece.speed).sum()
}

fn kept_duration(start: f64, end: f64, cuts: &[CutRange]) -> f64 {
    kept_segments(start, end, cuts)
        .iter()
        .map(|(segment_start, segment_end)| segment_end - segment_start)
        .sum()
}

fn ranges_equal(left: &[(f64, f64)], right: &[(f64, f64)]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right.iter()).all(
            |((left_start, left_end), (right_start, right_end))| {
                (left_start - right_start).abs() < 0.001 && (left_end - right_end).abs() < 0.001
            },
        )
}

fn target_size_bytes(max_mb: f64) -> u64 {
    (max_mb.max(0.1) * 1024.0 * 1024.0).round() as u64
}

fn choose_audio_wav_profile(settings: &AppSettings, duration: f64) -> AudioWavProfile {
    const PROFILES: [AudioWavProfile; 5] = [
        AudioWavProfile {
            codec: "pcm_s24le",
            sample_rate: 48_000,
            channels: 2,
            kbps: 2304,
        },
        AudioWavProfile {
            codec: "pcm_s16le",
            sample_rate: 48_000,
            channels: 2,
            kbps: 1536,
        },
        AudioWavProfile {
            codec: "pcm_s16le",
            sample_rate: 44_100,
            channels: 2,
            kbps: 1412,
        },
        AudioWavProfile {
            codec: "pcm_s16le",
            sample_rate: 48_000,
            channels: 1,
            kbps: 768,
        },
        AudioWavProfile {
            codec: "pcm_s16le",
            sample_rate: 44_100,
            channels: 1,
            kbps: 706,
        },
    ];
    let first_profile = match effective_audio_quality(settings) {
        "best" => 0,
        "optimized" => 1,
        _ => 2,
    };
    if first_profile == 0 {
        return PROFILES[0];
    }
    if !settings.size_cap_enabled {
        return PROFILES[first_profile];
    }
    let target = target_size_bytes(settings.max_megabytes);
    PROFILES[first_profile..]
        .iter()
        .copied()
        .find(|profile| estimate_audio_wav_bytes(*profile, duration) <= target)
        .unwrap_or(PROFILES[PROFILES.len() - 1])
}

fn estimate_audio_wav_bytes(profile: AudioWavProfile, duration: f64) -> u64 {
    ((profile.kbps as f64 * 1000.0 / 8.0) * duration.max(0.0) + 4096.0).ceil() as u64
}

fn attempt_output_path(output_path: &Path, attempt: usize) -> PathBuf {
    let parent = output_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = output_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("clip");
    let extension = output_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("mp4");
    parent.join(format!("{}.sizecap-{}.{}", stem, attempt + 1, extension))
}

fn cleanup_attempts(paths: &[PathBuf], keep: Option<&Path>) {
    for path in paths {
        if keep.is_some_and(|kept| kept == path) {
            continue;
        }
        let _ = fs::remove_file(path);
    }
    if let Some(path) = keep {
        let _ = fs::remove_file(path);
    }
}

fn format_bytes_raw(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    format!("{:.2} MB", mb)
}

fn calculate_video_bitrate(
    max_mb: f64,
    duration: f64,
    audio_kbps: u32,
    max_video_kbps: u32,
) -> u32 {
    let total_kbits = max_mb.max(0.1) * 8192.0 * 0.985;
    ((total_kbits / duration.max(0.5)) as i32 - audio_kbps as i32).clamp(250, max_video_kbps as i32)
        as u32
}

fn db_to_linear(db: f64) -> f64 {
    10_f64.powf(db.clamp(-24.0, 36.0) / 20.0)
}

fn encoder_args(key: &str) -> Vec<String> {
    match key {
        "x264-slow" => vec!["-c:v", "libx264", "-preset", "slow"],
        "x264-veryslow" => vec!["-c:v", "libx264", "-preset", "veryslow"],
        "x265-medium" => vec!["-c:v", "libx265", "-preset", "medium"],
        "x265-slow" => vec!["-c:v", "libx265", "-preset", "slow"],
        "h264-nvenc-fast" => vec!["-c:v", "h264_nvenc", "-preset", "p1"],
        "h264-nvenc" => vec!["-c:v", "h264_nvenc", "-preset", "p5"],
        "h264-nvenc-max" => vec!["-c:v", "h264_nvenc", "-preset", "p7"],
        "hevc-nvenc-fast" => vec!["-c:v", "hevc_nvenc", "-preset", "p1"],
        "hevc-nvenc" => vec!["-c:v", "hevc_nvenc", "-preset", "p5"],
        "hevc-nvenc-max" => vec!["-c:v", "hevc_nvenc", "-preset", "p7"],
        "h264-videotoolbox" => vec!["-c:v", "h264_videotoolbox"],
        // hvc1 tagging lets QuickTime and Safari play the file.
        "hevc-videotoolbox" => vec!["-c:v", "hevc_videotoolbox", "-tag:v", "hvc1"],
        _ => vec!["-c:v", "libx264", "-preset", "medium"],
    }
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn preserve_quality_args(key: &str) -> Vec<String> {
    let args = if key.contains("nvenc") {
        vec!["-rc", "vbr", "-cq", "18", "-b:v", "0"]
    } else if key.contains("videotoolbox") {
        vec!["-q:v", "70"]
    } else if key.contains("x265") {
        vec!["-crf", "20"]
    } else {
        vec!["-crf", "18"]
    };
    args.into_iter().map(str::to_string).collect()
}

fn encoder_presets() -> Vec<(&'static str, &'static str)> {
    let mut presets = vec![
        ("x264-medium", "H.264 Medium"),
        ("x264-slow", "H.264 Slow"),
        ("x264-veryslow", "H.264 Veryslow"),
        ("x265-medium", "H.265 Medium"),
        ("x265-slow", "H.265 Slow"),
    ];
    if cfg!(target_os = "macos") {
        presets.extend([
            ("h264-videotoolbox", "H.264 VideoToolbox"),
            ("hevc-videotoolbox", "H.265 VideoToolbox"),
        ]);
    } else {
        presets.extend([
            ("h264-nvenc-fast", "H.264 NVENC Fast"),
            ("h264-nvenc", "H.264 NVENC Quality"),
            ("h264-nvenc-max", "H.264 NVENC Max"),
            ("hevc-nvenc-fast", "H.265 NVENC Fast"),
            ("hevc-nvenc", "H.265 NVENC Quality"),
            ("hevc-nvenc-max", "H.265 NVENC Max"),
        ]);
    }
    presets
}

fn make_even(value: u32) -> u32 {
    if value % 2 == 0 {
        value
    } else {
        value.saturating_sub(1).max(2)
    }
}

fn even_floor(value: u32) -> u32 {
    value.saturating_sub(value % 2)
}

fn seconds(value: f64) -> String {
    format!("{:.3}", value.max(0.0))
}

/// An input seek position, floored to the millisecond FFmpeg is given, so trim
/// times rebased onto it land on the same frames as trims from the file start.
fn seek_seconds(value: f64) -> f64 {
    (value.max(0.0) * 1000.0).floor() / 1000.0
}

fn millis(value: f64) -> u64 {
    (value.max(0.0) * 1000.0).round() as u64
}

fn timestamp() -> String {
    Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn set_recording_indicator(app: &tauri::AppHandle, recording: bool) {
    let Some(tray) = app.tray_by_id("quickclipper") else { return };
    let _ = tray.set_tooltip(Some(if recording { "QuickClipper - Recording" } else { "QuickClipper" }));
    #[cfg(windows)]
    if recording {
        // A static tray light stays out of the recorded desktop and needs no repaint timer.
        let mut pixels = vec![0u8; 32 * 32 * 4];
        for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            let x = (i % 32) as i32 - 16;
            let y = (i / 32) as i32 - 16;
            match x * x + y * y {
                0..=144 => pixel.copy_from_slice(&[236, 53, 65, 255]),
                145..=196 => pixel.copy_from_slice(&[255; 4]),
                _ => {}
            }
        }
        let _ = tray.set_icon(Some(tauri::image::Image::new_owned(pixels, 32, 32)));
    } else {
        let _ = tray.set_icon(app.default_window_icon().cloned());
    }
}

fn create_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let open = MenuItem::with_id(app, "open", "Open QuickClipper", true, None::<&str>)?;
    let record = MenuItem::with_id(app, "record", "Record / Stop", true, None::<&str>)?;
    let reset = MenuItem::with_id(app, "reset", "Reset Recording", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &record, &reset, &quit])?;

    let mut tray = TrayIconBuilder::with_id("quickclipper")
        .tooltip("QuickClipper")
        .menu(&menu);
    if let Some(icon) = app.default_window_icon().cloned() {
        tray = tray.icon(icon);
    }
    tray.on_menu_event(|app, event| match event.id.as_ref() {
        "open" => show_main_window(app),
        "record" => {
            let _ = app.emit("tray-record-toggle", ());
        }
        "reset" => {
            let _ = app.emit("tray-record-reset", ());
        }
        "quit" => {
            // Stop normally so the take is available in the editor immediately.
            if app.state::<AppState>().recording.lock().is_ok_and(|guard| guard.is_some()) {
                let _ = app.emit("tray-record-toggle", ());
            } else {
                app.exit(0);
            }
        }
        _ => {}
    })
    .on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            show_main_window(tray.app_handle());
        }
    })
    .build(app)?;

    Ok(())
}

#[cfg(target_os = "macos")]
const HIDE_TO_MENU_BAR_ID: &str = "hide-to-menu-bar";

/// The menu bar stays hidden for a menu-bar app, but its key equivalents
/// still work. This is Tauri's default macOS menu, except that Cmd+Q puts
/// QuickClipper back in the menu bar so its hotkeys keep working; Quit in the
/// menu-bar icon's menu (and logging out) still exit.
#[cfg(target_os = "macos")]
fn background_app_menu(app: &tauri::App) -> tauri::Result<Menu<tauri::Wry>> {
    use tauri::menu::{PredefinedMenuItem, Submenu};
    let close_app = MenuItem::with_id(
        app,
        HIDE_TO_MENU_BAR_ID,
        "Close QuickClipper",
        true,
        Some("CmdOrCtrl+Q"),
    )?;
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                "QuickClipper",
                true,
                &[
                    &PredefinedMenuItem::about(app, None, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::hide(app, None)?,
                    &PredefinedMenuItem::hide_others(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &close_app,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &PredefinedMenuItem::undo(app, None)?,
                    &PredefinedMenuItem::redo(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::cut(app, None)?,
                    &PredefinedMenuItem::copy(app, None)?,
                    &PredefinedMenuItem::paste(app, None)?,
                    &PredefinedMenuItem::select_all(app, None)?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Window",
                true,
                &[
                    &PredefinedMenuItem::minimize(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::close_window(app, None)?,
                ],
            )?,
        ],
    )
}

fn focus_webview_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    window.show().map_err(|error| error.to_string())?;
    let _ = window.unminimize();
    let _ = window.set_always_on_top(true);
    thread::sleep(Duration::from_millis(80));
    let _ = window.set_always_on_top(false);
    window.set_focus().map_err(|error| error.to_string())
}

#[tauri::command]
fn hide_for_capture(app: tauri::AppHandle) -> Result<(), String> {
    app.get_webview_window("main").ok_or("Missing editor")?.hide().map_err(|e| e.to_string())
}

#[tauri::command]
fn focus_main_window(app: tauri::AppHandle) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Err("Main window is not available.".to_string());
    };
    focus_webview_window(&window)
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = focus_webview_window(&window);
    }
}

/// The name QuickClipper starts at login under; on macOS also the name of its
/// login agent, `~/Library/LaunchAgents/QuickClipper.plist`.
const AUTOSTART_NAME: &str = "QuickClipper";

/// Turns starting at login on or off. An enabled entry is written again so it
/// picks up the current app path and arguments.
#[tauri::command]
fn set_start_at_login(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let autolaunch = app.autolaunch();
    if autolaunch.is_enabled().map_err(|error| error.to_string())? {
        autolaunch.disable().map_err(|error| error.to_string())?;
    }
    if enabled {
        autolaunch.enable().map_err(|error| error.to_string())?;
        #[cfg(target_os = "macos")]
        mark_login_agent_interactive()?;
    }
    Ok(())
}

/// launchd throttles a login agent that names no ProcessType, and everything
/// it starts: QuickClipper and its FFmpeg ran at a lowered priority, and the
/// screen capture fell to about 27 frames a second. An interactive agent runs
/// like an app opened from Finder.
#[cfg(target_os = "macos")]
fn mark_login_agent_interactive() -> Result<(), String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set.")?;
    let path = PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{AUTOSTART_NAME}.plist"));
    let plist = fs::read_to_string(&path)
        .map_err(|error| format!("Could not read the login agent: {error}"))?;
    if let Some(marked) = with_interactive_process_type(&plist) {
        fs::write(&path, marked)
            .map_err(|error| format!("Could not update the login agent: {error}"))?;
    }
    Ok(())
}

/// The plist with `ProcessType` set to `Interactive`, or `None` when it
/// already names a ProcessType or has no dictionary to add it to.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn with_interactive_process_type(plist: &str) -> Option<String> {
    if plist.contains("<key>ProcessType</key>") {
        return None;
    }
    let end = plist.rfind("</dict>")?;
    Some(format!(
        "{}<key>ProcessType</key>\n  <string>Interactive</string>\n  {}",
        &plist[..end],
        &plist[end..]
    ))
}

fn should_start_hidden_in_tray() -> bool {
    if !std::env::args().any(|arg| arg == "--quickclipper-startup") {
        return false;
    }
    load_settings()
        .map(|settings| settings.start_hidden_in_tray)
        .unwrap_or(true)
}

/// Runs in the running instance when QuickClipper is launched again.
#[cfg(not(target_os = "macos"))]
fn second_instance_launched(app: &tauri::AppHandle, args: Vec<String>) {
    if !args.iter().any(|arg| arg == "--quickclipper-startup") {
        show_main_window(app);
    }
}

/// Locks a file in the app folder for as long as this process runs. Taking
/// the lock is atomic, so of two copies started in the same moment at login
/// only one gets it, and the kernel releases it when the process exits or
/// crashes. (On macOS the single-instance plugin claims its socket
/// asynchronously, so both copies can get past it.) Opening the running app
/// from Finder reaches it as RunEvent::Reopen, not as a second process.
#[cfg(target_os = "macos")]
fn claim_single_instance() -> bool {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let lock = app_root().and_then(|root| {
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(root.join("instance.lock"))
            .map_err(|error| error.to_string())
    });
    let Ok(lock) = lock else {
        // Running twice is better than not running at all.
        return true;
    };
    if unsafe { flock(lock.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        return false;
    }
    // Keep the file, and so the lock, open until the process exits.
    std::mem::forget(lock);
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
#[cfg(test)]
mod canvas_acceptance_tests;

#[cfg(test)]
mod export_capture_tests;


pub fn run() {
    // A second copy (for example one started by a login item and another by
    // "Open at login") would register the hotkeys again, so both would react
    // to every press. The second copy exits instead.
    #[cfg(target_os = "macos")]
    if !claim_single_instance() {
        return;
    }
    let builder = tauri::Builder::default();
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        second_instance_launched(app, args)
    }));
    builder
        .manage(PreviewJobs::default())
        .manage(AppState {
            recording: Mutex::new(None),
            exports: ExportJobs::default(),
            #[cfg(target_os = "macos")]
            region_selection: Mutex::new(None),
        })
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(AUTOSTART_NAME)
                .args(["--quickclipper-startup"])
                .build(),
        )
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            #[cfg(windows)]
            app.manage(recording_picker::PickerState::default());
            app.manage(hotkeys::Hotkeys::default());
            let shortcuts = load_settings().unwrap_or_default();
            hotkeys::configure(app.handle(), &shortcuts, None::<fn() -> Result<(), String>>)?;
            create_tray(app)?;
            prune_preview_cache();
            // On macOS QuickClipper is a menu-bar app: no Dock icon, and it
            // keeps running (with its hotkeys) when its window is closed.
            // Accessory apps are also the only ones macOS lets draw the
            // selector and overlay over another app's full-screen Space.
            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                app.set_menu(background_app_menu(app)?)?;
                app.on_menu_event(|app, event| {
                    if event.id() == HIDE_TO_MENU_BAR_ID {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.hide();
                        }
                    }
                });
                // Accessory apps are not brought forward at launch.
                if !should_start_hidden_in_tray() {
                    show_main_window(app.handle());
                }
            }
            if should_start_hidden_in_tray() {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_settings,
            save_settings,
            hotkeys::hotkey_status,
            set_start_at_login,
            open_video_dialog,
            open_video_path,
            preview::begin_preview,
            prepare_preview_cache,
            prepare_playback_source,
            extract_exact_frame,
            choose_export_path,
            choose_save_folder,
            choose_ffmpeg_path,
            list_audio_devices,
            generate_waveform,
            open_region_selector,
            finish_region_selection,
            export_clip,
            begin_export,
            cancel_export,
            copy_video_frame,
            benchmark_encoders,
            #[cfg(windows)]
            recording_picker::open_recording_picker,
            #[cfg(windows)]
            recording_picker::finish_recording_picker,
            #[cfg(windows)]
            recording_sources,
            #[cfg(windows)]
            recording_preview,
            recovery::interrupted_recordings,
            recovery::recover_recording,
            recovery::discard_recording,
            start_recording,
            recording_ended,
            stop_recording,
            reset_recording,
            hide_for_capture,
            focus_main_window,
            copy_file_to_clipboard,
            reveal_path
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    let _ = window.hide();
                    api.prevent_close();
                }
            }
            #[cfg(target_os = "macos")]
            if let WindowEvent::Destroyed = event {
                // A selector closed without a selection (for example with
                // Cmd+W) cancels the pending selection.
                if window.label().starts_with(REGION_SELECTOR_LABEL) {
                    deliver_region_selection(&window.state::<AppState>(), window.label(), None);
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Clicking the Dock icon brings back a window hidden to the tray.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { has_visible_windows: false, .. } = event {
                show_main_window(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_preserves_peaks_across_every_pipe_split_and_final_partial_peak() {
        let samples = [0.3_f32, -1.2, 1.4, -0.1, -0.8, -0.4, 0.7, 0.2];
        let pcm: Vec<u8> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
        for split in 0..=pcm.len() {
            let (first, second) = pcm.split_at(split);
            let peaks = read_waveform_peaks(first.chain(second), 3).unwrap();
            assert_eq!(peaks.minimums, [-1.0, -0.8, 0.0], "split at {split}");
            assert_eq!(peaks.maximums, [1.0, 0.0, 0.7], "split at {split}");
        }
    }

    #[test]
    fn waveform_has_no_extra_peak_for_empty_or_exactly_aligned_reads() {
        let empty = read_waveform_peaks(std::io::empty(), 1).unwrap();
        assert!(empty.minimums.is_empty() && empty.maximums.is_empty());
        let pcm = vec![0u8; 64 * 1024];
        let silence = read_waveform_peaks(pcm.as_slice(), 16_384).unwrap();
        assert_eq!(silence.minimums, [0.0]);
        assert_eq!(silence.maximums, [0.0]);
    }

    #[test]
    fn determine_audio_kbps_matches_profiles() {
        let mut settings = AppSettings::default();
        settings.size_cap_enabled = false;

        settings.audio_quality = "optimized".to_string();
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 320);

        settings.audio_quality = "best".to_string();
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 320);

        settings.audio_quality = "standard".to_string();
        settings.best_audio = true;
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 160);

        settings.audio_quality = "legacy-value".to_string();
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 320);

        settings.best_audio = false;
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 160);

        assert_eq!(determine_audio_kbps(&settings, 10.0, false), 0);

        // Size cap allocates 320kbps first for optimized if budget allows
        settings.size_cap_enabled = true;
        settings.max_megabytes = 10.0;
        settings.audio_quality = "optimized".to_string();
        assert_eq!(determine_audio_kbps(&settings, 10.0, true), 320);
    }

    #[test]
    fn app_settings_deserializes_missing_audio_quality() {
        let json = r#"{"saveFolder":"C:\\","ffmpegPath":"ffmpeg","frameRate":30,"maxMegabytes":10.0,"sizeCapEnabled":true,"qualityTargetKbps":10000,"exportEncoderKey":"x264-medium","exportBitrateScale":1.0,"audioGainDb":0.0,"unsupportedEncoderKeys":[],"encoderBenchmarks":[],"includeVideo":true,"includeAudio":true,"audioDeviceName":"","startWithWindows":true,"startHiddenInTray":true,"recordHotkey":"Super+Shift+R","resetHotkey":"Super+Shift+4","githubRepositoryUrl":""}"#;
        let settings = parse_settings(json).expect("deserialize AppSettings");
        #[cfg(windows)]
        assert_eq!(settings.picker_hotkey, "Ctrl+Shift+3");
        assert_eq!(settings.audio_quality, "best");
        assert!(settings.best_audio);
        assert_eq!(settings.capture_backend, CaptureBackend::DesktopDuplication);
    }

    #[cfg(windows)]
    #[test]
    fn upgrade_picker_defaults_without_overriding_custom_or_disabled_shortcuts() {
        for json in [r#"{}"#, r#"{"pickerHotkey":"Super+Shift+3"}"#] {
            let settings = parse_settings(json).unwrap();
            assert_eq!(settings.picker_hotkey, "Ctrl+Shift+3");
            assert_eq!(settings.alternate_picker_hotkey, "Win+Shift+3");
        }
        for key in ["", "Alt+Shift+P", "Ctrl+Shift+3"] {
            let json = serde_json::json!({ "pickerHotkey": key }).to_string();
            let settings = parse_settings(&json).unwrap();
            assert_eq!(settings.picker_hotkey, key);
            assert_eq!(settings.alternate_picker_hotkey, "");
        }
        let saved = r#"{"pickerHotkey":"Super+Shift+3","alternatePickerHotkey":""}"#;
        let settings = parse_settings(saved).unwrap();
        assert_eq!(settings.picker_hotkey, "Super+Shift+3");
        assert_eq!(settings.alternate_picker_hotkey, "");
    }

    #[test]
    fn capture_encoders_keep_high_quality_and_disable_reordering() {
        let hardware = capture_encoder_args(true);
        assert!(hardware.iter().any(|arg| arg == "h264_nvenc"));
        assert!(hardware.windows(2).any(|pair| pair == ["-qp", "17"]));
        assert!(hardware.windows(2).any(|pair| pair == ["-bf", "0"]));
        assert!(!hardware.iter().any(|arg| arg == "-pix_fmt"));
        assert!(capture_encoder_args(false).iter().any(|arg| arg == "libx264"));
    }

    #[cfg(windows)]
    #[test]
    fn stale_application_never_falls_back_to_desktop_capture() {
        let request: RecordingRequest = serde_json::from_value(serde_json::json!({
            "x": 0, "y": 0, "width": 800, "height": 600,
            "hwnd": 1, "pid": 0, "settings": {}
        })).unwrap();
        for hardware in [true, false] {
            assert!(recording_input_args(&request, 800, 600, hardware)
                .unwrap_err().contains("selected window"));
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires ffplay, gfxcapture, NVENC and an interactive desktop"]
    fn record_selected_application_with_audio() {
        let title = format!("QuickClipper-{}", Uuid::new_v4());
        let mut player = Command::new("ffplay")
            .args(["-v", "error", "-window_title", &title, "-autoexit",
                "-f", "lavfi", "-i", "testsrc2=size=800x480:rate=30:duration=12"])
            .spawn().unwrap();
        let start = Instant::now();
        let selected = loop {
            let item = serde_json::to_value(sources::sources()).unwrap()
                .as_array().unwrap().iter().find(|s| s["title"] == title).cloned();
            if item.is_some() || start.elapsed() > Duration::from_secs(4) {
                break item;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let mut source = selected.expect("test window did not appear");
        let mut settings = AppSettings::default();
        settings.ffmpeg_path = std::env::var("QUICKCLIPPER_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        source["settings"] = serde_json::to_value(&settings).unwrap();
        let request: RecordingRequest = serde_json::from_value(source.clone()).unwrap();
        let picture = sources::preview(request.hwnd, request.pid, serde_json::from_value(source).unwrap());
        assert!(picture.is_some());
        let recording = start_capture(&request).unwrap();
        let hardware = recording.nvenc;
        thread::sleep(Duration::from_secs(2));
        let _ = player.kill();
        let _ = player.wait();
        let info = stop_recording_sync(recording, settings).unwrap();
        let path = PathBuf::from(&info.path);
        let streams = hidden_command("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
            .arg(&path).output().unwrap();
        let _ = fs::remove_file(path);
        assert!(hardware);
        assert_eq!((info.width, info.height), (800, 480));
        assert!(info.duration_seconds > 1.5);
        let codecs = String::from_utf8_lossy(&streams.stdout);
        assert!(codecs.contains("h264") && codecs.contains("aac"), "{codecs}");
    }

    #[test]
    fn desktop_duplication_uses_physical_display_coordinates() {
        let displays = [
            CaptureDisplay {
                output_idx: 0,
                left: 0,
                top: 0,
                right: 3440,
                bottom: 1440,
            },
            CaptureDisplay {
                output_idx: 1,
                left: 349,
                top: 1440,
                right: 2909,
                bottom: 2880,
            },
        ];
        assert_eq!(
            select_desktop_duplication_display(400, 1500, 1174, 1114, &displays).unwrap(),
            (1, 51, 60)
        );
        assert_eq!(
            select_desktop_duplication_display(100, 200, 640, 360, &displays).unwrap(),
            (0, 100, 200)
        );
        assert!(select_desktop_duplication_display(100, 1300, 640, 360, &displays).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an interactive Windows graphics device"]
    fn desktop_duplication_lists_live_outputs() {
        let displays = desktop_duplication_displays().unwrap();
        eprintln!("DXGI capture outputs: {displays:?}");
        assert!(!displays.is_empty());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "captures the interactive Windows desktop with FFmpeg"]
    fn desktop_duplication_records_live_region() {
        let display = desktop_duplication_displays().unwrap()[0];
        let folder = tempfile::tempdir().unwrap();
        let video = folder.path().join("capture.mp4");
        let mut settings = AppSettings::default();
        settings.ffmpeg_path = std::env::var("QUICKCLIPPER_TEST_FFMPEG")
            .unwrap_or_else(|_| "ffmpeg".to_string());
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x: display.left + 20,
            y: display.top + 20,
            width: 320,
            height: 180,
            settings: settings.clone(),
        };
        let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into()];
        args.extend(recording_input_args(&request, 320, 180, false).unwrap());
        args.extend([
            "-t".into(),
            "1".into(),
            "-an".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            video.to_string_lossy().to_string(),
        ]);
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        run_command(&settings.ffmpeg_path, &refs, "Desktop Duplication test failed").unwrap();
        let info = probe_video_file(&settings, &video, &video).unwrap().unwrap();
        assert_eq!((info.width, info.height), (320, 180));
        assert!(info.duration_seconds >= 0.9);
    }

    /// Where each burst of sound in a recording starts. The threshold sits a
    /// little under the loudest sample, so it works at any system volume.
    #[cfg(windows)]
    fn sound_onsets(path: &Path) -> Vec<f64> {
        let run = |filter: &str| {
            let output = Command::new(resolve_program("ffmpeg"))
                .args(["-hide_banner", "-i"])
                .arg(path)
                .args(["-vn", "-af", filter, "-f", "null", "-"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stderr).to_string()
        };
        let Some(loudest) = run("volumedetect")
            .lines()
            .filter_map(|line| line.split_once("max_volume: "))
            .find_map(|(_, rest)| rest.split_whitespace().next()?.parse::<f64>().ok())
        else {
            return Vec::new();
        };
        run(&format!("silencedetect=noise={}dB:d=0.2", loudest - 8.0))
            .lines()
            .filter_map(|line| line.split_once("silence_end: "))
            .filter_map(|(_, rest)| rest.split_whitespace().next()?.parse().ok())
            .collect()
    }

    /// Plays a clip whose white flash and beep happen at the same instant,
    /// records it through the real start/stop path, and returns how many
    /// milliseconds after each flash its beep lands in the recording.
    #[cfg(windows)]
    fn recorded_sound_after_picture_ms(backend: CaptureBackend, width: u32, height: u32) -> Vec<f64> {
        let folder = tempfile::tempdir().unwrap();
        let stimulus = folder.path().join("stimulus.mp4");
        run_command(
            "ffmpeg",
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=640x360:r=60,drawbox=enable='lt(mod(t,1),0.1)':color=white:t=fill",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='0.2*sin(2*PI*1000*t)*lt(mod(t,1),0.1)':s=48000",
                "-t",
                "30",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                &stimulus.to_string_lossy(),
            ],
            "Could not build the sync stimulus",
        )
        .unwrap();
        let display = desktop_duplication_displays().unwrap()[0];
        let (x, y) = (display.left + 120, display.top + 120);
        let mut player = Command::new(resolve_program("ffplay"))
            .args(["-hide_banner", "-loglevel", "quiet", "-noborder", "-alwaysontop"])
            .args(["-left", &x.to_string(), "-top", &y.to_string()])
            .args(["-x", &width.to_string(), "-y", &height.to_string()])
            .args(["-loop", "0"])
            .arg(&stimulus)
            // Keystrokes meant for other windows would pause or quit the player.
            .env("SDL_WINDOW_NO_ACTIVATION_WHEN_SHOWN", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_secs(2));

        let mut settings = AppSettings::default();
        settings.ffmpeg_path =
            std::env::var("QUICKCLIPPER_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string());
        settings.frame_rate = 60;
        settings.capture_backend = backend;
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x,
            y,
            width,
            height,
            settings: settings.clone(),
        };
        let recording = start_capture(&request);
        thread::sleep(Duration::from_secs(6));
        let info = recording.and_then(|recording| stop_recording_sync(recording, settings));
        let _ = player.kill();
        let _ = player.wait();
        let info = info.unwrap();

        let analyse = |filter_flag: &str, filter: &str, skip: &str| {
            Command::new(resolve_program("ffmpeg"))
                .args(["-hide_banner", "-i", &info.path, skip, filter_flag, filter, "-f", "null", "-"])
                .output()
                .unwrap()
        };
        let levels = analyse(
            "-vf",
            "signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-",
            "-an",
        );
        let mut frames: Vec<(f64, f64)> = Vec::new();
        let mut time = 0.0;
        for line in String::from_utf8_lossy(&levels.stdout).lines() {
            if let Some((_, value)) = line.split_once("pts_time:") {
                time = value.trim().parse().unwrap();
            } else if let Some((_, value)) = line.split_once("YAVG=") {
                frames.push((time, value.trim().parse().unwrap()));
            }
        }
        let beeps = sound_onsets(Path::new(&info.path));
        // Before any check can fail, so the recording never stays behind.
        let _ = fs::remove_file(&info.path);
        let brightest = frames.iter().map(|frame| frame.1).fold(f64::MIN, f64::max);
        let darkest = frames.iter().map(|frame| frame.1).fold(f64::MAX, f64::min);
        assert!(brightest - darkest > 40.0, "the flashing clip was not on screen");
        let threshold = (brightest + darkest) / 2.0;

        // The end of the file also ends a silence; it is not a beep.
        let usable_until = info.duration_seconds - 0.4;
        frames
            .windows(2)
            .filter(|pair| pair[0].1 <= threshold && pair[1].1 > threshold)
            .map(|pair| pair[1].0)
            .filter(|flash| *flash < usable_until)
            .filter_map(|flash| {
                beeps
                    .iter()
                    .filter(|beep| **beep < usable_until + 0.2)
                    .map(|beep| (beep - flash) * 1000.0)
                    .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            })
            .collect()
    }

    #[cfg(windows)]
    fn assert_sound_matches_picture(backend: CaptureBackend, width: u32, height: u32) {
        let mut offsets = recorded_sound_after_picture_ms(backend, width, height);
        println!("sound after picture, ms: {offsets:?}");
        assert!(offsets.len() >= 3, "too few flashes recorded: {offsets:?}");
        offsets.sort_by(f64::total_cmp);
        let median = offsets[offsets.len() / 2];
        // The player itself is only accurate to a couple of frames.
        assert!(median.abs() < 60.0, "sound is {median} ms after the picture");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "plays a flashing, beeping clip with ffplay and records the live desktop"]
    fn recorded_sound_lines_up_with_the_picture() {
        assert_sound_matches_picture(CaptureBackend::DesktopDuplication, 640, 360);
    }

    /// A big region is slower to encode, which must not shift the sound.
    #[cfg(windows)]
    #[test]
    #[ignore = "plays a flashing, beeping clip with ffplay and records the live desktop"]
    fn recorded_sound_lines_up_with_the_picture_in_a_large_region() {
        assert_sound_matches_picture(CaptureBackend::DesktopDuplication, 2240, 1260);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "plays a flashing, beeping clip with ffplay and records the live desktop"]
    fn recorded_sound_lines_up_with_the_picture_with_gdi_capture() {
        assert_sound_matches_picture(CaptureBackend::Gdi, 640, 360);
    }

    /// A small always-on-top square that never takes focus. It turns white on
    /// "w" and black on anything else, and answers "ok" once it has repainted.
    #[cfg(windows)]
    const FLASH_SQUARE_SCRIPT: &str = r#"param([int]$X, [int]$Y, [int]$Size)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System.Windows.Forms;
public class QuietForm : Form {
  protected override bool ShowWithoutActivation { get { return true; } }
  protected override CreateParams CreateParams { get { var p = base.CreateParams; p.ExStyle |= 0x08000000 | 0x00000008 | 0x00000020 | 0x00000080; return p; } }
}
'@
$form = New-Object QuietForm
$form.FormBorderStyle = 'None'; $form.StartPosition = 'Manual'; $form.TopMost = $true; $form.ShowInTaskbar = $false
$form.BackColor = [System.Drawing.Color]::Black
$form.Bounds = New-Object System.Drawing.Rectangle($X, $Y, $Size, $Size)
$form.Show(); $form.Refresh()
[Console]::Out.WriteLine('ready'); [Console]::Out.Flush()
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line -or $line -eq 'q') { break }
  if ($line -eq 'w') { $form.BackColor = [System.Drawing.Color]::White } else { $form.BackColor = [System.Drawing.Color]::Black }
  $form.Refresh()
  [Console]::Out.WriteLine('ok'); [Console]::Out.Flush()
}
$form.Close()
"#;

    /// Unlike a media player, this emits its picture and its sound at instants
    /// the test controls: a square turns white and, in the same moment, a tone
    /// is handed to the system mixer with nothing queued ahead of it. Returns
    /// how many milliseconds after each flash its tone lands in the recording.
    #[cfg(windows)]
    fn recorded_tone_after_flash_ms(backend: CaptureBackend, width: u32, height: u32) -> Vec<f64> {
        use std::io::{BufRead, BufReader};
        use windows::Win32::{
            Media::Audio::{
                eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
                MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX,
            },
            System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED},
        };

        let display = desktop_duplication_displays().unwrap()[0];
        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("flash-square.ps1");
        fs::write(&script, FLASH_SQUARE_SCRIPT).unwrap();
        let mut square = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .args([(display.left + 16).to_string(), (display.top + 16).to_string(), "96".to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut to_square = square.stdin.take().unwrap();
        let mut from_square = BufReader::new(square.stdout.take().unwrap());
        // PowerShell may print warnings of its own first.
        let mut wait_for = move |expected: &str| loop {
            let mut answer = String::new();
            if from_square.read_line(&mut answer).unwrap() == 0 || answer.trim() == expected {
                break;
            }
        };
        wait_for("ready");
        let mut paint = |colour: &str| {
            to_square.write_all(colour.as_bytes()).unwrap();
            to_square.write_all(b"\n").unwrap();
            to_square.flush().unwrap();
            wait_for("ok");
        };

        let (audio_client, render, sample_rate, channels) = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
            let mix_format = audio_client.GetMixFormat().unwrap();
            let format = *mix_format;
            let format_bytes = std::slice::from_raw_parts(
                mix_format.cast::<u8>(),
                std::mem::size_of::<WAVEFORMATEX>() + format.cbSize as usize,
            );
            assert_eq!(
                wasapi_pcm_format(&format, format_bytes),
                Some("f32le"),
                "this test writes 32-bit float samples"
            );
            audio_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_format, None)
                .unwrap();
            let render: IAudioRenderClient = audio_client.GetService().unwrap();
            audio_client.Start().unwrap();
            (audio_client, render, format.nSamplesPerSec, format.nChannels as usize)
        };

        let mut settings = AppSettings::default();
        settings.ffmpeg_path =
            std::env::var("QUICKCLIPPER_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string());
        settings.frame_rate = 60;
        settings.capture_backend = backend;
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x: display.left,
            y: display.top,
            width,
            height,
            settings: settings.clone(),
        };
        let recording = start_capture(&request).unwrap();
        thread::sleep(Duration::from_millis(2600));
        let tone_frames = sample_rate / 16;
        let mut queued_ahead = Vec::new();
        let mut paint_ms = Vec::new();
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(650));
            unsafe {
                queued_ahead.push(audio_client.GetCurrentPadding().unwrap());
                let data = render.GetBuffer(tone_frames).unwrap().cast::<f32>();
                for frame in 0..tone_frames as usize {
                    let phase = frame as f32 * 1000.0 / sample_rate as f32;
                    let sample = 0.25 * (phase * std::f32::consts::TAU).sin();
                    for channel in 0..channels {
                        data.add(frame * channels + channel).write(sample);
                    }
                }
                render.ReleaseBuffer(tone_frames, 0).unwrap();
            }
            let sent = Instant::now();
            paint("w");
            paint_ms.push(sent.elapsed().as_secs_f64() * 1000.0);
            thread::sleep(Duration::from_millis(150));
            paint("b");
        }
        thread::sleep(Duration::from_millis(700));
        let info = stop_recording_sync(recording, settings);
        paint("q");
        let _ = square.wait();
        unsafe {
            let _ = audio_client.Stop();
        }
        let info = info.unwrap();
        println!("tone queued behind {queued_ahead:?} frames; square repainted within {paint_ms:.1?} ms");

        let analyse = |filter_flag: &str, filter: &str, skip: &str| {
            Command::new(resolve_program("ffmpeg"))
                .args(["-hide_banner", "-i", &info.path, skip, filter_flag, filter, "-f", "null", "-"])
                .output()
                .unwrap()
        };
        let levels = analyse(
            "-vf",
            "crop=64:64:32:32,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-",
            "-an",
        );
        let mut frames: Vec<(f64, f64)> = Vec::new();
        let mut time = 0.0;
        for line in String::from_utf8_lossy(&levels.stdout).lines() {
            if let Some((_, value)) = line.split_once("pts_time:") {
                time = value.trim().parse().unwrap();
            } else if let Some((_, value)) = line.split_once("YAVG=") {
                frames.push((time, value.trim().parse().unwrap()));
            }
        }
        let tones = sound_onsets(Path::new(&info.path));
        let _ = fs::remove_file(&info.path);
        frames
            .windows(2)
            .filter(|pair| pair[0].1 <= 128.0 && pair[1].1 > 128.0)
            .filter_map(|pair| {
                tones
                    .iter()
                    .map(|tone| (tone - pair[1].0) * 1000.0)
                    .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            })
            .filter(|offset| offset.abs() < 400.0)
            .collect()
    }

    /// Where tones handed to the system mixer at known times after the audio
    /// capture started land in the captured audio, as milliseconds late. The
    /// capture places audio by when the device played it, which is some tens
    /// of milliseconds after it was handed over.
    #[cfg(windows)]
    fn captured_tone_lateness_ms() -> Vec<f64> {
        use windows::Win32::{
            Media::Audio::{
                eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
                MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
            },
            System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED},
        };
        let (audio_client, render, sample_rate, channels) = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
            let mix_format = audio_client.GetMixFormat().unwrap();
            let format = *mix_format;
            audio_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_format, None)
                .unwrap();
            let render: IAudioRenderClient = audio_client.GetService().unwrap();
            audio_client.Start().unwrap();
            (audio_client, render, format.nSamplesPerSec, format.nChannels as usize)
        };
        let dir = tempfile::tempdir().unwrap();
        let mut recording = start_loopback_recording("ffmpeg", dir.path()).unwrap();
        // Long enough for the capture to learn its playout delay.
        thread::sleep(Duration::from_millis(2500));
        recording.lead_sender.take().unwrap().send(0.0).unwrap();
        let tone_frames = sample_rate / 16;
        let mut written_at = Vec::new();
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(600));
            unsafe {
                let data = render.GetBuffer(tone_frames).unwrap().cast::<f32>();
                for frame in 0..tone_frames as usize {
                    let phase = frame as f32 * 1000.0 / sample_rate as f32;
                    let sample = 0.25 * (phase * std::f32::consts::TAU).sin();
                    for channel in 0..channels {
                        data.add(frame * channels + channel).write(sample);
                    }
                }
                written_at.push(recording.started_at.elapsed().as_secs_f64());
                render.ReleaseBuffer(tone_frames, 0).unwrap();
            }
        }
        thread::sleep(Duration::from_millis(600));
        let audio = stop_loopback_recording(Some(recording)).unwrap().unwrap();
        unsafe {
            let _ = audio_client.Stop();
        }
        let tones = sound_onsets(audio.path());
        let _ = fs::remove_file(audio.path());
        written_at
            .iter()
            .filter_map(|written| {
                tones
                    .iter()
                    .map(|tone| (tone - written) * 1000.0)
                    .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            })
            .filter(|late| late.abs() < 300.0)
            .collect()
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "plays short tones and records live system audio"]
    fn captured_audio_is_placed_when_it_was_played() {
        let mut late = captured_tone_lateness_ms();
        println!("tone later than written, ms: {late:.1?}");
        assert!(late.len() >= 4, "too few tones captured: {late:?}");
        late.sort_by(f64::total_cmp);
        let median = late[late.len() / 2];
        // Never before it was written, and no later than a slow output device.
        assert!((0.0..120.0).contains(&median), "tones are {median} ms late");
        // Where the capture happened to start must not move the audio around.
        let spread = late[late.len() - 1] - late[0];
        assert!(spread < 25.0, "tones are placed {spread} ms apart");
    }

    #[cfg(windows)]
    fn assert_tone_matches_flash(backend: CaptureBackend, width: u32, height: u32) {
        let mut offsets = recorded_tone_after_flash_ms(backend, width, height);
        println!("tone after flash, ms: {offsets:.1?}");
        assert!(offsets.len() >= 4, "too few flashes recorded: {offsets:?}");
        offsets.sort_by(f64::total_cmp);
        let median = offsets[offsets.len() / 2];
        // The square reaches the screen a frame or two after it is painted and
        // the tone reaches the speakers a few tens of ms after it is written,
        // so a faithful recording reads slightly positive.
        assert!(median.abs() < 45.0, "the tone is {median} ms after the flash");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "flashes a small square, plays short tones and records the live desktop"]
    fn recorded_tone_lines_up_with_a_flash() {
        assert_tone_matches_flash(CaptureBackend::DesktopDuplication, 640, 360);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "flashes a small square, plays short tones and records the live desktop"]
    fn recorded_tone_lines_up_with_a_flash_in_a_large_region() {
        assert_tone_matches_flash(CaptureBackend::DesktopDuplication, 2240, 1260);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "flashes a small square, plays short tones and records the live desktop"]
    fn recorded_tone_lines_up_with_a_flash_with_gdi_capture() {
        assert_tone_matches_flash(CaptureBackend::Gdi, 640, 360);
    }

    /// Stopped before the recorder has printed enough progress to settle where
    /// the video starts, the audio must still be placed and kept.
    #[cfg(windows)]
    #[test]
    #[ignore = "records the live desktop and system audio"]
    fn a_recording_stopped_right_away_keeps_its_audio() {
        let display = desktop_duplication_displays().unwrap()[0];
        let mut settings = AppSettings::default();
        settings.ffmpeg_path =
            std::env::var("QUICKCLIPPER_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string());
        settings.frame_rate = 60;
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x: display.left + 20,
            y: display.top + 20,
            width: 320,
            height: 180,
            settings: settings.clone(),
        };
        let recording = start_capture(&request).unwrap();
        thread::sleep(Duration::from_millis(150));
        let info = stop_recording_sync(recording, settings).unwrap();
        let streams = Command::new(resolve_program("ffprobe"))
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(&info.path)
            .output()
            .unwrap();
        let _ = fs::remove_file(&info.path);
        let streams = String::from_utf8_lossy(&streams.stdout).to_string();
        assert!(streams.contains("video") && streams.contains("audio"), "streams: {streams}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "records live system audio through WASAPI and FFmpeg"]
    fn loopback_audio_is_encoded_while_recording_and_muxed_by_stream_copy() {
        let probe = |path: &Path| {
            let output = Command::new(resolve_program("ffprobe"))
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_name,nb_frames:format=duration",
                    "-of",
                    "default=noprint_wrappers=1",
                ])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        let duration = |text: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix("duration="))
                .and_then(|value| value.trim().parse::<f64>().ok())
                .unwrap()
        };
        let folder = tempfile::tempdir().unwrap();
        let take = recovery::Take::create(folder.path()).unwrap();
        let video = take.video();
        run_command(
            "ffmpeg",
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=30:duration=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                &video.to_string_lossy(),
            ],
            "Video fixture failed",
        )
        .unwrap();

        // As in spawn_recording: the audio runs first, then learns its lead.
        let mut recording = start_loopback_recording("ffmpeg", &take.folder).unwrap();
        thread::sleep(Duration::from_millis(150));
        let lead = recording.started_at.elapsed().as_secs_f64();
        recording.lead_sender.take().unwrap().send(lead).unwrap();
        thread::sleep(Duration::from_millis(2500));
        let captured = recording.started_at.elapsed().as_secs_f64();
        let audio = stop_loopback_recording(Some(recording)).unwrap().unwrap();
        assert!(matches!(audio, LoopbackAudio::Aac(_)), "audio was not encoded while recording");
        let audio_path = audio.path().to_path_buf();
        let audio_seconds = duration(&probe(&audio_path));
        assert!(
            (audio_seconds - (captured - lead)).abs() < 0.25,
            "audio lasts {audio_seconds:.3}s, expected about {:.3}s",
            captured - lead
        );

        let info = take.publish(&AppSettings::default(), Some(&audio), lead, false).unwrap();
        let muxed = probe(Path::new(&info.path));
        assert!(muxed.contains("codec_name=h264") && muxed.contains("codec_name=aac"), "{muxed}");
        assert!(muxed.contains("nb_frames=60"), "video frames were lost: {muxed}");
        assert!((duration(&muxed) - 2.0).abs() < 0.1, "{muxed}");
        assert!(!audio_path.exists(), "temporary audio was left behind");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn region_selection_ignores_windows_from_earlier_selections() {
        let state = AppState {
            recording: Mutex::new(None),
            exports: ExportJobs::default(),
            region_selection: Mutex::new(None),
        };
        let (sender, receiver) = mpsc::channel();
        *state.region_selection.lock().unwrap() = Some((2, sender));
        let region = || Some(RecordingRegion { x: 1, y: 2, width: 30, height: 40 });

        deliver_region_selection(&state, "region-selector-1-0", region());
        assert!(receiver.try_recv().is_err());
        assert!(state.region_selection.lock().unwrap().is_some());

        deliver_region_selection(&state, "region-selector-2-1", region());
        let delivered = receiver.try_recv().unwrap().unwrap();
        assert_eq!((delivered.x, delivered.y, delivered.width, delivered.height), (1, 2, 30, 40));
        assert!(state.region_selection.lock().unwrap().is_none());
    }

    #[test]
    fn login_agent_is_marked_interactive_once() {
        // As the autostart plugin writes it.
        let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n  <dict>\n  <key>Label</key>\n  <string>QuickClipper</string>\n  <key>ProgramArguments</key>\n  <array><string>/Applications/QuickClipper.app/Contents/MacOS/quickclipper</string><string>--quickclipper-startup</string></array>\n  <key>RunAtLoad</key>\n  <true/>\n  </dict>\n</plist>";
        let marked = with_interactive_process_type(plist).unwrap();
        assert!(marked.contains("<true/>\n  <key>ProcessType</key>\n  <string>Interactive</string>\n  </dict>\n</plist>"));
        assert!(marked.contains("<string>--quickclipper-startup</string>"));
        assert_eq!(with_interactive_process_type(&marked), None);
        assert_eq!(with_interactive_process_type("<plist></plist>"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn avfoundation_start_is_read_from_the_input_summary() {
        let stderr = "Input #0, avfoundation, from 'Capture screen 0:none':\n  Duration: N/A, start: 1146052.732084, bitrate: N/A\n  Stream #0:0: Video: rawvideo";
        assert_eq!(avfoundation_start_seconds(stderr), Some(1146052.732084));
        assert_eq!(avfoundation_start_seconds("Input #0, lavfi, from 'x':\n  Duration: N/A, start: 1.0"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "captures the interactive macOS desktop with FFmpeg"]
    fn avfoundation_records_live_region() {
        let screens = macos_capture_screens().unwrap();
        eprintln!(
            "capture screens: {:?}",
            screens
                .iter()
                .map(|screen| (screen.bounds, screen.scale, screen.pixel_width, screen.pixel_height))
                .collect::<Vec<_>>()
        );
        let screen = &screens[0];
        let folder = tempfile::tempdir().unwrap();
        let video = folder.path().join("capture.mp4");
        let mut settings = AppSettings::default();
        settings.ffmpeg_path = std::env::var("QUICKCLIPPER_TEST_FFMPEG")
            .unwrap_or_else(|_| "ffmpeg".to_string());
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x: screen.bounds.left + 20,
            y: screen.bounds.top + 20,
            width: 320,
            height: 180,
            settings: settings.clone(),
        };
        let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into()];
        args.extend(recording_input_args(&request, 320, 180, false).unwrap());
        args.extend([
            "-t".into(),
            "1".into(),
            "-an".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            video.to_string_lossy().to_string(),
        ]);
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        run_command(&settings.ffmpeg_path, &refs, "AVFoundation test failed").unwrap();
        let info = probe_video_file(&settings, &video, &video).unwrap().unwrap();
        let expected = (
            make_even((320.0 * screen.scale).round() as u32),
            make_even((180.0 * screen.scale).round() as u32),
        );
        assert_eq!((info.width, info.height), expected);
        assert!(info.duration_seconds >= 0.9);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "records live system audio through ScreenCaptureKit"]
    fn screencapturekit_records_system_audio() {
        let dir = tempfile::tempdir().unwrap();
        let recording = start_loopback_recording("ffmpeg", dir.path()).unwrap();
        let mut sound = Command::new("afplay")
            .arg("/System/Library/Sounds/Glass.aiff")
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_secs(2));
        let _ = sound.wait();
        let audio = stop_loopback_recording(Some(recording)).unwrap().unwrap();
        let path = audio.path().to_path_buf();
        let output = Command::new(resolve_program("ffprobe"))
            .args(["-v", "error", "-show_entries", "stream=codec_name,sample_rate,channels:format=duration", "-of", "default=noprint_wrappers=1"])
            .arg(&path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        eprintln!("{text}");
        let samples: Vec<f32> = fs::read(&path).unwrap()[58..]
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect();
        let peak = samples.iter().fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        let _ = fs::remove_file(&path);
        eprintln!("peak {peak}");
        assert!(text.contains("codec_name=pcm_f32le"));
        assert!(text.contains("sample_rate=48000"));
        let duration: f64 = text
            .lines()
            .find_map(|line| line.strip_prefix("duration="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(duration >= 1.9, "duration {duration}");
        assert!(peak > 0.001, "captured audio was silent");
    }

    #[test]
    fn wav_profiles_match_the_quality_selection() {
        let mut settings = AppSettings::default();
        settings.size_cap_enabled = false;

        settings.audio_quality = "best".to_string();
        let best = choose_audio_wav_profile(&settings, 60.0);
        assert_eq!((best.codec, best.sample_rate, best.channels), ("pcm_s24le", 48_000, 2));

        settings.audio_quality = "optimized".to_string();
        let optimized = choose_audio_wav_profile(&settings, 60.0);
        assert_eq!(
            (optimized.codec, optimized.sample_rate, optimized.channels),
            ("pcm_s16le", 48_000, 2)
        );

        settings.audio_quality = "standard".to_string();
        let standard = choose_audio_wav_profile(&settings, 60.0);
        assert_eq!(
            (standard.codec, standard.sample_rate, standard.channels),
            ("pcm_s16le", 44_100, 2)
        );
    }

    #[test]
    fn recording_progress_lines_give_frames_and_time() {
        let line = "frame=   12 fps=0.0 q=12.0 size=       0KiB time=00:00:00.21 bitrate=   1.8kbits/s speed=N/A elapsed=0:00:00.47";
        assert_eq!(parse_recording_progress(line), Some((12, 0.21)));
        assert_eq!(
            parse_recording_progress("frame= 7200 fps= 60 q=12.0 size=1KiB time=01:02:03.50 bitrate=1kbits/s"),
            Some((7200, 3723.5))
        );
        assert_eq!(parse_recording_progress("frame=    0 fps=0.0 q=0.0 size=0KiB time=N/A bitrate=N/A"), None);
        assert_eq!(parse_recording_progress("frame=    1 fps=0.0 q=0.0 size=0KiB time=-00:00:00.02 bitrate=N/A"), None);
        assert_eq!(parse_recording_progress("Press [q] to stop, [?] for help"), None);
    }

    /// Hands out stderr the way a running FFmpeg does: in pieces, over time.
    struct TimedLog(std::collections::VecDeque<(Instant, Vec<u8>)>);

    impl Read for TimedLog {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some((at, bytes)) = self.0.pop_front() else {
                return Ok(0);
            };
            thread::sleep(at.saturating_duration_since(Instant::now()));
            buffer[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    #[test]
    fn recording_log_finds_the_first_frame_and_keeps_the_text() {
        let launched = Instant::now();
        let first_frame = launched + Duration::from_millis(260);
        let piece = |after_ms: u64, text: &str| {
            (launched + Duration::from_millis(after_ms), text.as_bytes().to_vec())
        };
        // Progress lines end in a carriage return and may be split across reads.
        // Each is printed later than the time it reports: 30 ms later, except
        // one that is only 10 ms late and so gives the closest estimate.
        let mut pieces = vec![
            piece(40, "Input #0, lavfi, from 'x':\r\nPress [q] to stop, [?] for help\r\n"),
            piece(270, "frame=    1 fps=0.0 q=12.0 size=0KiB ti"),
            piece(290, "me=00:00:00.00 bitrate=N/A\r"),
        ];
        for index in 1..FIRST_FRAME_PROGRESS_LINES as u64 {
            let written_ms = index * 20;
            let delay_ms = if index == 7 { 10 } else { 30 };
            pieces.push(piece(
                260 + written_ms + delay_ms,
                &format!(
                    "frame={:5} fps=0.0 q=12.0 size=0KiB time=00:00:00.{:02} bitrate=N/A\r",
                    index + 1,
                    written_ms / 10
                ),
            ));
        }
        // Printed after the estimate is settled, so it must change nothing.
        let settled_ms = 260 + FIRST_FRAME_PROGRESS_LINES as u64 * 20 + 40;
        pieces.push(piece(
            settled_ms,
            "frame=  900 fps= 60 q=12.0 size=0KiB time=00:00:09.00 bitrate=N/A\r",
        ));
        pieces.push(piece(settled_ms + 10, "[out#0/mp4] video:10KiB\r\n"));
        let log = TimedLog(pieces.into_iter().collect());
        let (sender, receiver) = mpsc::channel();
        let output = watch_recording_log(log, move |first_frame_at| {
            sender.send(first_frame_at).unwrap();
        })
        .finish();

        let reported = receiver.recv().unwrap().expect("a first-frame time");
        assert!(receiver.try_recv().is_err(), "the first frame is reported once");
        assert_eq!(output.first_frame_at, Some(reported));
        // The closest estimate is 10 ms late; sleeping can only add to that.
        let late_by = reported.saturating_duration_since(first_frame);
        assert!(reported >= first_frame && late_by < Duration::from_millis(200), "late by {late_by:?}");
        assert!(output.text.starts_with("Input #0, lavfi"));
        assert!(output.text.ends_with("video:10KiB\r\n"));

        let audio_started_at = launched - Duration::from_millis(100);
        let lead = audio_lead_from_first_frame(Some(reported), audio_started_at, 0.1);
        assert!((0.36..0.56).contains(&lead), "lead {lead}");
        assert_eq!(audio_lead_from_first_frame(None, audio_started_at, 0.1), 0.1);
    }

    #[test]
    fn playout_delay_is_the_median_within_trusted_bounds() {
        let delays = |values: &[f64]| values.iter().copied().collect::<std::collections::VecDeque<_>>();
        assert_eq!(typical_playout_delay(&delays(&[])), 0.0);
        // One packet read late does not move the result.
        assert_eq!(typical_playout_delay(&delays(&[0.044, 0.046, 0.045, -0.2, 0.045])), 0.045);
        assert_eq!(typical_playout_delay(&delays(&[-0.01, -0.02, -0.015])), 0.0);
        assert_eq!(typical_playout_delay(&delays(&[0.4, 0.5, 0.45])), MAX_PLAYOUT_DELAY_SECONDS);
        assert_eq!(typical_playout_delay(&delays(&[f64::NAN, 0.03])), 0.03);
    }

    #[test]
    fn recording_log_without_progress_still_reports_once() {
        let (sender, receiver) = mpsc::channel();
        let output = watch_recording_log(&b"Unknown filter 'ddagrab'\n"[..], move |first_frame_at| {
            sender.send(first_frame_at).unwrap();
        })
        .finish();
        assert_eq!(receiver.recv().unwrap(), None);
        assert!(receiver.try_recv().is_err());
        assert_eq!(output.text, "Unknown filter 'ddagrab'\n");
    }

    #[test]
    fn recording_log_notes_the_first_written_frame() {
        let saw_frame = |text: &'static str| {
            let log = watch_recording_log(text.as_bytes(), |_| {});
            let saw_frame = log.saw_frame.clone();
            log.finish();
            saw_frame.load(Ordering::SeqCst)
        };
        assert!(!saw_frame("frame=    0 fps=0.0 q=0.0 size=0KiB time=N/A bitrate=N/A\r"));
        assert!(saw_frame(
            "frame=    0 fps=0.0 q=0.0 size=0KiB time=N/A\rframe=    3 fps=0.0 q=12.0 size=0KiB time=00:00:00.05 bitrate=7.5kbits/s\r"
        ));
    }

    /// A stand-in recorder that runs for about `seconds` and, like FFmpeg
    /// waiting for its first frame, never reads what it is sent.
    fn unresponsive_recorder(seconds: u32) -> Child {
        #[cfg(windows)]
        let mut command = {
            let mut command = hidden_command("ping");
            command.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sleep");
            command.arg(seconds.to_string());
            command
        };
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn stopping_a_recording_with_no_frames_fails_instead_of_waiting_forever() {
        let folder = tempfile::tempdir().unwrap();
        let take = recovery::Take::create(folder.path()).unwrap();
        let path = take.video();
        fs::write(&path, b"").unwrap();
        let mut child = unresponsive_recorder(120);
        let log = watch_recording_log(child.stderr.take().unwrap(), |_| {});
        let recording = ActiveRecording {
            nvenc: false,
            child,
            overlay_child: None,
            audio: None,
            audio_lead_seconds: 0.0,
            log: Some(log),
            take,
        };
        let asked_at = Instant::now();
        let stopped = stop_recording_sync(recording, AppSettings::default());
        let error = stopped.err().expect("an empty recording was reported as stopped");
        assert!(error.contains("Nothing was recorded"), "{error}");
        assert!(asked_at.elapsed() < EMPTY_RECORDER_QUIT_GRACE + Duration::from_secs(10));
        assert!(!path.exists(), "the empty recording was left behind");
    }

    /// Restarting a recording throws the running take away without waiting
    /// for FFmpeg to finish its file.
    #[cfg(windows)]
    #[test]
    #[ignore = "records the live desktop and system audio"]
    fn a_discarded_recording_leaves_nothing_behind() {
        let display = desktop_duplication_displays().unwrap()[0];
        let mut settings = AppSettings::default();
        settings.ffmpeg_path =
            std::env::var("QUICKCLIPPER_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string());
        let request = RecordingRequest {
            full_screen: false,
            hwnd: 0,
            pid: 0,
            x: display.left + 20,
            y: display.top + 20,
            width: 320,
            height: 180,
            settings,
        };
        let mut recording = start_capture(&request).unwrap();
        thread::sleep(Duration::from_secs(1));
        terminate_active_recording(&mut recording);
        assert!(recording.child.try_wait().unwrap().is_some(), "FFmpeg is still running");
        assert!(!recording.take.video().exists(), "the discarded recording was left behind");
    }

    #[test]
    fn a_recorder_that_recorded_nothing_is_ended_after_the_grace() {
        let mut recorder = unresponsive_recorder(60);
        let asked_at = Instant::now();
        let exit = wait_for_recorder_exit(&mut recorder, || false, Duration::from_millis(300));
        assert!(exit.unwrap().is_none(), "the recorder was not ended");
        assert!(asked_at.elapsed() >= Duration::from_millis(300));
        assert!(asked_at.elapsed() < Duration::from_secs(10));
        assert!(recorder.try_wait().unwrap().is_some(), "the recorder is still running");
    }

    #[test]
    fn a_recorder_that_starts_recording_during_the_grace_is_left_to_finish() {
        let mut recorder = unresponsive_recorder(2);
        let asked_at = Instant::now();
        // The first frame arrives after the request to stop, within the grace.
        let has_recorded = || asked_at.elapsed() >= Duration::from_millis(100);
        let exit = wait_for_recorder_exit(&mut recorder, has_recorded, Duration::from_millis(300));
        let status = exit.unwrap().expect("a recorder with frames was ended");
        assert!(status.success(), "the recorder did not finish on its own: {status}");
        assert!(asked_at.elapsed() >= Duration::from_secs(1));
    }

    #[test]
    fn a_recorder_that_quits_when_asked_is_not_ended() {
        let mut recorder = unresponsive_recorder(0);
        let exit = wait_for_recorder_exit(&mut recorder, || false, Duration::from_secs(30));
        assert!(exit.unwrap().is_some());
    }

    #[test]
    fn capture_packet_alignment_preserves_device_timeline() {
        assert_eq!(
            capture_packet_alignment(Some(1_000), 1_100, 50, true),
            (100, 0, Some(1_150))
        );
        assert_eq!(
            capture_packet_alignment(Some(1_000), 950, 100, true),
            (0, 50, Some(1_050))
        );
        assert_eq!(
            capture_packet_alignment(Some(1_000), 0, 50, false),
            (0, 0, Some(1_050))
        );
        assert_eq!(
            capture_packet_alignment(None, 168_000, 480, true),
            (0, 0, Some(168_480))
        );
        assert_eq!(
            capture_packet_alignment(None, 0, 480, false),
            (0, 0, None)
        );
    }

    #[test]
    fn supported_video_path_checks_extensions_case_insensitively() {
        assert!(is_supported_video_path(Path::new("clip.mp4")));
        assert!(is_supported_video_path(Path::new("C:\\Videos\\CLIP.MOV")));
        assert!(is_supported_video_path(Path::new("/tmp/capture.Mkv")));
        assert!(is_supported_video_path(Path::new("anim.gif")));
        assert!(!is_supported_video_path(Path::new("notes.txt")));
        assert!(!is_supported_video_path(Path::new("photo.png")));
        assert!(!is_supported_video_path(Path::new("audio.mp3")));
        assert!(!is_supported_video_path(Path::new("noextension")));
        assert!(!is_supported_video_path(Path::new(".mp4")));
    }

    #[test]
    fn validate_video_source_path_rejects_missing_folders_and_non_videos() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.mp4");
        assert!(validate_video_source_path(&missing).is_err());

        assert!(validate_video_source_path(temp.path()).is_err());

        let text_file = temp.path().join("notes.txt");
        fs::write(&text_file, b"hello").unwrap();
        assert!(validate_video_source_path(&text_file).is_err());

        let video_file = temp.path().join("clip.MP4");
        fs::write(&video_file, b"placeholder").unwrap();
        assert!(validate_video_source_path(&video_file).is_ok());
    }

    #[test]
    fn import_to_workspace_assigns_unique_paths_for_back_to_back_imports() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("Sample.MP4");
        fs::write(&source, b"sample-video-bytes").unwrap();

        let first = import_to_workspace(&source).unwrap();
        let second = import_to_workspace(&source).unwrap();
        let _cleanup_first = fs::remove_file(&first);
        let _cleanup_second = fs::remove_file(&second);

        assert_ne!(first, second);
        assert_eq!(first.extension().and_then(|v| v.to_str()), Some("mp4"));
        assert_eq!(second.extension().and_then(|v| v.to_str()), Some("mp4"));
    }

    #[test]
    fn open_video_file_probes_and_imports_dropped_video() {
        let settings = AppSettings::default();
        let ffmpeg_ok = hidden_command(&settings.ffmpeg_path)
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success());
        if !ffmpeg_ok {
            eprintln!("ffmpeg unavailable; skipping open_video_file integration test");
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("dropped clip.MP4");
        run_command(
            &settings.ffmpeg_path,
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:r=30:d=0.5",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "ultrafast",
                &source.to_string_lossy(),
            ],
            "Test video generation failed",
        )
        .unwrap();

        let info = open_video_file(&settings, &source).unwrap();
        let imported_path = PathBuf::from(&info.path);
        assert_eq!(info.original_path, source.to_string_lossy());
        assert_ne!(imported_path, source);
        assert!(imported_path.exists());
        assert_eq!(info.width, 64);
        assert_eq!(info.height, 64);
        assert!(info.duration_seconds > 0.2);
        assert!(info.browser_safe);
        let _ = fs::remove_file(&imported_path);

        let corrupt = temp.path().join("corrupt.mp4");
        fs::write(&corrupt, b"not a valid video").unwrap();
        assert!(open_video_file(&settings, &corrupt).is_err());
    }
}
