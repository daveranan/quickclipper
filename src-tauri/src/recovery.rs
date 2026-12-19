//! An interrupted take stays in Media/Recovery until we have probed and
//! published a complete MP4 or the user explicitly discards it.
use super::{
    media_root, probe_video_file, run_command, seconds, source_has_audio_with_control, timestamp,
    AppSettings, ExportControl, LoopbackAudio, VideoInfo,
};
use serde::Serialize;
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use uuid::Uuid;

pub const VIDEO_FLAGS: [&str; 4] = [
    "-movflags",
    "+frag_keyframe+empty_moov+default_base_moof",
    "-flush_packets",
    "1",
];
#[cfg(any(windows, test))]
pub const AUDIO_FLAGS: [&str; 6] = [
    "-movflags",
    "+delay_moov+default_base_moof",
    "-frag_duration",
    "500000",
    "-flush_packets",
    "1",
];

const FILES: [&str; 5] = [
    "video.mp4",
    "audio.m4a",
    "audio.wav",
    "trim.txt",
    "assembled.mp4",
];

fn busy() -> &'static Mutex<HashSet<PathBuf>> {
    static BUSY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    BUSY.get_or_init(Mutex::default)
}

fn started(id: &str) -> Option<String> {
    if id.len() != 52 || !id.is_ascii() || id.as_bytes()[15] != b'-' {
        return None;
    }
    let guid = Uuid::parse_str(&id[16..]).ok()?;
    if guid.to_string() != id[16..] {
        return None;
    }
    let time = chrono::NaiveDateTime::parse_from_str(&id[..15], "%Y%m%d-%H%M%S").ok()?;
    Some(time.format("%Y-%m-%d %H:%M:%S").to_string())
}

