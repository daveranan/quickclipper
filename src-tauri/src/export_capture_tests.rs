use super::*;

fn ffmpeg_available() -> bool {
    hidden_command("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn fixture(folder: &Path) -> PathBuf {
    let source = folder.join("source.mp4");
    run_command("ffmpeg", &[
        "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i",
        "color=red:size=1920x1080:rate=30:duration=1[r];color=blue:size=1920x1080:rate=30:duration=1[b];[r][b]concat=n=2:v=1:a=0",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:v", "libx264", "-preset", "ultrafast",
        "-c:a", "aac", "-shortest", &source.to_string_lossy(),
    ], "Fixture failed").unwrap();
    source
}

fn request(source: &Path, output: &Path) -> ExportRequest {
    let mut settings = AppSettings::default();
    settings.size_cap_enabled = false;
    ExportRequest {
        input_path: source.to_string_lossy().into(),
        output_path: output.to_string_lossy().into(),
        start: 0.0,
        end: 2.0,
        audio_start: 0.0,
        audio_end: 2.0,
        crop: Crop {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        output_width: 1920,
        output_height: 1080,
        auto_fit720: false,
        cuts: vec![],
        audio_cuts: vec![],
        speed_ranges: vec![],
        settings,
    }
}

#[test]
fn cancellation_is_scoped_to_one_job_and_releases_for_the_next() {
    let jobs = ExportJobs::default();
    let first = jobs.reserve().unwrap();
    assert!(jobs.reserve().is_err());
    assert!(jobs.cancel(&first).unwrap());
    let job = jobs.claim(&first).unwrap();
    assert_eq!(job.control.check().unwrap_err(), export_job::CANCELLED);
    assert!(jobs.claim(&first).is_err());
    drop(job);
    let next = jobs.reserve().unwrap();
    assert!(!jobs.cancel(&first).unwrap());
    let job = jobs.claim(&next).unwrap();
    assert!(job.control.check().is_ok());
}

#[test]
fn stop_terminates_a_running_ffmpeg_and_reaps_it() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping process check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let progress = folder.path().join("progress.txt");
    let control = Arc::new(ExportControl::default());
    let worker_control = control.clone();
    let progress_arg = progress.clone();
    let worker = thread::spawn(move || {
        worker_control.run(
            "ffmpeg",
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=size=64x64:rate=30",
                "-progress",
                &progress_arg.to_string_lossy(),
                "-t",
                "60",
                "-f",
                "null",
                "-",
            ],
            "Test process failed",
        )
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !progress.exists() && !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let started = progress.exists();
    let stopped = Instant::now();
    control.cancel();
    assert_eq!(worker.join().unwrap().unwrap_err(), export_job::CANCELLED);
    assert!(started, "FFmpeg did not start");
    assert!(stopped.elapsed() < Duration::from_secs(2));
    // FFmpeg's progress handle must have closed before cancellation returns.
    fs::remove_file(progress).unwrap();
}

#[test]
fn screenshots_preserve_source_resolution_time_and_last_frame() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping screenshot artifacts");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let settings = AppSettings::default();
    for (time, red) in [
        (-1.0, true),
        (0.5, true),
        (1.5, false),
        (2.0, false),
        (20.0, false),
    ] {
        let frame = extract_screenshot(&source.to_string_lossy(), time, &settings).unwrap();
        assert_eq!(frame.dimensions(), (1920, 1080));
        let pixel = frame.get_pixel(960, 540).0;
        assert_eq!(pixel[3], 255);
        assert!(
            if red {
                pixel[0] > 240 && pixel[2] < 10
            } else {
                pixel[2] > 240 && pixel[0] < 10
            },
            "Wrong frame at {time}: {pixel:?}"
        );
    }
    assert!(extract_screenshot(&source.to_string_lossy(), f64::NAN, &settings).is_err());
}

#[test]
fn stopped_and_failed_exports_preserve_destination_and_remove_staging() {
    let folder = tempfile::tempdir().unwrap();
    let output = folder.path().join("existing.mp4");
    fs::write(&output, "previous export").unwrap();
    let request = request(&folder.path().join("missing.mp4"), &output);
    let control = ExportControl::default();
    control.cancel();
    assert_eq!(
        export_with_encoder(&request, "x264-medium", &output.to_string_lossy(), &control)
            .unwrap_err(),
        export_job::CANCELLED
    );
    assert!(export_with_encoder(
        &request,
        "x264-medium",
        &output.to_string_lossy(),
        &ExportControl::default()
    )
    .is_err());
    assert_eq!(fs::read_to_string(&output).unwrap(), "previous export");
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn video_audio_and_size_capped_exports_publish_only_the_completed_file() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping export artifacts");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    for mode in ["copy", "encode", "capped", "audio"] {
        let output = folder.path().join(if mode == "audio" {
            "out.wav"
        } else {
            "out.mp4"
        });
        let mut request = request(&source, &output);
        request.settings.include_video = mode != "audio";
        request.settings.size_cap_enabled = mode == "capped";
        if mode == "encode" || mode == "capped" {
            request.output_width = 640;
            request.output_height = 360;
        }
        let result = export_with_encoder(
            &request,
            "x264-medium",
            &output.to_string_lossy(),
            &ExportControl::default(),
        )
        .unwrap();
        assert_eq!(result.path, output.to_string_lossy());
        assert!(result.bytes > 0);
        if mode == "copy" {
            assert_eq!(fs::read(&source).unwrap(), fs::read(&output).unwrap());
        }
        if mode == "audio" {
            assert_eq!(&fs::read(&output).unwrap()[..4], b"RIFF");
        }
        assert!(!fs::read_dir(folder.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".quickclipper-export-")));
    }
}

