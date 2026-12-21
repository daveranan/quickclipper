# QuickClipper

QuickClipper is now a Tauri + React desktop clip editor. The old WPF app has been removed from the repo; the Tauri app at the repository root is the default build, release, and update target.

![QuickClipper showing the video viewer, editing timeline, and export settings](docs/images/quickclipper-screenshot.png)

In the viewer, **Copy Frame** pauses playback and copies the current frame to the clipboard as a full-resolution image from the source video. Viewer zoom, crop, and export size do not reduce the screenshot resolution.

While exporting, **Stop Export** cancels the active job and removes its temporary files. It also works for WAV exports, size-cap retries, and encoder benchmarks; completed benchmark files remain available.

## Editor shortcuts

Tap **C** to mark the start of a cut and tap it again to finish. **X** also works. Hold **C** and move the pointer horizontally to scrub without making a cut. **Space** toggles playback and the left and right arrows step one frame. Use **I/O** to set the in and out points, **Shift+I/O** to jump to them, **[** and **]** to mark a speed range, and **Delete** to remove selected clips. **F** toggles the fullscreen viewer. When typing in a field, press Enter or click back into the timeline to resume editing shortcuts.

## Recording on Windows

- **Win+Shift+R** starts area selection directly. Drag on one display and release to start recording. Press **Space** before or during a drag to snap to the visible bounds of the window under the pointer. Press **Space** again for freehand selection. Escape or right-click cancels. A tiny click lets you try again. The amber border turns red when the first frame is written.
- Snapping records a fixed area on the monitor under the pointer. Use **Applications** in the source picker to record a window even if it moves or gets covered.
- **Ctrl+Shift+3** or **Win+Shift+3** opens a standalone picker over the dimmed desktop. Choose an application, an entire screen, or an area. The **Choose Source** button and tray **Record / Stop** open the same picker.
- Press either picker shortcut or **Win+Shift+R** during recording to stop and open the take in the editor. Change **Area Hotkey**, **Window Picker Hotkey**, or **Alternate Picker Hotkey** in Settings. The tray icon turns red during recording. **Reset Recording** discards the current take and restarts with the same source.

- **Applications** captures one window through Windows Graphics Capture. Other windows can cover it. Resizing fits the content into the initial frame. Keep the window unminimized. Audio includes all system playback.
- **Entire Screen** captures the chosen monitor. **Area** uses the same drag-and-release gesture as Win+Shift+R.
- **Desktop Duplication** requires FFmpeg with `ddagrab` and a display on the capture adapter. GDI remains available for screen and area capture. Applications require `gfxcapture` (tested with FFmpeg 9.1). Set an explicit FFmpeg path in Settings or place `ffmpeg.exe` and `ffprobe.exe` beside QuickClipper to use them with the default path.

Recording hotkeys stay registered while the editor is hidden. Use **Save Settings** to apply changes. A blank field disables that binding. If Windows already reserves Win+Shift+3, Win+Shift+4, or Win+Shift+R, QuickClipper uses a Windows keyboard hook for those configured combinations while running. Change or clear a binding to restore its usual Windows action. Other conflicts are shown in Settings.

The Windows recorder tries H.264 NVENC at constant QP 17 directly from D3D11 textures. If NVENC fails at startup it retries with x264. GDI uses x264. Use 30 fps for lighter capture or 60 fps for motion. New recordings use half-second keyframe intervals for faster timeline scrubbing. The video and system audio are combined into MP4 without re-encoding the video. To make a smaller copy, enable **Size Cap**, set **Max MB** and export. Changing the container alone does little to reduce file size.

For faster NVIDIA exports, choose **Settings → Encoder → H.264 NVENC Balanced**. It uses preset P3 and keeps the first result under the size cap, so a mostly static video may use less space than requested. With Size Cap on and Audio off, unedited H.264 MP4 clips that already match the requested frame rate, dimensions, size and bitrate limits can skip re-encoding entirely. **H.264 NVENC Quality** uses P5 and may re-encode to use more of the available space. This setting only affects exports.