fn regular_size(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(|f| f.is_file())
        .map_or(0, |f| f.len())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Interrupted {
    id: String,
    started_at: String,
    folder: PathBuf,
    bytes: u64,
    has_audio: bool,
}

fn list_in(media: &Path) -> Result<Vec<Interrupted>, String> {
    let entries = match fs::read_dir(media.join("Recovery")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut pending = Vec::new();
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        let Some(started_at) = started(&id) else {
            continue;
        };
        let folder = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || busy().lock().map_err(|e| e.to_string())?.contains(&folder)
        {
            continue;
        }
        let video = regular_size(&folder.join("video.mp4"));
        let audio =
            regular_size(&folder.join("audio.m4a")) + regular_size(&folder.join("audio.wav"));
        if video + audio > 0 {
            pending.push(Interrupted {
                id,
                started_at,
                folder,
                bytes: video + audio,
                has_audio: audio > 64,
            });
        }
    }
    pending.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(pending)
}

pub struct Take {
    pub folder: PathBuf,
    output: PathBuf,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Drop for Take {
    fn drop(&mut self) {
        if let Ok(mut active) = busy().lock() {
            active.remove(&self.folder);
        }
    }
}

impl Take {
    pub fn create(media: &Path) -> Result<Self, String> {
        let id = format!("{}-{}", timestamp(), Uuid::new_v4());
        let take = Self::claim(media, &id)?;
        fs::create_dir_all(media.join("Recovery")).map_err(|e| e.to_string())?;
        fs::create_dir(&take.folder).map_err(|e| e.to_string())?;
        Ok(take)
    }

    fn claim(media: &Path, id: &str) -> Result<Self, String> {
        started(id).ok_or("Invalid recording ID")?;
        let folder = media.join("Recovery").join(id);
        if !busy()
            .lock()
            .map_err(|e| e.to_string())?
            .insert(folder.clone())
        {
            return Err("That recording is still in use.".into());
        }
        Ok(Self {
            folder,
            output: media.join(format!("recording-{id}.mp4")),
            #[cfg(windows)]
            job: None,
        })
    }

    fn interrupted(media: &Path, id: &str) -> Result<Self, String> {
        let take = Self::claim(media, id)?;
        if !fs::symlink_metadata(&take.folder).is_ok_and(|m| m.is_dir())
            || FILES.iter().any(|file| {
                fs::symlink_metadata(take.folder.join(file)).is_ok_and(|m| !m.is_file())
            })
        {
            return Err("Recording files are unavailable.".into());
        }
        Ok(take)
    }

    pub fn video(&self) -> PathBuf {
        self.folder.join("video.mp4")
    }

    pub fn discard(&self) -> Result<(), String> {
        // Never recursively remove an arbitrary directory or user-added files.
        for file in FILES {
            if let Err(e) = fs::remove_file(self.folder.join(file)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e.to_string());
                }
            }
        }
        fs::remove_dir(&self.folder).map_err(|e| e.to_string())
    }

    // FFmpeg can keep recording after its stdin pipe closes. A Windows job
    // holds only this recorder and closes with the owner even on a hard crash.
    #[cfg(windows)]
    pub fn track(&mut self, child: &std::process::Child) -> Result<(), String> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let handle = OwnedHandle::from_raw_handle(raw);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            self.job = Some(handle);
        }
        Ok(())
    }

    fn recover(&self, settings: &AppSettings, video_only: bool) -> Result<VideoInfo, String> {
        let aac = self.folder.join("audio.m4a");
        let wav = self.folder.join("audio.wav");
        let audio = if video_only {
            None
        } else if regular_size(&aac) > 64 {
            Some(LoopbackAudio::Aac(aac))
        } else if regular_size(&wav) > 64 {
            Some(LoopbackAudio::Wav(wav, 0.0))
        } else {
            None
        };
        let trim = fs::read_to_string(self.folder.join("trim.txt"))
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
            .unwrap_or(0.0);
        self.publish(settings, audio.as_ref(), trim, true)
    }

    pub fn publish(
        &self,
        settings: &AppSettings,
        audio: Option<&LoopbackAudio>,
        lead: f64,
        recovery: bool,
    ) -> Result<VideoInfo, String> {
        let video = self.video();
        let input = if recovery {
            complete_fragments(&video)?
        } else {
            video.to_string_lossy().into_owned()
        };
        let assembled = tempfile::TempPath::try_from_path(self.folder.join("assembled.mp4"))
            .map_err(|e| e.to_string())?;
        let mut args = vec![
            "-hide_banner".to_owned(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-y".into(),
            "-i".into(),
            input.clone(),
        ];
        let mut shortest = false;
        match audio {
            Some(LoopbackAudio::Aac(path)) => {
                let aac = if recovery {
                    // The last AAC fragment can end before the video. Limit
                    // longer audio without losing the last intact video frames.
                    let probe = probe_video_file(settings, Path::new(&input), &video)?
                        .ok_or("Could not read the interrupted video.")?;
                    args.extend(["-t".into(), seconds(probe.duration_seconds)]);
                    complete_fragments(path)
                        .map_err(|_| "No complete audio fragment. Try video only.".to_owned())?
                } else {
                    shortest = true;
                    path.to_string_lossy().into_owned()
                };
                args.extend(["-i".into(), aac]);
            }
            Some(LoopbackAudio::Wav(path, delay)) => {
                let trim = lead - delay;
                if trim > 0.0005 {
                    args.extend(["-ss".into(), seconds(trim)]);
                }
                if recovery {
                    // A crash leaves the WAV header's data length at zero.
                    args.extend(["-ignore_length".into(), "1".into()]);
                }
                args.extend(["-i".into(), path.to_string_lossy().into_owned()]);
                shortest = true;
            }
            None => {}
        }
        args.extend(["-map", "0:v:0", "-c:v", "copy"].map(str::to_owned));
        if let Some(audio) = audio {
            args.extend(["-map", "1:a:0"].map(str::to_owned));
            match audio {
                LoopbackAudio::Aac(_) => args.extend(["-c:a", "copy"].map(str::to_owned)),
                LoopbackAudio::Wav(_, _) => {
                    args.extend(["-c:a", "aac", "-b:a", "320k", "-af", "apad"].map(str::to_owned))
                }
            }
        }
        if shortest {
            args.push("-shortest".into());
        }
        args.extend(
            ["-avoid_negative_ts", "make_zero", "-movflags", "+faststart"].map(str::to_owned),
        );
        args.push(assembled.to_string_lossy().into_owned());
        run_command(
            &settings.ffmpeg_path,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            "Recording remux failed",
        )?;
        let mut info = probe_video_file(settings, &assembled, &self.output)?
            .ok_or("Recording did not produce a usable video stream.")?;
        if audio.is_some()
            && !source_has_audio_with_control(settings, &assembled, &ExportControl::default())?
        {
            return Err("No audio was recovered. Try video only.".into());
        }
        // A failed remux, probe, flush or publish leaves both tracks available
        // for another attempt. Never replace a pre-existing destination.
        fs::OpenOptions::new()
            .write(true)
            .open(&assembled)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        assembled
            .persist_noclobber(&self.output)
            .map_err(|e| e.error.to_string())?;
        info.path = self.output.to_string_lossy().into_owned();
        if recovery && audio.is_none() {
            // A video-only retry must not destroy a potentially repairable
            // audio track. Keep it beside the MP4 without copying its contents.
            for ext in ["m4a", "wav"] {
                let track = self.folder.join(format!("audio.{ext}"));
                if regular_size(&track) > 64 {
                    if let Err(error) = fs::hard_link(&track, self.output.with_extension(ext)) {
                        log::warn!(
                            "Kept original recording files after audio link failure: {error}"
                        );
                        return Ok(info);
                    }
                }
            }
        }
        if let Err(e) = self.discard() {
            log::warn!("Could not clear completed capture files: {e}");
        }
        Ok(info)
    }
}