#[test]
fn stopping_during_size_capped_encoding_removes_partial_files() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping cancellation artifact check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let output = folder.path().join("out.mp4");
    fs::write(&output, "previous export").unwrap();
    let mut request = request(&source, &output);
    request.settings.size_cap_enabled = true;
    request.output_width = 3840;
    request.output_height = 2160;
    let control = Arc::new(ExportControl::default());
    let worker_control = control.clone();
    let destination = output.clone();
    let worker = thread::spawn(move || {
        export_with_encoder(
            &request,
            "x264-veryslow",
            &destination.to_string_lossy(),
            &worker_control,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut encoding_started = false;
    while !worker.is_finished() && Instant::now() < deadline {
        encoding_started = fs::read_dir(folder.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".quickclipper-export-")
            })
            .any(|entry| fs::read_dir(entry.path()).is_ok_and(|mut files| files.next().is_some()));
        if encoding_started {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    control.cancel();
    assert_eq!(worker.join().unwrap().unwrap_err(), export_job::CANCELLED);
    assert!(encoding_started, "FFmpeg did not begin writing an attempt");
    assert_eq!(fs::read_to_string(output).unwrap(), "previous export");
    assert_eq!(
        fs::read_dir(folder.path()).unwrap().count(),
        2,
        "Partial export files remain"
    );
}

#[test]
fn parse_frame_rate_handles_rational_decimal_and_invalid_values() {
    assert!((parse_frame_rate("30/1").unwrap() - 30.0).abs() < 1e-9);
    assert!((parse_frame_rate("60000/1001").unwrap() - (60000.0 / 1001.0)).abs() < 1e-9);
    assert!((parse_frame_rate("29.97").unwrap() - 29.97).abs() < 1e-9);
    assert_eq!(parse_frame_rate("0/0"), None);
    assert_eq!(parse_frame_rate("N/A"), None);
    assert_eq!(parse_frame_rate("1000/1"), None);
    assert_eq!(parse_frame_rate("0"), None);
}

#[test]
fn probe_video_file_reads_stream_frame_rate() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping frame rate probe check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let settings = AppSettings::default();
    let info = probe_video_file(&settings, &source, &source).unwrap().unwrap();
    let fps = info.frame_rate.expect("frame rate should be probed");
    assert!((fps - 30.0).abs() < 0.01, "Expected ~30fps, got {fps}");
}

#[test]
fn exact_frame_and_screenshot_select_active_frame_without_jumping_ahead() {
    let jobs = PreviewJobs::default();
    jobs.begin("clip".into()).unwrap();
    let preview = jobs.get("clip").unwrap();
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping active-frame accuracy check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("four_frames.mp4");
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
            "color=black:size=64x64:rate=30,drawbox=color=red:t=fill:enable='eq(n,0)',drawbox=color=lime:t=fill:enable='eq(n,1)',drawbox=color=blue:t=fill:enable='eq(n,2)',drawbox=color=white:t=fill:enable='eq(n,3)'",
            "-frames:v",
            "4",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            &source.to_string_lossy(),
        ],
        "Four-frame fixture failed",
    )
    .unwrap();

    let settings = AppSettings::default();
    let classify = |pixel: [u8; 4]| -> &'static str {
        if pixel[0] > 200 && pixel[1] > 200 && pixel[2] > 200 {
            "white"
        } else if pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50 {
            "red"
        } else if pixel[1] > 200 && pixel[0] < 50 && pixel[2] < 50 {
            "green"
        } else if pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 {
            "blue"
        } else {
            "other"
        }
    };

    let cases = [
        (0.0, "red"),
        (0.016, "red"),
        (1.0 / 30.0, "green"),
        (0.050, "green"),
        (2.0 / 30.0, "blue"),
        (0.083, "blue"),
        (3.0 / 30.0, "white"),
        (0.130, "white"),
        (2.0, "white"),
    ];

    for (index, (time, expected)) in cases.iter().enumerate() {
        let exact_jpg = folder.path().join(format!("exact-{index}.jpg"));
        extract_exact_frame_to_path(&source.to_string_lossy(), *time, &exact_jpg, &settings, &preview)
            .unwrap();
        let png_output = hidden_command(&settings.ffmpeg_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                &exact_jpg.to_string_lossy(),
                "-c:v",
                "png",
                "-pix_fmt",
                "rgba",
                "-f",
                "image2pipe",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(png_output.status.success());
        let exact_img = image::load_from_memory_with_format(&png_output.stdout, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        let exact_pixel = exact_img.get_pixel(32, 32).0;
        assert_eq!(
            classify(exact_pixel),
            *expected,
            "extract_exact_frame_to_path jumped to wrong frame at t={time}: pixel={exact_pixel:?}"
        );

        let shot = extract_screenshot(&source.to_string_lossy(), *time, &settings).unwrap();
        let shot_pixel = shot.get_pixel(32, 32).0;
        assert_eq!(
            classify(shot_pixel),
            *expected,
            "extract_screenshot jumped to wrong frame at t={time}: pixel={shot_pixel:?}"
        );
    }

    let cache = prepare_preview_cache_sync(source.to_string_lossy().to_string(), 2, 1.0, settings.clone(), &preview).unwrap();
    assert!(!cache.frames.is_empty(), "preview cache produced no frames");
    let first_png = hidden_command(&settings.ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            &cache.frames[0],
            "-c:v",
            "png",
            "-pix_fmt",
            "rgba",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(first_png.status.success());
    let first_img = image::load_from_memory_with_format(&first_png.stdout, image::ImageFormat::Png)
        .unwrap()
        .into_rgba8();
    let first_pixel = first_img.get_pixel(32, 32).0;
    let _ = fs::remove_dir_all(&cache.folder);
    assert_eq!(
        classify(first_pixel),
        "red",
        "preview cache frame 0 jumped ahead to future frame: pixel={first_pixel:?}"
    );
}

#[test]
fn speed_pieces_split_kept_ranges_at_speed_boundaries() {
    let ranges = vec![SpeedRange { start: 1.0, end: 5.0, speed: 4.0, mute_audio: true }];
    let pieces = speed_pieces(&[(0.0, 2.0), (3.0, 6.0)], &ranges);
    let summary: Vec<(f64, f64, f64)> = pieces.iter().map(|p| (p.start, p.end, p.speed)).collect();
    assert_eq!(summary, vec![(0.0, 1.0, 1.0), (1.0, 2.0, 4.0), (3.0, 5.0, 4.0), (5.0, 6.0, 1.0)]);
    assert!((output_duration(&pieces) - (1.0 + 0.25 + 0.5 + 1.0)).abs() < 1e-9);
}

#[test]
fn atempo_chain_multiplies_to_the_requested_speed() {
    for speed in [0.1, 0.5, 1.0, 1.5, 3.0, 60.0, 250.0] {
        let factors = atempo_factors(speed);
        assert!(factors.iter().all(|f| (0.5..=2.0).contains(f)), "{speed}: {factors:?}");
        let product: f64 = factors.iter().product();
        assert!((product - speed).abs() < 1e-6, "{speed}: {product}");
    }
}

#[test]
fn speed_ranges_change_exported_duration() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping speed export");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let control = ExportControl::default();
    let cases: Vec<(&str, bool, Vec<CutRange>, Vec<SpeedRange>, f64)> = vec![
        // Whole clip at 4x would otherwise take the copy path.
        ("fast", false, vec![], vec![SpeedRange { start: 0.0, end: 2.0, speed: 4.0, mute_audio: false }], 0.5),
        ("slow", false, vec![], vec![SpeedRange { start: 1.0, end: 2.0, speed: 0.5, mute_audio: true }], 3.0),
        (
            "cut",
            false,
            vec![CutRange { start: 0.5, end: 1.0 }],
            vec![SpeedRange { start: 0.0, end: 2.0, speed: 3.0, mute_audio: true }],
            0.5,
        ),
        ("capped", true, vec![], vec![SpeedRange { start: 0.0, end: 1.0, speed: 2.0, mute_audio: false }], 1.5),
    ];
    for (name, capped, cuts, speed_ranges, expected) in cases {
        let output = folder.path().join(format!("{name}.mp4"));
        let mut request = request(&source, &output);
        request.settings.size_cap_enabled = capped;
        request.audio_cuts = cuts.clone();
        request.cuts = cuts;
        request.speed_ranges = speed_ranges;
        export_to_path(&request, "x264-medium", &output.to_string_lossy(), &control).unwrap();
        let info = probe_video_file(&request.settings, &output, &output).unwrap().unwrap();
        assert!(
            (info.duration_seconds - expected).abs() < 0.15,
            "{name}: expected {expected}s, got {}s",
            info.duration_seconds
        );
    }
}

#[test]
fn input_seek_trim_and_cut_exports_preserve_exact_frames() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping seek frame-accuracy test");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("three_colors.mp4");
    // 3s video: [0..1) red, [1..2) green, [2..3) blue.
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
            "color=red:size=128x128:rate=30:duration=1[r];color=lime:size=128x128:rate=30:duration=1[g];color=blue:size=128x128:rate=30:duration=1[b];[r][g][b]concat=n=3:v=1:a=0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            &source.to_string_lossy(),
        ],
        "Three-color fixture failed",
    )
    .unwrap();

    let info = probe_video_file(&AppSettings::default(), &source, &source)
        .unwrap()
        .unwrap();
    assert!(info.browser_safe, "H.264 yuv420p mp4 should be browser_safe");

    let control = ExportControl::default();
    let settings = AppSettings::default();

    // 1. Simple trim starting at 1.0s (should be green [0..1) then blue [1..2)).
    let trimmed = folder.path().join("trimmed.mp4");
    let mut trim_req = request(&source, &trimmed);
    trim_req.start = 1.0;
    trim_req.end = 3.0;
    trim_req.audio_start = 1.0;
    trim_req.audio_end = 3.0;
    trim_req.crop = Crop { x: 0, y: 0, width: 128, height: 128 };
    trim_req.output_width = 128;
    trim_req.output_height = 128;
    export_to_path(&trim_req, "x264-medium", &trimmed.to_string_lossy(), &control).unwrap();
    let p_green = extract_screenshot(&trimmed.to_string_lossy(), 0.25, &settings).unwrap();
    let p_blue = extract_screenshot(&trimmed.to_string_lossy(), 1.25, &settings).unwrap();
    assert!(p_green.get_pixel(64, 64).0[1] > 200 && p_green.get_pixel(64, 64).0[0] < 40);
    assert!(p_blue.get_pixel(64, 64).0[2] > 200 && p_blue.get_pixel(64, 64).0[1] < 40);

    // 2. Cut export starting at 1.0s with cut [1.5..2.0]: should keep [1.0..1.5] green + [2.0..3.0] blue.
    let cut_out = folder.path().join("cut.mp4");
    let mut cut_req = request(&source, &cut_out);
    cut_req.start = 1.0;
    cut_req.end = 3.0;
    cut_req.audio_start = 1.0;
    cut_req.audio_end = 3.0;
    cut_req.cuts = vec![CutRange { start: 1.5, end: 2.0 }];
    cut_req.audio_cuts = cut_req.cuts.clone();
    cut_req.crop = Crop { x: 0, y: 0, width: 128, height: 128 };
    cut_req.output_width = 128;
    cut_req.output_height = 128;
    export_to_path(&cut_req, "x264-medium", &cut_out.to_string_lossy(), &control).unwrap();
    let cut_info = probe_video_file(&settings, &cut_out, &cut_out).unwrap().unwrap();
    assert!((cut_info.duration_seconds - 1.5).abs() < 0.15);
    let c_green = extract_screenshot(&cut_out.to_string_lossy(), 0.2, &settings).unwrap();
    let c_blue = extract_screenshot(&cut_out.to_string_lossy(), 0.8, &settings).unwrap();
    assert!(c_green.get_pixel(64, 64).0[1] > 200 && c_green.get_pixel(64, 64).0[0] < 40);
    assert!(c_blue.get_pixel(64, 64).0[2] > 200 && c_blue.get_pixel(64, 64).0[1] < 40);
}