## Interrupted recordings

If QuickClipper closes unexpectedly or cannot finish saving a take, reopen the editor and select **Recover** in the Media Pool. Each entry shows the recording time, size, and available tracks. **Show files** opens the working folder. Choose **Recover & open** to assemble a normal MP4 from complete fragments. Use **Recover video only** if the audio is damaged. **Discard** asks for confirmation before permanently deleting the unfinished take.

Recovery applies to recordings started with this build or later. A crash can lose the current fragment, audio still buffered at startup, or data that has not reached disk. Very short takes may have no complete fragment. **Reset Recording** intentionally discards the current take.

On Windows the working tracks are under `%LOCALAPPDATA%\QuickClipper\Media\Recovery`. Completed MP4s go into the parent Media folder. Video is copied without re-encoding. QuickClipper checks the assembled file before publishing it and keeps the source tracks if that fails. Have room for both the working tracks and finished file during recovery.

## Preview work

Switching clips cancels the previous clip's thumbnail, exact-frame, waveform, and playback conversion jobs. QuickClipper removes their cached files after the workers exit. A canceled file picker leaves the current preview running. Exports and source recordings are independent of preview cleanup.

## macOS

QuickClipper also runs on macOS 13 or later, with the same recording, editing and export features. Differences from Windows:

- Recording uses FFmpeg's AVFoundation screen input at the display's full Retina resolution, so a 400x225 region records as 800x450 on a 2x display. The region has to fit on one display.
- System audio is captured with ScreenCaptureKit, with no virtual audio driver needed.
- macOS asks for **Screen & System Audio Recording** permission the first time you record. Allow QuickClipper in System Settings > Privacy & Security, then reopen it.
- QuickClipper is a menu-bar app: it has no Dock icon and keeps running in the background, with its hotkeys, when you close its window or press Cmd+Q. To exit, choose **Quit** from its menu-bar icon.
- The region selector and the recording timer/border also appear over full-screen apps and games.
- Exports can use the VideoToolbox H.264/H.265 hardware encoders instead of NVENC.
- The default hotkeys are Control+Shift+R and Control+Shift+4, because Cmd+Shift+4 is the system screenshot shortcut.
- Install FFmpeg with `brew install ffmpeg`. QuickClipper finds it in `/opt/homebrew/bin` or `/usr/local/bin` even when started from Finder or at login.

Building needs Xcode or the Xcode Command Line Tools, because the ScreenCaptureKit bridge is compiled from Swift. `npm run tauri build` produces `QuickClipper.app` and a `.dmg` in `src-tauri/target/release/bundle/`.

## Local development

```powershell
npm ci
npm run tauri dev
```

## Build

```powershell
npm run build
npm run tauri build
```

Installer output:

```text
src-tauri\target\release\bundle\nsis\QuickClipper_0.1.0_x64-setup.exe
src-tauri\target\release\bundle\msi\QuickClipper_0.1.0_x64_en-US.msi
```

Desktop helper shortcut:

```text
C:\Users\David\Desktop\Build Install Launch QuickClipper.lnk
```

The shortcut runs `scripts\BuildInstallLaunch.ps1`, builds the Tauri app, writes `latest.json`, opens the bundle folder, runs the installer, and launches QuickClipper.

## GitHub releases and updates

The release workflow builds signed Tauri installers and publishes updater artifacts to GitHub Releases. Configure these GitHub secrets:

```powershell
TAURI_SIGNING_PRIVATE_KEY
TAURI_SIGNING_PRIVATE_KEY_PASSWORD
```

Create a tag like `v0.1.0` or run the `Release` workflow manually. The workflow uploads NSIS/MSI installers, signatures, and `latest.json`.

Existing Tauri installs can auto-update from:

```text
https://github.com/daveranan/clipper/releases/latest/download/latest.json
```

Existing WPF/Velopack installs will not auto-update from Tauri's `latest.json`. Those users need a one-time WPF/Velopack bridge release that launches the new Tauri installer, or they need to install the new Tauri build manually once.