// Scan only top-level MP4 box headers. Give FFmpeg a seekable view ending
// at the last complete moof/mdat pair without rewriting a large capture.
fn complete_fragments(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    let (mut position, mut end) = (0u64, 0u64);
    let mut fragment = false;
    while length - position >= 8 {
        file.seek(SeekFrom::Start(position))
            .map_err(|e| e.to_string())?;
        let mut header = [0; 8];
        file.read_exact(&mut header).map_err(|e| e.to_string())?;
        let mut size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
        if size == 1 {
            let mut extended = [0; 8];
            if length - position < 16 {
                break;
            }
            file.read_exact(&mut extended).map_err(|e| e.to_string())?;
            size = u64::from_be_bytes(extended);
            if size < 16 {
                break;
            }
        }
        if size < 8 || size > length - position {
            break;
        }
        position += size;
        match &header[4..] {
            b"moof" => fragment = true,
            b"mdat" if fragment => {
                end = position;
                fragment = false;
            }
            _ => {}
        }
    }
    if end == 0 {
        return Err("The recording ended before a complete video fragment was saved.".into());
    }
    let input = path.to_string_lossy();
    Ok(if end < length {
        format!("subfile,,start,0,end,{end},,:{input}")
    } else {
        input.into_owned()
    })
}

#[tauri::command]
pub async fn interrupted_recordings() -> Result<Vec<Interrupted>, String> {
    tauri::async_runtime::spawn_blocking(|| list_in(&media_root()?))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn recover_recording(
    id: String,
    settings: AppSettings,
    video_only: bool,
) -> Result<VideoInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        Take::interrupted(&media_root()?, &id)?.recover(&settings, video_only)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn discard_recording(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || Take::interrupted(&media_root()?, &id)?.discard())
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hidden_command;

    fn ffmpeg() -> bool {
        hidden_command("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn video(take: &Take) {
        let out = hidden_command("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30:duration=3",
                "-an",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "2",
                "-bf",
                "0",
                "-g",
                "15",
            ])
            .args(VIDEO_FLAGS)
            .arg(take.video())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn audio(take: &Take) -> LoopbackAudio {
        let path = take.folder.join("audio.m4a");
        let out = hidden_command("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000:duration=3.2",
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-b:a",
                "320k",
            ])
            .args(AUDIO_FLAGS)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        LoopbackAudio::Aac(path)
    }

    fn cut_fragment(path: &Path, after: usize) {
        let data = fs::read(path).unwrap();
        let offset = data
            .windows(4)
            .enumerate()
            .filter(|(_, b)| *b == b"mdat")
            .nth(after)
            .unwrap()
            .0;
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len((offset + 19) as u64)
            .unwrap();
    }

    fn verify(info: &VideoInfo, frames: usize, audio: bool) {
        let out = hidden_command("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,nb_frames",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&info.path)
            .output()
            .unwrap();
        let streams = String::from_utf8_lossy(&out.stdout);
        assert!(
            streams.contains("codec_name=h264")
                && streams
                    .lines()
                    .any(|line| line == format!("nb_frames={frames}")),
            "{streams}"
        );
        assert_eq!(streams.contains("codec_name=aac"), audio, "{streams}");
        assert!(info.browser_safe && info.path == info.original_path);
        let decode = hidden_command("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&info.path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            decode.status.success(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    #[test]
    fn partial_fragment_is_dropped_and_short_audio_does_not_trim_video() {
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        video(&take);
        let sound = audio(&take);
        cut_fragment(&take.video(), 5);
        cut_fragment(sound.path(), 3);
        fs::write(take.folder.join("assembled.mp4"), b"interrupted remux").unwrap();
        assert!(list_in(dir.path()).unwrap().is_empty());
        drop(take);
        let pending = list_in(dir.path()).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].has_audio);
        let take = Take::interrupted(dir.path(), &pending[0].id).unwrap();
        assert!(Take::interrupted(dir.path(), &pending[0].id).is_err());
        let info = take.recover(&AppSettings::default(), false).unwrap();
        verify(&info, 75, true);
        assert!(!take.folder.exists());
        assert!(list_in(dir.path()).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn loss_of_recorder_owner_stops_ffmpeg_and_leaves_playable_fragments() {
        use std::time::{Duration, Instant};
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut take = Take::create(dir.path()).unwrap();
        let mut child = hidden_command("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30:duration=8",
                "-an",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-threads",
                "2",
                "-g",
                "15",
            ])
            .args(VIDEO_FLAGS)
            .arg(take.video())
            .spawn()
            .unwrap();
        if let Err(error) = take.track(&child) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{error}");
        }
        let until = Instant::now() + Duration::from_secs(5);
        while complete_fragments(&take.video()).is_err() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(25));
        }
        // Dropping the job handle is what happens when Windows tears down
        // the parent process. No 'q' or trailer is sent to FFmpeg.
        let running = child.try_wait().unwrap().is_none();
        let stopped_at = Instant::now();
        drop(take);
        child.wait().unwrap();
        assert!(running && stopped_at.elapsed() < Duration::from_secs(2));
        let pending = list_in(dir.path()).unwrap();
        let take = Take::interrupted(dir.path(), &pending[0].id).unwrap();
        let info = take.recover(&AppSettings::default(), false).unwrap();
        assert!(info.duration_seconds >= 0.49 && info.browser_safe);
    }

    #[test]
    fn normal_stop_publishes_complete_av_without_transcoding() {
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        video(&take);
        let sound = audio(&take);
        let info = take
            .publish(&AppSettings::default(), Some(&sound), 0.0, false)
            .unwrap();
        verify(&info, 90, true);
        assert!(!take.folder.exists());
    }

    #[test]
    fn failed_recovery_keeps_sources_and_existing_output_intact() {
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        video(&take);
        fs::write(take.folder.join("audio.m4a"), [0; 512]).unwrap();
        let settings = AppSettings::default();
        assert!(take.recover(&settings, false).is_err());
        fs::write(&take.output, b"unrelated").unwrap();
        assert!(take.recover(&settings, true).is_err());
        assert_eq!(fs::read(&take.output).unwrap(), b"unrelated");
        assert!(take.video().exists() && take.folder.join("audio.m4a").exists());
        fs::remove_file(&take.output).unwrap();
        let info = take.recover(&settings, true).unwrap();
        verify(&info, 90, false);
        assert_eq!(
            fs::metadata(take.output.with_extension("m4a"))
                .unwrap()
                .len(),
            512
        );
    }

    #[test]
    fn interrupted_wav_with_unpatched_lengths_can_be_recovered() {
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        video(&take);
        let wav = take.folder.join("audio.wav");
        let mut file = fs::File::create(&wav).unwrap();
        // 48 kHz, mono, 16-bit PCM with the placeholder sizes of an active sink.
        let format = [1, 0, 1, 0, 128, 187, 0, 0, 0, 119, 1, 0, 2, 0, 16, 0];
        crate::write_wave_header(&mut file, &format, 0).unwrap();
        std::io::Write::write_all(&mut file, &vec![0u8; 96_000 * 2]).unwrap();
        drop(file);
        fs::write(take.folder.join("trim.txt"), "0.05").unwrap();
        let info = take.recover(&AppSettings::default(), false).unwrap();
        verify(&info, 90, true);
    }

    #[cfg(windows)]
    #[test]
    fn live_pcm_encoder_writes_audio_fragments_before_stop() {
        if !ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        let mut sink =
            crate::LiveAudioSink::open_live_aac("ffmpeg", &take.folder, "s16le", 48_000, 2)
                .unwrap();
        sink.set_video_start(0.0, 0.0, 48_000, 4);
        let samples = vec![0; 4 * 48_000 * 3];
        sink.write_bytes(&samples).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let audio = take.folder.join("audio.m4a");
        while complete_fragments(&audio).is_err() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let ready = complete_fragments(&audio);
        let sound = sink.finish().unwrap().unwrap();
        assert!(ready.is_ok(), "{ready:?}");
        assert_eq!(sound.path(), audio);
    }

    #[test]
    fn discard_is_scoped_to_an_inactive_take_and_a_valid_id() {
        let dir = tempfile::tempdir().unwrap();
        let take = Take::create(dir.path()).unwrap();
        fs::write(take.video(), b"partial").unwrap();
        fs::write(dir.path().join("mine.mp4"), b"mine").unwrap();
        let id = take
            .folder
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(Take::interrupted(dir.path(), &id).is_err());
        assert!(Take::interrupted(dir.path(), "../mine.mp4").is_err());
        drop(take);
        let take = Take::interrupted(dir.path(), &id).unwrap();
        assert!(complete_fragments(&take.video()).is_err());
        take.discard().unwrap();
        assert!(!take.folder.exists());
        assert_eq!(fs::read(dir.path().join("mine.mp4")).unwrap(), b"mine");
    }
}
