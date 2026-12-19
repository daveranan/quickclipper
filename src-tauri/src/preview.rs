//! One group of disposable FFmpeg jobs per open clip. The editor only owns
//! the current group. In-flight workers keep its files alive until they exit.
use super::{export_job::ProcessControl, preview_root};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct PreviewJobs(Mutex<Option<Arc<Preview>>>);

pub struct Preview {
    id: String,
    pub control: ProcessControl,
    pub folder: tempfile::TempDir,
}

impl PreviewJobs {
    pub fn begin(&self, id: String) -> Result<(), String> {
        let mut active = self.0.lock().map_err(|e| e.to_string())?;
        if let Some(previous) = active.take() {
            previous.control.cancel();
            // Removing a completed filmstrip may involve thousands of files.
            let _ = std::thread::Builder::new()
                .name("retire-preview".into())
                .spawn(move || drop(previous));
        }
        let folder = tempfile::Builder::new()
            .prefix("clip-")
            .tempdir_in(preview_root()?)
            .map_err(|e| e.to_string())?;
        *active = Some(Arc::new(Preview {
            id,
            control: ProcessControl::for_preview(),
            folder,
        }));
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Arc<Preview>, String> {
        self.0
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .filter(|preview| preview.id == id)
            .cloned()
            .ok_or_else(|| "Preview superseded".into())
    }
}

impl Drop for PreviewJobs {
    fn drop(&mut self) {
        if let Ok(Some(preview)) = self.0.get_mut() {
            preview.control.cancel();
        }
    }
}

#[tauri::command]
pub fn begin_preview(
    preview_id: String,
    state: tauri::State<'_, PreviewJobs>,
) -> Result<(), String> {
    state.begin(preview_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    #[test]
    fn changing_clip_terminates_a_running_ffmpeg_preview() {
        if !crate::hidden_command("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return;
        }
        let jobs = PreviewJobs::default();
        jobs.begin("old".into()).unwrap();
        let task = jobs.get("old").unwrap();
        let proxy = task.folder.path().join("partial.mkv");
        let file = proxy.clone();
        let worker = std::thread::spawn(move || {
            task.control.output(
                crate::hidden_command("ffmpeg")
                    .args([
                        "-nostdin",
                        "-loglevel",
                        "error",
                        "-re",
                        "-f",
                        "lavfi",
                        "-i",
                        "color=size=160x90:rate=10:duration=10",
                        "-c:v",
                        "mpeg4",
                    ])
                    .arg(file),
                "Proxy",
            )
        });
        let until = Instant::now() + Duration::from_secs(4);
        while !proxy.exists() && !worker.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let running = proxy.exists() && !worker.is_finished();
        let switched = Instant::now();
        jobs.begin("next".into()).unwrap();
        let result = worker.join().unwrap();
        assert!(running, "FFmpeg did not start: {result:?}");
        assert_eq!(result.unwrap_err(), "Preview superseded");
        assert!(switched.elapsed() < Duration::from_secs(3));
        assert!(jobs.get("next").unwrap().control.check().is_ok());
    }

    #[test]
    fn switching_cancels_the_whole_old_group_and_rejects_late_workers() {
        let jobs = PreviewJobs::default();
        jobs.begin("first".into()).unwrap();
        let filmstrip = jobs.get("first").unwrap();
        let waveform = jobs.get("first").unwrap();
        let old_folder = filmstrip.folder.path().to_owned();
        fs::write(old_folder.join("playback.mp4"), b"partial").unwrap();
        let export = ProcessControl::default();

        jobs.begin("second".into()).unwrap();
        let current = jobs.get("second").unwrap();
        assert!(jobs.get("first").is_err());
        assert!(filmstrip.control.check().is_err());
        assert!(waveform.control.check().is_err());
        assert!(current.control.check().is_ok());
        assert!(export.check().is_ok());
        assert_ne!(current.folder.path(), old_folder);
        drop(filmstrip);
        drop(waveform);
        let until = Instant::now() + Duration::from_secs(3);
        while old_folder.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!old_folder.exists());
        assert!(current.folder.path().is_dir());
        drop(jobs);
        assert!(current.control.check().is_err());
    }
}