#[test]
fn prune_preview_cache_dir_clears_old_sessions() {
    let folder = tempfile::tempdir().unwrap();
    let nested = folder.path().join("session-1");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("frame_000001.jpg"), b"jpg").unwrap();
    fs::write(folder.path().join("playback-old.mp4"), b"mp4").unwrap();
    prune_preview_cache_dir(folder.path());
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
}

#[test]
fn balanced_nvenc_preserves_quality_mode_and_skips_underfill_retries() {
    let balanced = "h264-nvenc-balanced";
    assert_eq!(encoder_args(balanced), ["-c:v", "h264_nvenc", "-preset", "p3"]);
    assert_eq!(encoder_args("h264-nvenc")[3], "p5");
    assert!(accept_capped_export(balanced, 80, 100));
    assert!(!accept_capped_export(balanced, 101, 100));
    assert!(!accept_capped_export("h264-nvenc", 80, 100));
    assert!(accept_capped_export("h264-nvenc", 94, 100));
}

#[test]
fn balanced_remux_strips_audio_and_refuses_edits() {
    if !ffmpeg_available() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let output = folder.path().join("silent.mp4");
    let mut req = request(&source, &output);
    req.settings.size_cap_enabled = true;
    req.settings.frame_rate = 30;
    req.settings.include_audio = false;
    let control = ExportControl::default();
    let info = probe_video_file_with_control(&req.settings, &source, &source, &control)
        .unwrap().unwrap();
    req.end = info.duration_seconds;
    assert!(source_has_audio_with_control(&req.settings, &source, &control).unwrap());
    let remux = |r: &ExportRequest| try_muted_remux(
        r, "h264-nvenc-balanced", &info, &r.crop, &output.to_string_lossy(), &control,
    ).unwrap();
    assert!(remux(&req).is_some());
    assert!(!source_has_audio_with_control(&req.settings, &output, &control).unwrap());
    let video_hash = |path: &Path| {
        let result = hidden_command("ffmpeg")
            .args(["-v", "error", "-i"]).arg(path)
            .args(["-map", "0:v:0", "-c", "copy", "-f", "hash", "-"])
            .output().unwrap();
        assert!(result.status.success());
        result.stdout
    };
    assert_eq!(video_hash(&source), video_hash(&output));
    req.settings.include_audio = true;
    assert!(remux(&req).is_none());
    req.settings.include_audio = false;
    req.settings.frame_rate = 60;
    assert!(remux(&req).is_none());
    req.settings.frame_rate = 30;
    req.output_width = 1280;
    assert!(remux(&req).is_none());
    req.output_width = 1920;
    req.end -= 0.01;
    assert!(remux(&req).is_none());
}

fn decoded_audio(path: &Path) -> Vec<f32> {
    let output = hidden_command("ffmpeg")
        .args(["-v", "error", "-i", &path.to_string_lossy(), "-map", "0:a:0", "-f", "f32le", "-"])
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
}

#[test]
fn untouched_aac_is_copied_and_edited_audio_is_encoded() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping audio copy check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    let original = decoded_audio(&source);
    let control = ExportControl::default();
    let export = |name: &str, change: &dyn Fn(&mut ExportRequest)| {
        let output = folder.path().join(name);
        let mut req = request(&source, &output);
        // Force a video encode so the whole-file copy does not apply.
        req.output_width = 640;
        req.output_height = 360;
        change(&mut req);
        export_with_encoder(&req, "x264-medium", &output.to_string_lossy(), &control).unwrap();
        decoded_audio(&output)
    };
    assert!(export("copy.mp4", &|_| {}) == original);
    assert!(export("capped.mp4", &|req| {
        req.settings.size_cap_enabled = true;
        req.settings.max_megabytes = 10.0;
    }) == original);
    assert!(export("gain.mp4", &|req| req.settings.audio_gain_db = -6.0) != original);
    assert!(export("trim.mp4", &|req| {
        req.start = 0.5;
        req.audio_start = 0.5;
    }).len() < original.len());
}

#[test]
fn boosted_audio_stays_below_the_aac_ducking_threshold() {
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; skipping limiter check");
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let source = fixture(folder.path());
    for cuts in [vec![], vec![CutRange { start: 0.9, end: 1.1 }]] {
        let output = folder.path().join("boost.mp4");
        let mut req = request(&source, &output);
        req.output_width = 640;
        req.output_height = 360;
        req.settings.audio_gain_db = 24.0;
        req.cuts = cuts.clone();
        req.audio_cuts = cuts;
        export_with_encoder(&req, "x264-medium", &output.to_string_lossy(), &ExportControl::default()).unwrap();
        let peak = decoded_audio(&output).iter().fold(0.0_f32, |peak, v| peak.max(v.abs()));
        assert!((0.85..0.95).contains(&peak), "peak {peak}");
    }
}
