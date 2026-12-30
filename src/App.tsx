import { useCallback, useEffect, useEffectEvent, useMemo, useRef, useState } from 'react'
import type { PointerEvent as ReactPointerEvent } from 'react'
import { convertFileSrc, invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import type { DragDropEvent } from '@tauri-apps/api/webview'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { isPermissionGranted, requestPermission, sendNotification } from '@tauri-apps/plugin-notification'
import { relaunch } from '@tauri-apps/plugin-process'
import { check } from '@tauri-apps/plugin-updater'
import {
  Aperture,
  Camera,
  ChevronLeft,
  ChevronRight,
  Copy,
  Crop as CropIcon,
  FastForward,
  Film,
  FolderOpen,
  Gauge,
  Clipboard,
  Link2,
  Magnet,
  Maximize2,
  Minimize2,
  Minus,
  Pause,
  Play,
  Plus,
  Radio,
  RotateCcw,
  Scissors,
  Settings2,
  SkipBack,
  SkipForward,
  Square,
  Timer,
  Upload,
  Redo2,
  Trash2,
  Undo2,
} from 'lucide-react'
import { RecordingPicker, type Choice } from './RecordingPicker'
import { RecordingRecovery, type InterruptedRecording } from './RecordingRecovery'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Select } from '@/components/ui/select'
import { Separator } from '@/components/ui/separator'
import type { AppSettings, BenchmarkResult, Crop, CutRange, ExportRequest, ExportResult, PreviewCache, RecordingRequest, VideoInfo } from '@/types'
import type { WaveformPeakData } from '@/types'
import {
  actualSizeViewer,
  canvasBackingSize,
  clampCropRect,
  fitViewer,
  initialViewerView,
  panViewer,
  resizeViewer,
  resizeRectWithLockedAspect,
  sourceRectToViewport,
  viewportToSource,
  zoomViewerAt,
} from '@/viewerGeometry'
import type { ViewerPoint, ViewerSize, ViewerView } from '@/viewerGeometry'
import {
  MAX_SPEED,
  MIN_SPEED,
  adjacentSourceFrame,
  applySpeedRange,
  buildTimelineSegments,
  effectiveVideoFrameRate,
  keptSourceInRange,
  segmentsDuration,
  sourceEndForKeptDuration,
  sourceToTimelineTime,
  speedAtSource,
  timelineToSourceTime,
  isCurrentFrameRequest,
  isVideoSettledForFrame,
  normalizeSourceToSegments,
  planSeekedFollowUp,
  planVideoSeek,
  canSeekVideo,
  resolvePreviewStillPath,
  sampleSegmentFrames,
  selectViewerDrawSource,
  sourceToEditedTime,
  timelineDurationForEdited,
  videoFrameSeekTime,
} from '@/viewerMedia'
import type { SpeedRange, TimelineFrameSegment } from '@/viewerMedia'
import { runExportJob } from '@/exportJob'
import type { ExportOperation } from '@/exportJob'
import { reduceFileDropEvent } from '@/fileDrop'
import type { FileDropOverlayState } from '@/fileDrop'

// Chromium (WebView2) rejects playbackRate outside this band; faster previews seek instead.
const MIN_MEDIA_RATE = 0.0625
const MAX_MEDIA_RATE = 16

const isWindows = typeof navigator !== 'undefined' && /Windows/.test(navigator.userAgent)
const isMac = typeof navigator !== 'undefined' && /Mac/.test(navigator.userAgent)

const defaultSettings: AppSettings = {
  saveFolder: '',
  ffmpegPath: 'ffmpeg',
  frameRate: 30,
  captureBackend: 'desktopDuplication',
  maxMegabytes: 9.8,
  sizeCapEnabled: true,
  qualityTargetKbps: 10000,
  exportEncoderKey: 'x264-medium',
  exportBitrateScale: 1,
  audioGainDb: 0,
  unsupportedEncoderKeys: [],
  encoderBenchmarks: [],
  includeVideo: true,
  includeAudio: true,
  bestAudio: true,
  audioQuality: 'best',
  audioDeviceName: '',
  startWithWindows: true,
  startHiddenInTray: true,
  recordHotkey: isMac ? 'Control+Shift+R' : 'Super+Shift+R',
  pickerHotkey: isWindows ? 'Ctrl+Shift+3' : '',
  alternatePickerHotkey: isWindows ? 'Win+Shift+3' : '',
  resetHotkey: isMac ? 'Control+Shift+4' : 'Super+Shift+4',
  githubRepositoryUrl: 'https://github.com/daveranan/clipper',
}

const encoders = [
  ['x264-medium', 'H.264 Medium'],
  ['x264-slow', 'H.264 Slow'],
  ['x264-veryslow', 'H.264 Veryslow'],
  ['x265-medium', 'H.265 Medium'],
  ['x265-slow', 'H.265 Slow'],
  ...(isMac
    ? ([
        ['h264-videotoolbox', 'H.264 VideoToolbox'],
        ['hevc-videotoolbox', 'H.265 VideoToolbox'],
      ] as const)
    : ([
        ['h264-nvenc-fast', 'H.264 NVENC Fast'],
        ['h264-nvenc-balanced', 'H.264 NVENC Balanced'],
        ['h264-nvenc', 'H.264 NVENC Quality'],
        ['h264-nvenc-max', 'H.264 NVENC Max'],
        ['hevc-nvenc-fast', 'H.265 NVENC Fast'],
        ['hevc-nvenc', 'H.265 NVENC Quality'],
        ['hevc-nvenc-max', 'H.265 NVENC Max'],
      ] as const)),
] as const

type TimelineDragState =
  | { mode: 'seek'; element: HTMLElement }
  | { mode: 'trim-start' | 'trim-end'; element: HTMLElement; track: TimelineTrack; timelineAnchor: number; sourceAnchor: number; timelineOffsetAnchor: number; speed: number }
  | { mode: 'cut-start' | 'cut-end'; element: HTMLElement; cutIndex: number; track: TimelineTrack; timelineAnchor: number; sourceAnchor: number; speed: number }
  | { mode: 'pan'; element: HTMLElement; startX: number; startTimelineStart: number }
  | { mode: 'marquee'; element: HTMLElement; startX: number; startY: number; currentX: number; currentY: number }

type TimelineDragInput =
  | { mode: 'seek' }
  | { mode: 'trim-start' | 'trim-end'; track: TimelineTrack; sourceAnchor: number; speed: number }
  | { mode: 'cut-start' | 'cut-end'; cutIndex: number; track: TimelineTrack; sourceAnchor: number; speed: number }
  | { mode: 'pan'; startX: number; startTimelineStart: number }

type TimelineTrack = 'video' | 'audio'
type ClipSelection = { track: TimelineTrack; index: number }
type SelectedClip = ClipSelection | null
type DisplayClip = TimelineFrameSegment
type MarqueeSelection = { startX: number; startY: number; currentX: number; currentY: number } | null
type EditSnapshot = {
  trimStart: number
  trimEnd: number
  timelineOffset: number
  audioTrimStart: number
  audioTrimEnd: number
  audioTimelineOffset: number
  cuts: CutRange[]
  audioCuts: CutRange[]
  speedRanges: SpeedRange[]
  crop: Crop
  outputWidth: number
  outputHeight: number
  autoFit720: boolean
  audioGainDb: number
}

function App() {
  const params = new URLSearchParams(window.location.search)
  if (params.get('picker') === '1') {
    document.documentElement.classList.add('transparent-window')
    return <RecordingPicker
      x={Number(params.get('x'))} y={Number(params.get('y'))}
      fps={Number(params.get('fps'))} shortcut={params.get('shortcut') ?? ''}
      choose={choice => { void invoke('finish_recording_picker', { choice }) }}
    />
  }
  if (params.get('selector') === '1') {
    document.documentElement.classList.add('transparent-window')
    return <RegionSelector />
  }
  if (params.get('overlay') === '1') {
    document.documentElement.classList.add('transparent-window')
    return <RecordingOverlay />
  }

  return <MainApp />
}

type HotkeyStatus = { active: [string, string, string, string], errors: string[] }

function hotkeyLabel(value: string) {
  return value.replace(/Super/gi, isMac ? 'Cmd' : 'Win').replace(/Control/gi, 'Ctrl').replace(/Digit(\d)/g, '$1')
}

const commandLabel = isMac ? 'Cmd' : 'Ctrl'

function MainApp() {
  const [hotkeys, setHotkeys] = useState<HotkeyStatus>({ active: ['', '', '', ''], errors: [] })
  const [settingsError, setSettingsError] = useState('')
  const [areaKey, primaryPickerKey, resetKey, alternatePickerKey] = hotkeys.active.map(hotkeyLabel)
  const pickerKey = primaryPickerKey || alternatePickerKey
  const recordKey = isWindows ? pickerKey : areaKey
  const [settings, setSettings] = useState<AppSettings>(defaultSettings)
  const [clip, setClip] = useState<VideoInfo | null>(null)
  const [preview, setPreview] = useState<PreviewCache | null>(null)
  const [playbackPath, setPlaybackPath] = useState<string | null>(null)
  const [exactFrame, setExactFrame] = useState<string | null>(null)
  const [status, setStatus] = useState('Ready')
  const [isPreparing, setIsPreparing] = useState(false)
  const [isExporting, setIsExporting] = useState(false)
  const [isStoppingExport, setIsStoppingExport] = useState(false)
  const [isCopyingFrame, setIsCopyingFrame] = useState(false)
  const exportOperationRef = useRef<ExportOperation | null>(null)
  const copyingFrameRef = useRef(false)
  const [isCheckingUpdate, setIsCheckingUpdate] = useState(false)
  const recordingBusy = useRef(false)
  const startingCapture = useRef(false)
  const stopAfterStart = useRef(false)
  const activeRequest = useRef<RecordingRequest | null>(null)
  const [isRecording, setIsRecording] = useState(false)
  const [isPlaying, setIsPlaying] = useState(false)
  const [audioDevices, setAudioDevices] = useState<string[]>([])
  const [benchmarkResults, setBenchmarkResults] = useState<BenchmarkResult[]>([])
  const [lastExport, setLastExport] = useState<ExportResult | null>(null)
  const [waveform, setWaveform] = useState<WaveformPeakData | null>(null)
  const [currentTime, setCurrentTime] = useState(0)
  const [trimStart, setTrimStart] = useState(0)
  const [trimEnd, setTrimEnd] = useState(0)
  const [audioTrimStart, setAudioTrimStart] = useState(0)
  const [audioTrimEnd, setAudioTrimEnd] = useState(0)
  const [crop, setCrop] = useState<Crop>({ x: 0, y: 0, width: 1280, height: 720 })
  const [outputWidth, setOutputWidth] = useState(1280)
  const [outputHeight, setOutputHeight] = useState(720)
  const [autoFit720, setAutoFit720] = useState(false)
  const [cuts, setCuts] = useState<CutRange[]>([])
  const [audioCuts, setAudioCuts] = useState<CutRange[]>([])
  const [speedRanges, setSpeedRanges] = useState<SpeedRange[]>([])
  const [speedMarkStart, setSpeedMarkStart] = useState<number | null>(null)
  const [speedMarkEnd, setSpeedMarkEnd] = useState<number | null>(null)
  const [speedText, setSpeedText] = useState('4')
  const [speedLengthText, setSpeedLengthText] = useState('')
  const [speedLastEdited, setSpeedLastEdited] = useState<'speed' | 'length'>('speed')
  const [speedMuteAudio, setSpeedMuteAudio] = useState(true)
  const [pendingCutStart, setPendingCutStart] = useState<number | null>(null)
  const [recordingRegion, setRecordingRegion] = useState({ x: 0, y: 0, width: 1280, height: 720 })
  const [timelineZoom, setTimelineZoom] = useState(1)
  const [timelineStart, setTimelineStart] = useState(0)
  const [timelineOffset, setTimelineOffset] = useState(0)
  const [audioTimelineOffset, setAudioTimelineOffset] = useState(0)
  const [selectedClip, setSelectedClip] = useState<SelectedClip>(null)
  const [selectedClips, setSelectedClips] = useState<ClipSelection[]>([])
  const [marqueeSelection, setMarqueeSelection] = useState<MarqueeSelection>(null)
  const [isTimelinePanning, setIsTimelinePanning] = useState(false)
  const [, setIsTimelinePreviewing] = useState(false)
  const [isCScrubbing, setIsCScrubbing] = useState(false)
  const [snappingEnabled, setSnappingEnabled] = useState(true)
  const [syncLinked, setSyncLinked] = useState(true)
  const [settingsOpen, setSettingsOpen] = useState(false)
  const [interrupted, setInterrupted] = useState<InterruptedRecording[]>([])
  const [recoveryOpen, setRecoveryOpen] = useState(false)
  const [fileDropOverlay, setFileDropOverlay] = useState<FileDropOverlayState>(null)
  const fileDropOverlayRef = useRef<FileDropOverlayState>(null)
  const [isGeneratingWaveform, setIsGeneratingWaveform] = useState(false)
  const [suppressProxyCache, setSuppressProxyCache] = useState(false)
  const [lockedTimelineDuration, setLockedTimelineDuration] = useState<number | null>(null)
  const frameRequestRef = useRef(0)
  const openRequestRef = useRef(0)
  const clipEpochRef = useRef(0)
  const currentTimeRef = useRef(0)
  const exactFramePendingRef = useRef(false)
  const expectedVideoTimeRef = useRef<number | null>(null)
  const pendingVideoSeekRef = useRef<number | null>(null)
  const isStepRepeatingRef = useRef(false)
  const stepVideoFrameCallbackRef = useRef<number | null>(null)
  const timelineDragRef = useRef<TimelineDragState | null>(null)
  const timelineSurfaceRef = useRef<HTMLDivElement | null>(null)
  const cScrubModeRef = useRef(false)
  const cutPress = useRef<{ started: number, travel: number } | null>(null)
  const exactFrameAfterDragRef = useRef(false)
  const exactFrameAfterStepRef = useRef(false)
  const audioMutedForSourceRef = useRef<(sourceTime: number) => boolean>(() => false)
  const editHistoryRef = useRef<{ past: EditSnapshot[]; future: EditSnapshot[]; activeLabel: string | null }>({ past: [], future: [], activeLabel: null })
  const [historyState, setHistoryState] = useState({ canUndo: false, canRedo: false })
  const playbackRef = useRef<HTMLVideoElement | null>(null)
  const viewerCanvasRef = useRef<HTMLCanvasElement | null>(null)
  const viewerSurfaceRef = useRef<HTMLDivElement | null>(null)
  const viewerStillRef = useRef<HTMLImageElement | null>(null)
  const [viewerMediaSize, setViewerMediaSize] = useState<{ width: number; height: number } | null>(null)
  const [viewerSize, setViewerSize] = useState<{ width: number; height: number } | null>(null)
  const [viewerView, setViewerView] = useState<ViewerView>(initialViewerView)
  const viewerViewRef = useRef<ViewerView>(initialViewerView)
  const previousViewerSizeRef = useRef<ViewerSize | null>(null)
  const viewerClipIdRef = useRef<string | null>(null)
  const viewerPanRef = useRef<{ pointerId: number; x: number; y: number } | null>(null)
  const [isViewerPanning, setIsViewerPanning] = useState(false)
  const [isViewerFullscreen, setIsViewerFullscreen] = useState(false)
  const [viewerDrawTick, setViewerDrawTick] = useState(0)
  const bumpViewerDraw = useCallback(() => setViewerDrawTick((value) => value + 1), [])
  const viewerHasContentRef = useRef(false)
  const toggleRecordingRef = useRef<(mode?: 'area' | 'picker') => void>(() => undefined)
  const resetRecordingRef = useRef<() => void>(() => undefined)

  const refreshRecovery = useCallback(() => {
    void tauriInvoke<InterruptedRecording[]>('interrupted_recordings')
      .then(setInterrupted)
      .catch(error => setStatus(`Could not check recording recovery. ${shortError(error)}`))
  }, [])

  useEffect(() => {
    if (!canUseTauri()) {
      setStatus('Browser preview')
      return
    }

    refreshRecovery()
    void tauriInvoke<HotkeyStatus>('hotkey_status')
      .then(setHotkeys)
      .catch(error => setStatus(shortError(error)))
    tauriInvoke<AppSettings>('load_settings')
      .then(async (loaded) => {
        const nextSettings = { ...defaultSettings, ...loaded }
        try {
          await tauriInvoke('set_start_at_login', { enabled: nextSettings.startWithWindows })
        } catch (error) {
          setStatus(`Startup unavailable: ${shortError(error)}`)
        }
        setSettings(nextSettings)
      })
      .catch((error) => setStatus(shortError(error)))
  }, [refreshRecovery])

  useEffect(() => {
    currentTimeRef.current = currentTime
  }, [currentTime])

  const clipName = clip ? fileName(clip.originalPath) : 'No clip'
  const effectiveFrameRate = useMemo(
    () => effectiveVideoFrameRate(clip?.frameRate, settings.frameRate),
    [clip?.frameRate, settings.frameRate],
  )
  // Edited (output) lengths, after cuts and speed changes.
  const keptSeconds = useMemo(
    () => segmentsDuration(buildDisplayClips(trimStart, trimEnd, cuts, 0, speedRanges)),
    [cuts, speedRanges, trimEnd, trimStart],
  )

  const audioKeptSeconds = useMemo(
    () => segmentsDuration(buildDisplayClips(audioTrimStart, audioTrimEnd, audioCuts, 0, speedRanges)),
    [audioCuts, audioTrimEnd, audioTrimStart, speedRanges],
  )

  const timelineDuration = useMemo(
    () => (clip
      ? (lockedTimelineDuration ?? timelineDurationForEdited(keptSeconds, timelineOffset, audioKeptSeconds, audioTimelineOffset))
      : 1),
    [audioKeptSeconds, audioTimelineOffset, clip, keptSeconds, lockedTimelineDuration, timelineOffset],
  )

  useEffect(() => {
    const span = timelineDuration / Math.max(1, timelineZoom)
    setTimelineStart((value) => clamp(value, 0, Math.max(0, timelineDuration - span)))
  }, [timelineDuration, timelineZoom])

  const cancelStepVideoFrameCallback = useCallback(() => {
    const media = playbackRef.current
    if (stepVideoFrameCallbackRef.current !== null && media && typeof media.cancelVideoFrameCallback === 'function') {
      media.cancelVideoFrameCallback(stepVideoFrameCallbackRef.current)
    }
    stepVideoFrameCallbackRef.current = null
  }, [])

  useEffect(() => () => cancelStepVideoFrameCallback(), [cancelStepVideoFrameCallback])

  useEffect(() => {
    if (!isPlaying || !clip) {
      playbackRef.current?.pause()
      return
    }

    cancelStepVideoFrameCallback()
    pendingVideoSeekRef.current = null
    expectedVideoTimeRef.current = null
    isStepRepeatingRef.current = false
    const media = playbackRef.current
    const startTime = currentTimeRef.current
    const playableSegments = buildDisplayClips(trimStart, trimEnd, cuts, 0, speedRanges)
    const lastPlayableEnd = playableSegments[playableSegments.length - 1]?.sourceEnd ?? trimEnd
    const startPlayback = () => {
      media?.play().catch((error) => {
        if (!isInterruptedPlaybackError(error)) {
          setStatus(shortError(error))
        }
      })
    }
    // Above MAX_MEDIA_RATE the video stays paused and the loop seeks it forward instead.
    let manualDrive = false
    if (media) {
      const startSpeed = speedAtSource(startTime, playableSegments)
      media.muted = audioMutedForSourceRef.current(startTime)
      media.volume = 1
      if (Math.abs(media.currentTime - startTime) > 0.15) {
        media.currentTime = startTime
      }
      if (startSpeed > MAX_MEDIA_RATE) {
        manualDrive = true
        media.muted = true
      } else {
        media.playbackRate = Math.max(MIN_MEDIA_RATE, startSpeed)
        startPlayback()
      }
    }

    let frame = 0
    let lastTickAt = performance.now()
    let lastUiUpdateAt = 0
    const tick = () => {
      const now = performance.now()
      const deltaSeconds = Math.min(0.25, (now - lastTickAt) / 1000)
      lastTickAt = now
      const previous = currentTimeRef.current
      const segment = playableSegments.find((item) => previous >= item.sourceStart && previous < item.sourceEnd)
      const speed = segment?.speed ?? 1
      let rawNext: number
      if (speed > MAX_MEDIA_RATE) {
        if (!manualDrive) {
          manualDrive = true
          media?.pause()
        }
        rawNext = Math.min(segment ? segment.sourceEnd : trimEnd, previous + deltaSeconds * speed)
      } else {
        const rate = Math.max(MIN_MEDIA_RATE, speed)
        if (media && media.playbackRate !== rate) {
          media.playbackRate = rate
        }
        if (manualDrive) {
          manualDrive = false
          if (media) {
            media.currentTime = previous
            startPlayback()
          }
        }
        rawNext = media && !Number.isNaN(media.currentTime) ? media.currentTime : previous + deltaSeconds * speed
      }
      const next = nextPlayableSourceTime(previous, rawNext, cuts, trimStart, trimEnd)
      if (media) {
        if (manualDrive) {
          if (!media.seeking) {
            media.currentTime = next
          }
        } else if (Math.abs(media.currentTime - next) > 0.04) {
          media.currentTime = next
        }
        media.muted = manualDrive || audioMutedForSourceRef.current(next)
      }
      if (next >= lastPlayableEnd) {
        currentTimeRef.current = lastPlayableEnd
        setCurrentTime(lastPlayableEnd)
        setIsPlaying(false)
        media?.pause()
        return
      }
      currentTimeRef.current = next
      if (now - lastUiUpdateAt >= 1000 / 30) {
        lastUiUpdateAt = now
        setCurrentTime(next)
      }
      frame = requestAnimationFrame(tick)
    }
    frame = requestAnimationFrame(tick)
    return () => {
      cancelAnimationFrame(frame)
      media?.pause()
      if (media) {
        media.playbackRate = 1
      }
    }
  }, [cancelStepVideoFrameCallback, clip, cuts, isPlaying, speedRanges, trimEnd, trimStart])

  const previewSrc = useMemo(() => {
    const resolved = resolvePreviewStillPath({
      isPlaying,
      exactFrame,
      suppressProxyCache,
      currentTime,
      preview,
    })
    return resolved ? convertFileSrc(resolved) : null
  }, [currentTime, exactFrame, isPlaying, preview, suppressProxyCache])
  const clipMediaSrc = useMemo(() => (playbackPath ? convertFileSrc(playbackPath) : null), [playbackPath])

  useEffect(() => {
    const media = playbackRef.current
    if (!media || !clipMediaSrc) {
      return
    }
    media.load()
    media.currentTime = currentTimeRef.current
  }, [clipMediaSrc])

  const viewerSourceSize = useMemo(
    () => clip ? { width: clip.width, height: clip.height } : viewerMediaSize,
    [clip, viewerMediaSize],
  )

  useEffect(() => {
    viewerViewRef.current = viewerView
  }, [viewerView])

  useEffect(() => {
    const surface = viewerSurfaceRef.current
    if (!surface) {
      return
    }
    const measure = () => setViewerSize({ width: surface.clientWidth, height: surface.clientHeight })
    measure()
    if (typeof ResizeObserver === 'undefined') {
      return
    }
    const observer = new ResizeObserver(measure)
    observer.observe(surface)
    return () => observer.disconnect()
  }, [])

  useEffect(() => {
    if (!viewerSize || !viewerSourceSize) {
      return
    }
    const previousSize = previousViewerSizeRef.current ?? viewerSize
    const clipId = clip?.id ?? null
    const nextView = viewerClipIdRef.current !== clipId
      ? fitViewer(viewerSize, viewerSourceSize)
      : resizeViewer(viewerViewRef.current, previousSize, viewerSize, viewerSourceSize)
    viewerClipIdRef.current = clipId
    previousViewerSizeRef.current = viewerSize
    viewerViewRef.current = nextView
    setViewerView(nextView)
  }, [clip?.id, viewerSize, viewerSourceSize])

  useEffect(() => {
    const canvas = viewerCanvasRef.current
    if (!canvas || !viewerSize || viewerSize.width <= 0 || viewerSize.height <= 0) {
      return
    }
    const { width, height } = canvasBackingSize(viewerSize, window.devicePixelRatio)
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width
      canvas.height = height
      viewerHasContentRef.current = false
    }
    bumpViewerDraw()
  }, [bumpViewerDraw, viewerSize])

  useEffect(() => {
    setViewerMediaSize(null)
    // New source: the old painted frame belongs to the previous clip.
    viewerHasContentRef.current = false
  }, [clipMediaSrc])

  const paintCanvasSource = useCallback((source: CanvasImageSource) => {
    const canvas = viewerCanvasRef.current
    const sourceSize = viewerSourceSize
    const viewportSize = viewerSize
    if (!canvas || !sourceSize || !viewportSize || canvas.width === 0 || canvas.height === 0) {
      return
    }
    const context = canvas.getContext('2d')
    if (!context) {
      return
    }
    const view = viewerViewRef.current
    const backingScaleX = canvas.width / Math.max(1, viewportSize.width)
    const backingScaleY = canvas.height / Math.max(1, viewportSize.height)
    context.setTransform(1, 0, 0, 1, 0, 0)
    context.clearRect(0, 0, canvas.width, canvas.height)
    context.imageSmoothingEnabled = true
    context.imageSmoothingQuality = 'high'
    context.setTransform(
      backingScaleX * view.scale,
      0,
      0,
      backingScaleY * view.scale,
      backingScaleX * view.offsetX,
      backingScaleY * view.offsetY,
    )
    context.drawImage(source, 0, 0, sourceSize.width, sourceSize.height)
    viewerHasContentRef.current = true
  }, [viewerSize, viewerSourceSize])

  const drawViewerFrame = useCallback(() => {
    const canvas = viewerCanvasRef.current
    const sourceSize = viewerSourceSize
    const viewportSize = viewerSize
    if (!canvas || !sourceSize || !viewportSize || canvas.width === 0 || canvas.height === 0) {
      return
    }
    const context = canvas.getContext('2d')
    if (!context) {
      return
    }
    const video = playbackRef.current
    const still = viewerStillRef.current
    const videoDrawable = Boolean(video && video.readyState >= 2 && video.videoWidth > 0)
    const stillDrawable = Boolean(still && still.complete && still.naturalWidth > 0)
    const videoDuration = video && Number.isFinite(video.duration) && video.duration > 0 ? video.duration : null
    const expectedVideoTime = expectedVideoTimeRef.current
      ?? (videoDuration !== null ? Math.min(currentTimeRef.current, videoDuration) : currentTimeRef.current)
    // True once the video has settled on the requested time (seek finished,
    // no seek in flight). Its frame is native resolution, so a settled video
    // is the highest-quality paused preview available.
    const videoCurrent =
      videoDrawable &&
      video !== null &&
      !video.seeking &&
      isVideoSettledForFrame(
        video.currentTime,
        expectedVideoTime,
        effectiveFrameRate,
        suppressProxyCache && !exactFramePendingRef.current,
      )
    const sourceChoice = selectViewerDrawSource({
      isPlaying,
      isCScrubbing,
      exactFrameReady: Boolean(exactFrame),
      exactFramePending: exactFramePendingRef.current,
      suppressProxyCache,
      videoDrawable,
      videoCurrent,
      stillDrawable,
      hasPaintedContent: viewerHasContentRef.current,
    })
    if (sourceChoice === 'video' && video) {
      paintCanvasSource(video)
    } else if (sourceChoice === 'still' && still) {
      paintCanvasSource(still)
    } else if (sourceChoice === 'clear') {
      context.setTransform(1, 0, 0, 1, 0, 0)
      context.clearRect(0, 0, canvas.width, canvas.height)
    }
    // 'hold' skips drawing so the canvas preserves the last valid true frame without flashing.
  }, [effectiveFrameRate, exactFrame, isCScrubbing, isPlaying, paintCanvasSource, suppressProxyCache, viewerSize, viewerSourceSize])

  useEffect(() => {
    const media = playbackRef.current
    if (!isPlaying || !media) {
      return
    }
    let cancelled = false
    let animationFrame = 0
    let videoFrame = 0
    if (typeof media.requestVideoFrameCallback === 'function') {
      const tick = () => {
        if (cancelled) {
          return
        }
        drawViewerFrame()
        videoFrame = media.requestVideoFrameCallback(tick)
      }
      videoFrame = media.requestVideoFrameCallback(tick)
    } else {
      const tick = () => {
        if (cancelled) {
          return
        }
        drawViewerFrame()
        animationFrame = requestAnimationFrame(tick)
      }
      animationFrame = requestAnimationFrame(tick)
    }
    return () => {
      cancelled = true
      cancelAnimationFrame(animationFrame)
      if (videoFrame && typeof media.cancelVideoFrameCallback === 'function') {
        media.cancelVideoFrameCallback(videoFrame)
      }
    }
  }, [drawViewerFrame, isPlaying])

  useEffect(() => {
    if (isPlaying) {
      return
    }
    const frame = requestAnimationFrame(drawViewerFrame)
    return () => cancelAnimationFrame(frame)
  }, [clipMediaSrc, drawViewerFrame, isCScrubbing, isPlaying, previewSrc, suppressProxyCache, viewerDrawTick, viewerMediaSize, viewerSize, viewerView])

  const commitViewerView = useCallback((update: (current: ViewerView) => ViewerView) => {
    setViewerView((current) => {
      const next = update(current)
      viewerViewRef.current = next
      return next
    })
  }, [])

  const zoomViewerBy = useCallback((factor: number, anchor?: ViewerPoint) => {
    if (!viewerSize || !viewerSourceSize) {
      return
    }
    const zoomAnchor = anchor ?? { x: viewerSize.width / 2, y: viewerSize.height / 2 }
    commitViewerView((current) => zoomViewerAt(current, zoomAnchor, current.scale * factor, viewerSize, viewerSourceSize))
  }, [commitViewerView, viewerSize, viewerSourceSize])

  const resetViewer = useCallback(() => {
    if (!viewerSize || !viewerSourceSize) {
      return
    }
    commitViewerView(() => fitViewer(viewerSize, viewerSourceSize))
  }, [commitViewerView, viewerSize, viewerSourceSize])

  const showViewerActualSize = useCallback(() => {
    if (!viewerSize || !viewerSourceSize) {
      return
    }
    commitViewerView(() => actualSizeViewer(viewerSize, viewerSourceSize))
  }, [commitViewerView, viewerSize, viewerSourceSize])

  const toggleViewerFullscreen = useCallback(() => {
    if (!viewerSourceSize) {
      return
    }
    const next = !isViewerFullscreen
    resetViewer()
    setIsViewerFullscreen(next)
    if (canUseTauri()) {
      void getCurrentWindow().setFullscreen(next).catch(() => undefined)
    }
  }, [isViewerFullscreen, resetViewer, viewerSourceSize])

  const exitViewerFullscreen = useCallback(() => {
    if (!isViewerFullscreen) {
      return
    }
    resetViewer()
    setIsViewerFullscreen(false)
    if (canUseTauri()) {
      void getCurrentWindow().setFullscreen(false).catch(() => undefined)
    }
  }, [isViewerFullscreen, resetViewer])

  useEffect(() => {
    const surface = viewerSurfaceRef.current
    if (!surface || !viewerSize || !viewerSourceSize) {
      return
    }
    const onWheel = (event: WheelEvent) => {
      event.preventDefault()
      const rect = surface.getBoundingClientRect()
      const anchor = { x: event.clientX - rect.left, y: event.clientY - rect.top }
      const deltaPixels = event.deltaY * (event.deltaMode === WheelEvent.DOM_DELTA_LINE ? 16 : event.deltaMode === WheelEvent.DOM_DELTA_PAGE ? rect.height : 1)
      const factor = clamp(Math.exp(-deltaPixels * 0.0015), 0.8, 1.25)
      zoomViewerBy(factor, anchor)
    }
    const onAuxClick = (event: MouseEvent) => {
      if (event.button === 1) {
        event.preventDefault()
      }
    }
    surface.addEventListener('wheel', onWheel, { passive: false })
    surface.addEventListener('auxclick', onAuxClick)
    return () => {
      surface.removeEventListener('wheel', onWheel)
      surface.removeEventListener('auxclick', onAuxClick)
    }
  }, [viewerSize, viewerSourceSize, zoomViewerBy])

  const beginViewerPan = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 1 || !viewerSourceSize) {
      return
    }
    event.preventDefault()
    viewerPanRef.current = { pointerId: event.pointerId, x: event.clientX, y: event.clientY }
    setIsViewerPanning(true)
    event.currentTarget.setPointerCapture(event.pointerId)
  }

  const moveViewerPan = (event: ReactPointerEvent<HTMLDivElement>) => {
    const pan = viewerPanRef.current
    if (!pan || pan.pointerId !== event.pointerId) {
      return
    }
    const delta = { x: event.clientX - pan.x, y: event.clientY - pan.y }
    pan.x = event.clientX
    pan.y = event.clientY
    commitViewerView((current) => panViewer(current, delta))
  }

  const endViewerPan = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (viewerPanRef.current?.pointerId !== event.pointerId) {
      return
    }
    viewerPanRef.current = null
    setIsViewerPanning(false)
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  const qualityMaxSeconds = useMemo(() => {
    const audioKbps = settings.includeAudio
      ? settings.includeVideo
        ? settings.audioQuality === 'standard' ? 160 : 320
        : settings.audioQuality === 'best' ? 2304 : settings.audioQuality === 'optimized' ? 1536 : 1412
      : 0
    const pixels = Math.max(1, outputWidth * outputHeight)
    const scale = pixels / (1920 * 1080)
    const videoKbps = settings.includeVideo ? Math.max(1200, Math.min(settings.qualityTargetKbps, Math.round(settings.qualityTargetKbps * scale))) : 0
    return (settings.maxMegabytes * 8192 * 0.985) / Math.max(1, videoKbps + audioKbps)
  }, [outputHeight, outputWidth, settings.audioQuality, settings.includeAudio, settings.includeVideo, settings.maxMegabytes, settings.qualityTargetKbps])

  const timelineViewport = useMemo(() => {
    const duration = timelineDuration
    const span = duration / Math.max(1, timelineZoom)
    const start = clamp(timelineStart, 0, Math.max(0, duration - span))
    return {
      start,
      end: start + span,
      duration,
      sourceDuration: clip?.durationSeconds ?? 0,
      span,
    }
  }, [clip?.durationSeconds, timelineDuration, timelineStart, timelineZoom])

  const videoClipSegments = useMemo(() => {
    if (!clip) {
      return []
    }
    return buildDisplayClips(trimStart, trimEnd, cuts, timelineOffset, speedRanges)
  }, [clip, cuts, speedRanges, timelineOffset, trimEnd, trimStart])

  const editedCurrentTime = useMemo(
    () => (clip ? sourceToEditedTime(currentTime, videoClipSegments) : 0),
    [clip, currentTime, videoClipSegments],
  )

  const audioClipSegments = useMemo(() => {
    if (!clip) {
      return []
    }
    return buildDisplayClips(audioTrimStart, audioTrimEnd, audioCuts, audioTimelineOffset, speedRanges)
  }, [audioCuts, audioTimelineOffset, audioTrimEnd, audioTrimStart, clip, speedRanges])

  useEffect(() => {
    audioMutedForSourceRef.current = (sourceTime: number) => {
      if (!settings.includeAudio) {
        return true
      }
      if (speedRanges.some((range) => range.muteAudio && sourceTime >= range.start && sourceTime < range.end)) {
        return true
      }
      const timelineTime = sourceToTimelineTime(sourceTime, videoClipSegments)
      return !timelineHasClipAt(timelineTime, audioClipSegments)
    }
    if (playbackRef.current) {
      playbackRef.current.muted = audioMutedForSourceRef.current(currentTimeRef.current)
    }
  }, [audioClipSegments, currentTime, settings.includeAudio, speedRanges, videoClipSegments])

  const refreshHistoryState = () => {
    const history = editHistoryRef.current
    setHistoryState({ canUndo: history.past.length > 0, canRedo: history.future.length > 0 })
  }

  const { canUndo, canRedo } = historyState

  const clearClipSelection = () => {
    setSelectedClip(null)
    setSelectedClips([])
  }

  const selectClip = (selection: ClipSelection) => {
    setSelectedClip(selection)
    setSelectedClips([selection])
  }

  const currentEditSnapshot = (): EditSnapshot => ({
    trimStart,
    trimEnd,
    timelineOffset,
    audioTrimStart,
    audioTrimEnd,
    audioTimelineOffset,
    cuts: cloneCuts(cuts),
    audioCuts: cloneCuts(audioCuts),
    speedRanges: speedRanges.map((range) => ({ ...range })),
    crop: { ...crop },
    outputWidth,
    outputHeight,
    autoFit720,
    audioGainDb: settings.audioGainDb,
  })

  const applyEditSnapshot = (snapshot: EditSnapshot) => {
    setTrimStart(snapshot.trimStart)
    setTrimEnd(snapshot.trimEnd)
    setTimelineOffset(snapshot.timelineOffset)
    setAudioTrimStart(snapshot.audioTrimStart)
    setAudioTrimEnd(snapshot.audioTrimEnd)
    setAudioTimelineOffset(snapshot.audioTimelineOffset)
    setCuts(cloneCuts(snapshot.cuts))
    setAudioCuts(cloneCuts(snapshot.audioCuts))
    setSpeedRanges(snapshot.speedRanges.map((range) => ({ ...range })))
    setCrop({ ...snapshot.crop })
    setOutputWidth(snapshot.outputWidth)
    setOutputHeight(snapshot.outputHeight)
    setAutoFit720(snapshot.autoFit720)
    setSettings((value) => ({ ...value, audioGainDb: snapshot.audioGainDb }))
    clearClipSelection()
    setPendingCutStart(null)
    if (clip) {
      const nextSegments = buildDisplayClips(snapshot.trimStart, snapshot.trimEnd, snapshot.cuts, snapshot.timelineOffset, snapshot.speedRanges)
      const nextSource = nextSegments.length > 0
        ? normalizeSourceToSegments(currentTimeRef.current, nextSegments)
        : clamp(currentTimeRef.current, snapshot.trimStart, snapshot.trimEnd)
      currentTimeRef.current = nextSource
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      setCurrentTime(nextSource)
      const media = playbackRef.current
      if (media) {
        const videoDuration = Number.isFinite(media.duration) && media.duration > 0 ? media.duration : clip.durationSeconds
        media.currentTime = videoFrameSeekTime(nextSource, effectiveFrameRate, videoDuration)
      }
    }
  }

  const beginEdit = (label: string) => {
    const history = editHistoryRef.current
    if (history.activeLabel === label) {
      return
    }
    const snapshot = currentEditSnapshot()
    const last = history.past[history.past.length - 1]
    if (!last || !editSnapshotsEqual(last, snapshot)) {
      history.past = [...history.past.slice(-79), snapshot]
    }
    history.future = []
    history.activeLabel = label
    refreshHistoryState()
  }

  const finishEdit = () => {
    editHistoryRef.current.activeLabel = null
  }

  const undoEdit = () => {
    const history = editHistoryRef.current
    const previous = history.past[history.past.length - 1]
    if (!previous) {
      return
    }
    history.past = history.past.slice(0, -1)
    history.future = [currentEditSnapshot(), ...history.future].slice(0, 80)
    history.activeLabel = null
    applyEditSnapshot(previous)
    refreshHistoryState()
    setStatus('Undo')
  }

  const redoEdit = () => {
    const history = editHistoryRef.current
    const next = history.future[0]
    if (!next) {
      return
    }
    history.future = history.future.slice(1)
    history.past = [...history.past.slice(-79), currentEditSnapshot()]
    history.activeLabel = null
    applyEditSnapshot(next)
    refreshHistoryState()
    setStatus('Redo')
  }

  const clearExactFrame = () => {
    cancelStepVideoFrameCallback()
    frameRequestRef.current += 1
    exactFramePendingRef.current = false
    expectedVideoTimeRef.current = null
    pendingVideoSeekRef.current = null
    setSuppressProxyCache(false)
    setExactFrame(null)
  }

  const loadClip = useCallback(
    async (nextClip: VideoInfo) => {
      openRequestRef.current += 1
      const clipEpoch = ++clipEpochRef.current
      playbackRef.current?.pause()
      setIsPlaying(false)
      cancelStepVideoFrameCallback()
      frameRequestRef.current += 1
      exactFramePendingRef.current = false
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      isStepRepeatingRef.current = false
      viewerClipIdRef.current = null
      setClip(nextClip)
      setPreview(null)
      setPlaybackPath(null)
      setWaveform(null)
      setExactFrame(null)
      setSuppressProxyCache(false)
      setLockedTimelineDuration(null)
      setLastExport(null)
      setCurrentTime(0)
      setTrimStart(0)
      setTrimEnd(nextClip.durationSeconds)
      setTimelineOffset(0)
      setAudioTrimStart(0)
      setAudioTrimEnd(nextClip.durationSeconds)
      setAudioTimelineOffset(0)
      setCuts([])
      setAudioCuts([])
      setSpeedRanges([])
      setSpeedMarkStart(null)
      setSpeedMarkEnd(null)
      setPendingCutStart(null)
      clearClipSelection()
      setCrop({ x: 0, y: 0, width: nextClip.width, height: nextClip.height })
      setOutputWidth(makeEven(nextClip.width))
      setOutputHeight(makeEven(nextClip.height))
      setAutoFit720(false)
      setTimelineZoom(1)
      setTimelineStart(0)
      setSettings((value) => ({ ...value, audioGainDb: 0 }))
      editHistoryRef.current = { past: [], future: [], activeLabel: null }
      refreshHistoryState()
      setIsGeneratingWaveform(true)

      // Tell Rust to retire the previous workers before dispatching any new
      // jobs. Keep direct playback independent of thumbnail/proxy preparation.
      setIsPreparing(!nextClip.browserSafe)
      if (nextClip.browserSafe) {
        setPlaybackPath(nextClip.path)
        setStatus('Clip ready')
      }
      try {
        await tauriInvoke('begin_preview', { previewId: nextClip.id })
      } catch (error) {
        if (clipEpoch === clipEpochRef.current) {
          setIsGeneratingWaveform(false)
          setIsPreparing(false)
          setStatus(shortError(error))
        }
        return
      }
      if (clipEpoch !== clipEpochRef.current) return

      // Thumbnails and waveform fill in independently without blocking playback.
      void tauriInvoke<PreviewCache>('prepare_preview_cache', {
        previewId: nextClip.id,
        inputPath: nextClip.path,
        fps: 2,
        maxSeconds: nextClip.durationSeconds,
        settings,
      })
        .then((cache) => {
          if (clipEpoch === clipEpochRef.current) {
            setPreview(cache)
          }
        })
        .catch(() => {
          // Filmstrip thumbnails are optional; playback and editing still work.
        })

      void tauriInvoke<WaveformPeakData>('generate_waveform', {
        previewId: nextClip.id,
        inputPath: nextClip.path,
        points: clamp(Math.ceil(nextClip.durationSeconds * 600), 12000, 65536),
        settings,
      })
        .then((data) => {
          if (clipEpoch === clipEpochRef.current) {
            setWaveform(data)
          }
        })
        .catch(() => {
          // Waveform is optional; leave empty on failure.
        })
        .finally(() => {
          if (clipEpoch === clipEpochRef.current) {
            setIsGeneratingWaveform(false)
          }
        })

      if (nextClip.browserSafe) return

      setStatus('Preparing playback')
      try {
        const playback = await tauriInvoke<string>('prepare_playback_source', {
          previewId: nextClip.id,
          inputPath: nextClip.path,
          settings,
        })
        if (clipEpoch !== clipEpochRef.current) {
          return
        }
        setPlaybackPath(playback)
        setStatus('Clip ready')
      } catch (error) {
        if (clipEpoch === clipEpochRef.current) {
          setStatus(shortError(error))
        }
      } finally {
        if (clipEpoch === clipEpochRef.current) {
          setIsPreparing(false)
        }
      }
    },
    [cancelStepVideoFrameCallback, settings],
  )

  const showExactFrame = useCallback(
    async (time: number) => {
      if (!clip) {
        return
      }
      const clipEpoch = clipEpochRef.current
      const requestId = ++frameRequestRef.current
      const request = { clipEpoch, requestId, secondsAt: time }
      // Hold the current frame rather than dropping back to the 12fps proxy cache while extracting.
      exactFramePendingRef.current = true
      setSuppressProxyCache(true)
      try {
        const path = await tauriInvoke<string>('extract_exact_frame', {
          previewId: clip.id,
          inputPath: clip.path,
          secondsAt: time,
          settings,
        })
        if (isCurrentFrameRequest(request, clipEpochRef.current, frameRequestRef.current, currentTimeRef.current, effectiveFrameRate)) {
          exactFramePendingRef.current = false
          setExactFrame(path)
        }
      } catch (error) {
        if (isCurrentFrameRequest(request, clipEpochRef.current, frameRequestRef.current, currentTimeRef.current, effectiveFrameRate)) {
          exactFramePendingRef.current = false
          setSuppressProxyCache(false)
          setStatus(shortError(error))
          bumpViewerDraw()
        }
      }
    },
    [bumpViewerDraw, clip, effectiveFrameRate, settings],
  )
  const requestExactFrameFromKey = useEffectEvent((time: number) => {
    void showExactFrame(time)
  })

  const openVideo = async () => {
    const requestId = ++openRequestRef.current
    setStatus('Opening video')
    let nextClip: VideoInfo | null
    try {
      nextClip = await tauriInvoke<VideoInfo | null>('open_video_dialog', { settings })
    } catch (error) {
      if (requestId === openRequestRef.current) {
        setStatus(shortError(error))
      }
      return
    }
    if (requestId !== openRequestRef.current) {
      return
    }
    if (nextClip) {
      await loadClip(nextClip)
    } else {
      setStatus('Ready')
    }
  }

  const openVideoPath = async (path: string) => {
    const requestId = ++openRequestRef.current
    setSettingsOpen(false)
    setStatus(`Opening ${fileName(path)}`)
    void focusAppWindow().catch(() => undefined)
    let nextClip: VideoInfo
    try {
      nextClip = await tauriInvoke<VideoInfo>('open_video_path', { path, settings })
    } catch (error) {
      if (requestId === openRequestRef.current) {
        setStatus(shortError(error))
      }
      return
    }
    if (requestId !== openRequestRef.current) {
      return
    }
    await loadClip(nextClip)
  }

  const saveSettings = async () => {
    try {
      await tauriInvoke('set_start_at_login', { enabled: settings.startWithWindows })
      setHotkeys(await tauriInvoke<HotkeyStatus>('save_settings', { settings }))
      setSettingsError('')
      setSettingsOpen(false)
      setStatus('Settings saved')
    } catch (error) {
      setSettingsError(shortError(error))
      setStatus(shortError(error))
    }
  }

  const browseSaveFolder = async () => {
    try {
      const saveFolder = await tauriInvoke<string | null>('choose_save_folder', { current: settings.saveFolder })
      if (saveFolder) {
        setSettings((value) => ({ ...value, saveFolder }))
      }
    } catch (error) {
      setStatus(shortError(error))
    }
  }

  const browseFfmpeg = async () => {
    try {
      const ffmpegPath = await tauriInvoke<string | null>('choose_ffmpeg_path')
      if (ffmpegPath) {
        setSettings((value) => ({ ...value, ffmpegPath }))
      }
    } catch (error) {
      setStatus(shortError(error))
    }
  }

  const scanAudioDevices = async () => {
    try {
      const devices = await tauriInvoke<string[]>('list_audio_devices', { settings })
      setAudioDevices(devices)
      setStatus(devices.length > 0 ? `Found ${devices.length} audio devices` : 'No FFmpeg audio devices found')
    } catch (error) {
      setStatus(shortError(error))
    }
  }

  const exportClip = async () => {
    if (!clip || exportOperationRef.current) {
      return
    }
    const operation: ExportOperation = { jobId: null, stopRequested: false }
    exportOperationRef.current = operation
    setIsExporting(true)
    setIsStoppingExport(false)
    setStatus('Exporting')
    try {
      await nextPaint()
      const extension = settings.includeVideo ? 'mp4' : 'wav'
      const outputPath = joinPath(settings.saveFolder, `clip-${dateStamp()}.${extension}`)
      const request: ExportRequest = {
        inputPath: clip.path,
        outputPath,
        start: trimStart,
        end: trimEnd,
        audioStart: audioTrimStart,
        audioEnd: audioTrimEnd,
        crop,
        outputWidth,
        outputHeight,
        autoFit720,
        cuts,
        audioCuts,
        speedRanges,
        settings,
      }
      const result = await runExportJob<ExportResult>(tauriInvoke, operation, 'export_clip', request)
      setLastExport(result)
      setStatus(`Export ready: ${fileName(result.path)} (${formatBytes(result.bytes)}, ${result.seconds.toFixed(1)}s)`)
    } catch (error) {
      setStatus(shortError(error))
    } finally {
      exportOperationRef.current = null
      setIsExporting(false)
      setIsStoppingExport(false)
    }
  }

  const stopExport = async () => {
    const operation = exportOperationRef.current
    if (!operation || operation.stopRequested) return
    operation.stopRequested = true
    setIsStoppingExport(true)
    setStatus('Stopping export')
    if (!operation.jobId) return
    try {
      await tauriInvoke('cancel_export', { jobId: operation.jobId })
    } catch (error) {
      if (exportOperationRef.current === operation) {
        operation.stopRequested = false
        setIsStoppingExport(false)
        setStatus(shortError(error))
      }
    }
  }

  const copyVideoFrame = async () => {
    if (!clip || copyingFrameRef.current) return
    copyingFrameRef.current = true
    setIsCopyingFrame(true)
    const secondsAt = currentTimeRef.current
    playbackRef.current?.pause()
    setIsPlaying(false)
    setCurrentTime(secondsAt)
    setStatus('Copying full-resolution frame')
    try {
      const result = await tauriInvoke<{ width: number; height: number }>('copy_video_frame', {
        inputPath: clip.path,
        secondsAt,
        settings,
      })
      setStatus(`Screenshot copied to clipboard (${result.width}×${result.height})`)
    } catch (error) {
      setStatus(shortError(error))
    } finally {
      copyingFrameRef.current = false
      setIsCopyingFrame(false)
    }
  }

  const benchmarkEncoders = async () => {
    if (!clip || exportOperationRef.current) {
      return
    }
    const operation: ExportOperation = { jobId: null, stopRequested: false }
    exportOperationRef.current = operation
    setIsExporting(true)
    setIsStoppingExport(false)
    setStatus('Benchmarking encoders')
    try {
      await nextPaint()
      const outputPath = await tauriInvoke<string | null>('choose_export_path', {
        saveFolder: settings.saveFolder,
        fileName: `benchmark-${dateStamp()}.mp4`,
      })
      if (!outputPath) {
        setStatus('Benchmark canceled')
        return
      }
      const request: ExportRequest = {
        inputPath: clip.path,
        outputPath,
        start: trimStart,
        end: trimEnd,
        audioStart: audioTrimStart,
        audioEnd: audioTrimEnd,
        crop,
        outputWidth,
        outputHeight,
        autoFit720,
        cuts,
        audioCuts,
        speedRanges,
        settings,
      }
      const results = await runExportJob<BenchmarkResult[]>(tauriInvoke, operation, 'benchmark_encoders', request)
      setBenchmarkResults(results)
      const successes = results.filter((result) => result.success)
      const unsupported = results.filter((result) => !result.success).map((result) => result.encoderKey)
      const encoderBenchmarks = successes.map((result) => ({
        encoderKey: result.encoderKey,
        encoderLabel: result.encoderLabel,
        bytes: result.bytes,
        seconds: result.seconds,
        testedAt: new Date().toISOString(),
      }))
      setSettings((value) => ({
        ...value,
        encoderBenchmarks,
        unsupportedEncoderKeys: Array.from(new Set([...value.unsupportedEncoderKeys, ...unsupported])),
      }))
      const fastest = [...successes].sort((a, b) => a.seconds - b.seconds)[0]
      setStatus(fastest ? `Benchmark complete. Fastest: ${fastest.encoderLabel}` : 'Benchmark complete')
    } catch (error) {
      setStatus(shortError(error))
    } finally {
      exportOperationRef.current = null
      setIsExporting(false)
      setIsStoppingExport(false)
    }
  }

  const focusAppWindow = async () => {
    if (canUseTauri()) {
      try {
        await tauriInvoke('focus_main_window')
        return
      } catch {
        // Fall back to the webview handle below.
      }
    }
    const appWindow = getCurrentWindow()
    await appWindow.show()
    await appWindow.setFocus()
  }

  const finishRecording = async () => {
    setStatus('Stopping recording')
    const nextClip = await tauriInvoke<VideoInfo>('stop_recording', { settings: activeRequest.current?.settings ?? settings })
    setIsRecording(false)
    activeRequest.current = null
    await focusAppWindow()
    await loadClip(nextClip)
  }

  const toggleRecording = async (mode: 'area' | 'picker' = 'picker') => {
    if (recoveryOpen) return
    if (recordingBusy.current) {
      if (startingCapture.current) stopAfterStart.current = true
      return
    }
    recordingBusy.current = true
    try {
      if (isRecording) {
        await finishRecording()
        return
      }
      playbackRef.current?.pause()
      setIsPlaying(false)
      // A global shortcut must never bring the editor forward to choose a source.
      const editor = isWindows ? getCurrentWindow() : null
      const restoreEditor = editor && await editor.isVisible() && !await editor.isMinimized()
      if (restoreEditor) await tauriInvoke('hide_for_capture')
      const choice: Choice = isWindows && mode === 'picker'
        ? await tauriInvoke<Choice>('open_recording_picker', {
          fps: settings.frameRate, shortcut: pickerKey || areaKey,
        })
        : 'area'
      const region = choice === 'area'
        ? await tauriInvoke<Omit<RecordingRequest, 'settings'> | null>('open_region_selector')
        : choice
      if (!region) {
        if (restoreEditor) await focusAppWindow()
        setStatus('Recording canceled')
        return
      }
      const request: RecordingRequest = {
        x: Math.round(region.x), y: Math.round(region.y),
        width: makeEven(Math.max(8, region.width)), height: makeEven(Math.max(8, region.height)),
        hwnd: region.hwnd, pid: region.pid, fullScreen: choice !== 'area' && !region.hwnd,
        settings,
      }
      startingCapture.current = true
      const encoder = await tauriInvoke<string>('start_recording', { request })
      startingCapture.current = false
      activeRequest.current = request
      if (stopAfterStart.current) {
        await finishRecording()
        return
      }
      setRecordingRegion({ x: request.x, y: request.y, width: request.width, height: request.height })
      setIsRecording(true)
      const method = request.hwnd ? 'Windows Graphics Capture' : isMac ? 'AVFoundation' : settings.captureBackend === 'gdi' ? 'GDI' : 'Desktop Duplication'
      setStatus(`Recording ${request.width}x${request.height} via ${method} · ${encoder}`)
    } catch (error) {
      activeRequest.current = null
      setIsRecording(false)
      refreshRecovery()
      setStatus(shortError(error))
      if (isWindows) await focusAppWindow()
    } finally {
      startingCapture.current = false
      stopAfterStart.current = false
      recordingBusy.current = false
    }
  }

  useEffect(() => {
    if (!isRecording) return
    let disposed = false
    const timer = window.setInterval(async () => {
      if (recordingBusy.current) return
      const ended = await tauriInvoke<boolean>('recording_ended').catch(() => false)
      if (ended && !disposed && !recordingBusy.current) toggleRecordingRef.current()
    }, 1000)
    return () => { disposed = true; window.clearInterval(timer) }
  }, [isRecording])

  const selectCaptureBackend = (captureBackend: AppSettings['captureBackend']) => {
    const nextSettings = { ...settings, captureBackend }
    setSettings(nextSettings)
    void tauriInvoke<HotkeyStatus>('save_settings', { settings: nextSettings }).then(setHotkeys).catch((error) => setStatus(shortError(error)))
  }

  const resetRecording = async () => {
    if (recordingBusy.current || !activeRequest.current) return
    recordingBusy.current = true
    try {
      const encoder = await tauriInvoke<string>('reset_recording', { request: activeRequest.current })
      setStatus(`Recording reset · ${encoder}`)
    } catch (error) {
      activeRequest.current = null
      setIsRecording(false)
      refreshRecovery()
      setStatus(shortError(error))
      await focusAppWindow()
    } finally {
      recordingBusy.current = false
    }
  }

  const copyLastExport = async () => {
    if (!lastExport) {
      return
    }
    try {
      await tauriInvoke('copy_file_to_clipboard', { path: lastExport.path })
      setStatus(`Copied ${fileName(lastExport.path)}`)
    } catch (error) {
      setStatus(shortError(error))
    }
  }

  const openSaveFolder = async () => {
    try {
      await tauriInvoke('reveal_path', { path: settings.saveFolder })
    } catch (error) {
      setStatus(shortError(error))
    }
  }

  const checkForUpdates = async () => {
    if (!canUseTauri()) {
      setStatus('Updater only runs in the installed Tauri app')
      return
    }
    setIsCheckingUpdate(true)
    setStatus('Checking for updates')
    try {
      const update = await check()
      if (!update) {
        setStatus('Already up to date')
        return
      }
      setStatus(`Installing ${update.version}`)
      await notify('QuickClipper update', `Installing ${update.version}`)
      await update.downloadAndInstall()
      await relaunch()
    } catch (error) {
      setStatus(shortError(error))
    } finally {
      setIsCheckingUpdate(false)
    }
  }

  const isActivelyScrubbing = () => (
    cScrubModeRef.current
    || isStepRepeatingRef.current
    || (timelineDragRef.current !== null && timelineDragRef.current.mode !== 'pan' && timelineDragRef.current.mode !== 'marquee')
  )

  const dispatchVideoSeek = (media: HTMLVideoElement, target: number) => {
    cancelStepVideoFrameCallback()
    media.currentTime = target
    if (typeof media.requestVideoFrameCallback === 'function') {
      stepVideoFrameCallbackRef.current = media.requestVideoFrameCallback(() => {
        stepVideoFrameCallbackRef.current = null
        bumpViewerDraw()
      })
    }
  }

  const requestVideoSeek = (nextSource: number, options: { coalesce: boolean }) => {
    const media = playbackRef.current
    if (!media) {
      return
    }
    frameRequestRef.current += 1
    exactFramePendingRef.current = false
    setExactFrame(null)
    setSuppressProxyCache(true)
    const videoDuration = Number.isFinite(media.duration) && media.duration > 0 ? media.duration : clip?.durationSeconds
    const seekTarget = videoFrameSeekTime(nextSource, effectiveFrameRate, videoDuration)
    currentTimeRef.current = nextSource
    expectedVideoTimeRef.current = seekTarget
    setCurrentTime(nextSource)
    const plan = planVideoSeek({
      currentVideoTime: media.currentTime,
      targetVideoTime: seekTarget,
      isSeeking: media.seeking,
      coalesce: options.coalesce,
    })
    if (plan.action === 'queue') {
      pendingVideoSeekRef.current = plan.target
      return
    }
    pendingVideoSeekRef.current = null
    if (plan.action === 'seek-now') {
      dispatchVideoSeek(media, plan.target)
    } else {
      bumpViewerDraw()
    }
  }

  const flushPendingVideoSeek = () => {
    const target = pendingVideoSeekRef.current
    const media = playbackRef.current
    if (target === null || !media || media.seeking) {
      return
    }
    pendingVideoSeekRef.current = null
    dispatchVideoSeek(media, target)
  }

  const handleVideoSeeked = () => {
    const media = playbackRef.current
    if (!media) {
      pendingVideoSeekRef.current = null
      bumpViewerDraw()
      return
    }
    const followUp = planSeekedFollowUp({
      currentVideoTime: media.currentTime,
      pendingSeekTarget: pendingVideoSeekRef.current,
      activelyScrubbing: isActivelyScrubbing(),
    })
    pendingVideoSeekRef.current = null
    // Paint synchronously before the next pointer event starts another seek.
    if (followUp.paintNow && isActivelyScrubbing() && !media.seeking && media.readyState >= 2 && media.videoWidth > 0) {
      paintCanvasSource(media)
    }
    if (followUp.nextSeekTarget !== null) {
      dispatchVideoSeek(media, followUp.nextSeekTarget)
      return
    }
    bumpViewerDraw()
  }

  const seek = (value: number, exact = false) => {
    const next = normalizePlayableSourceTime(value, cuts, trimStart, trimEnd)
    const media = playbackRef.current
    const videoReady = canSeekVideo(media)
    if (isPlaying) {
      currentTimeRef.current = next
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      setCurrentTime(next)
      if (media) {
        media.currentTime = next
      }
      clearExactFrame()
      return
    }
    if (videoReady && media) {
      requestVideoSeek(next, { coalesce: !exact && isActivelyScrubbing() })
      return
    }
    currentTimeRef.current = next
    setCurrentTime(next)
    if (exact) {
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      if (media) {
        media.currentTime = next
      }
      void showExactFrame(next)
    } else {
      if (media) {
        media.currentTime = next
      }
      clearExactFrame()
    }
  }

  const previewSourceTime = (value: number, exact = false) => {
    const next = clamp(value, 0, Math.max(clip?.durationSeconds ?? 0, 0))
    const media = playbackRef.current
    const videoReady = canSeekVideo(media)
    if (!isPlaying && videoReady && media) {
      requestVideoSeek(next, { coalesce: !exact && isActivelyScrubbing() })
      return
    }
    currentTimeRef.current = next
    setCurrentTime(next)
    if (exact) {
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      if (media) {
        media.currentTime = next
      }
      void showExactFrame(next)
    } else {
      if (media) {
        media.currentTime = next
      }
      clearExactFrame()
    }
  }

  const syncPlayheadToSegments = (nextSegments: DisplayClip[]) => {
    if (nextSegments.length === 0) {
      return
    }
    const nextSource = normalizeSourceToSegments(currentTimeRef.current, nextSegments)
    if (Math.abs(nextSource - currentTimeRef.current) <= 1e-6) {
      return
    }
    const media = playbackRef.current
    const videoReady = canSeekVideo(media)
    if (videoReady && media) {
      requestVideoSeek(nextSource, { coalesce: false })
    } else {
      previewSourceTime(nextSource, true)
    }
  }

  const snapTimelineTime = (value: number) => {
    if (!snappingEnabled || !clip) {
      return value
    }
    const threshold = Math.max(1 / Math.max(1, effectiveFrameRate), timelineViewport.span / 180)
    const candidates = [
      ...videoClipSegments.flatMap((segment) => [segment.start, segment.end]),
      ...audioClipSegments.flatMap((segment) => [segment.start, segment.end]),
    ]
    let best = value
    let bestDistance = threshold
    for (const candidate of candidates) {
      const distance = Math.abs(candidate - value)
      if (distance <= bestDistance) {
        best = candidate
        bestDistance = distance
      }
    }
    return best
  }

  const seekTimeline = (timelineSeconds: number, exact = false) => {
    seek(timelineToSourceTime(snapTimelineTime(timelineSeconds), videoClipSegments), exact)
  }
  const seekTimelineFromScrub = useEffectEvent((timelineSeconds: number) => {
    seekTimeline(timelineSeconds)
  })

  const stepFrame = (direction: -1 | 1, exact = true) => {
    if (!clip || videoClipSegments.length === 0) {
      return
    }
    const media = playbackRef.current
    let baseSource = currentTimeRef.current
    if (isPlaying && media) {
      media.pause()
      if (Number.isFinite(media.currentTime)) {
        baseSource = normalizePlayableSourceTime(media.currentTime, cuts, trimStart, trimEnd)
      }
    }
    setIsPlaying(false)
    const nextSource = adjacentSourceFrame(baseSource, direction, effectiveFrameRate, videoClipSegments)
    const videoReady = canSeekVideo(media)

    if (videoReady && media) {
      isStepRepeatingRef.current = !exact
      exactFrameAfterStepRef.current = false
      setIsTimelinePreviewing(false)
      requestVideoSeek(nextSource, { coalesce: !exact })
      return
    }

    currentTimeRef.current = nextSource
    expectedVideoTimeRef.current = null
    pendingVideoSeekRef.current = null
    setCurrentTime(nextSource)
    setSuppressProxyCache(true)
    if (media) {
      media.currentTime = videoFrameSeekTime(nextSource, effectiveFrameRate, clip.durationSeconds)
    }
    if (exact) {
      void showExactFrame(nextSource)
    } else {
      setIsTimelinePreviewing(true)
      exactFrameAfterStepRef.current = true
    }
  }

  const togglePlayback = () => {
    if (!clip) {
      return
    }
    if (isPlaying) {
      const media = playbackRef.current
      media?.pause()
      const pausedAt = media && Number.isFinite(media.currentTime)
        ? normalizePlayableSourceTime(media.currentTime, cuts, trimStart, trimEnd)
        : currentTimeRef.current
      currentTimeRef.current = pausedAt
      expectedVideoTimeRef.current = null
      pendingVideoSeekRef.current = null
      isStepRepeatingRef.current = false
      setCurrentTime(pausedAt)
      setIsPlaying(false)
      return
    }
    const firstPlayableStart = videoClipSegments[0]?.sourceStart ?? trimStart
    const lastPlayableEnd = videoClipSegments[videoClipSegments.length - 1]?.sourceEnd ?? trimEnd
    let start = currentTimeRef.current
    if (start >= lastPlayableEnd - 0.01) {
      start = normalizePlayableSourceTime(firstPlayableStart, cuts, trimStart, trimEnd)
      seek(start)
    } else {
      const normalized = normalizePlayableSourceTime(start, cuts, trimStart, trimEnd)
      if (Math.abs(normalized - start) > 0.001) {
        seek(normalized)
      }
    }
    clearExactFrame()
    setIsPlaying(true)
  }

  const toggleCut = () => {
    if (!clip) {
      return
    }
    if (pendingCutStart === null) {
      setPendingCutStart(currentTime)
      setStatus(`Cut start ${formatTime(editedCurrentTime)}`)
      return
    }
    const start = Math.min(pendingCutStart, currentTime)
    const end = Math.max(pendingCutStart, currentTime)
    setPendingCutStart(null)
    if (end - start < 0.033) {
      setStatus('Cut ignored')
      return
    }
    const targetTrack = selectedClip?.track ?? 'video'
    const cutStartEdited = sourceToEditedTime(start, videoClipSegments)
    const cutEndEdited = sourceToEditedTime(end, videoClipSegments)
    beginEdit('Cut')
    if (syncLinked) {
      const nextCuts = mergeCuts([...cuts, { start, end }])
      setCuts(nextCuts)
      setAudioCuts((current) => mergeCuts([...current, { start, end }]))
      syncPlayheadToSegments(buildDisplayClips(trimStart, trimEnd, nextCuts, timelineOffset, speedRanges))
    } else if (targetTrack === 'audio') {
      setAudioCuts((current) => mergeCuts([...current, { start, end }]))
    } else {
      const nextCuts = mergeCuts([...cuts, { start, end }])
      setCuts(nextCuts)
      syncPlayheadToSegments(buildDisplayClips(trimStart, trimEnd, nextCuts, timelineOffset, speedRanges))
    }
    clearClipSelection()
    finishEdit()
    setStatus(`Cut ${formatTime(cutStartEdited)} to ${formatTime(cutEndEdited)}`)
  }

  // The stretch the speed panel acts on: selected clips win over a marked range.
  const speedTarget = useMemo(() => {
    const selections = selectedClips.length > 0 ? selectedClips : selectedClip ? [selectedClip] : []
    const segments = selections
      .map((selection) => (selection.track === 'audio' ? audioClipSegments : videoClipSegments)[selection.index])
      .filter(Boolean)
    if (segments.length > 0) {
      return {
        start: Math.min(...segments.map((segment) => segment.sourceStart)),
        end: Math.max(...segments.map((segment) => segment.sourceEnd)),
        label: segments.length > 1 ? `${segments.length} selected clips` : 'Selected clip',
      }
    }
    if (speedMarkStart !== null && speedMarkEnd !== null && Math.abs(speedMarkEnd - speedMarkStart) >= 0.033) {
      return { start: Math.min(speedMarkStart, speedMarkEnd), end: Math.max(speedMarkStart, speedMarkEnd), label: 'Marked range' }
    }
    return null
  }, [audioClipSegments, selectedClip, selectedClips, speedMarkEnd, speedMarkStart, videoClipSegments])

  const speedTargetFootage = speedTarget ? keptSourceInRange(speedTarget, videoClipSegments) : 0

  // Keep the length field in step when the target changes; the speed field stays as typed.
  useEffect(() => {
    const speed = Number(speedText)
    if (speedTargetFootage > 0 && speed > 0) {
      setSpeedLengthText(formatSeconds(speedTargetFootage / speed))
      setSpeedLastEdited('speed')
    } else if (speedTargetFootage <= 0) {
      setSpeedLengthText('')
    }
    // Only re-derive when the footage changes, not on every keystroke.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [speedTargetFootage])

  const changeSpeedText = (value: string) => {
    setSpeedText(value)
    setSpeedLastEdited('speed')
    const speed = Number(value)
    if (speed > 0 && speedTargetFootage > 0) {
      setSpeedLengthText(formatSeconds(speedTargetFootage / clamp(speed, MIN_SPEED, MAX_SPEED)))
    }
  }

  const changeSpeedLengthText = (value: string) => {
    setSpeedLengthText(value)
    setSpeedLastEdited('length')
    const length = Number(value)
    if (length > 0 && speedTargetFootage > 0) {
      setSpeedText(formatSpeed(clamp(speedTargetFootage / length, MIN_SPEED, MAX_SPEED)))
    }
  }

  const markSpeed = (edge: 'start' | 'end') => {
    if (!clip) {
      return
    }
    clearClipSelection()
    if (edge === 'start') {
      setSpeedMarkStart(currentTime)
      setStatus(`Speed range start ${formatTime(editedCurrentTime)}`)
    } else {
      if (speedMarkStart === null) {
        setSpeedMarkStart(currentTime)
      }
      setSpeedMarkEnd(currentTime)
      setStatus(`Speed range end ${formatTime(editedCurrentTime)}`)
    }
  }

  const applySpeed = (normal = false) => {
    if (!clip || !speedTarget) {
      setStatus('Select a clip or mark a range first')
      return
    }
    const length = Number(speedLengthText)
    const rawSpeed = normal
      ? 1
      : speedLastEdited === 'length' && length > 0 && speedTargetFootage > 0
        ? speedTargetFootage / length
        : Number(speedText)
    if (!(rawSpeed > 0) || !Number.isFinite(rawSpeed)) {
      setStatus('Enter a speed or a length')
      return
    }
    const speed = clamp(rawSpeed, MIN_SPEED, MAX_SPEED)
    beginEdit('Speed')
    setSpeedRanges((current) => applySpeedRange(current, {
      start: speedTarget.start,
      end: speedTarget.end,
      speed,
      muteAudio: speedMuteAudio,
    }))
    clearClipSelection()
    setSpeedMarkStart(null)
    setSpeedMarkEnd(null)
    finishEdit()
    setStatus(speed === 1
      ? 'Normal speed restored'
      : `${formatSpeed(speed)}× speed: ${formatTime(speedTargetFootage)} plays in ${formatTime(speedTargetFootage / speed)}`)
  }

  const removeCut = () => {
    const targetTrack = selectedClip?.track ?? 'video'
    const targetCuts = targetTrack === 'audio' ? audioCuts : cuts
    if (targetCuts.length === 0) {
      return
    }
    const nearest = targetCuts
      .map((cut, index) => ({ index, distance: Math.min(Math.abs(cut.start - currentTime), Math.abs(cut.end - currentTime)) }))
      .sort((a, b) => a.distance - b.distance)[0]
    beginEdit('Remove cut')
    if (syncLinked) {
      setCuts((current) => current.filter((_, index) => index !== nearest.index))
      setAudioCuts((current) => current.filter((_, index) => index !== nearest.index))
    } else if (targetTrack === 'audio') {
      setAudioCuts((current) => current.filter((_, index) => index !== nearest.index))
    } else {
      setCuts((current) => current.filter((_, index) => index !== nearest.index))
    }
    clearClipSelection()
    finishEdit()
  }

  const deleteSelectedClip = () => {
    const selections = selectedClips.length > 0 ? uniqueClipSelections(selectedClips) : selectedClip ? [selectedClip] : []
    if (selections.length === 0) {
      return
    }
    const videoRanges = selections
      .filter((selection) => selection.track === 'video')
      .map((selection) => videoClipSegments[selection.index])
      .filter(Boolean)
      .map((segment) => ({ start: segment.sourceStart, end: segment.sourceEnd }))
    const audioRanges = selections
      .filter((selection) => selection.track === 'audio')
      .map((selection) => audioClipSegments[selection.index])
      .filter(Boolean)
      .map((segment) => ({ start: segment.sourceStart, end: segment.sourceEnd }))
    if (videoRanges.length === 0 && audioRanges.length === 0) {
      return
    }
    beginEdit(selections.length > 1 ? 'Remove selected clips' : selections[0].track === 'audio' ? 'Remove audio clip' : 'Remove video clip')
    if (videoRanges.length > 0) {
      const nextCuts = mergeCuts([...cuts, ...videoRanges])
      setCuts(nextCuts)
      if (syncLinked) {
        setAudioCuts((current) => mergeCuts([...current, ...videoRanges]))
      }
      syncPlayheadToSegments(buildDisplayClips(trimStart, trimEnd, nextCuts, timelineOffset, speedRanges))
    }
    if (audioRanges.length > 0) {
      setAudioCuts((current) => mergeCuts([...current, ...audioRanges]))
      setSyncLinked(false)
    }
    clearClipSelection()
    finishEdit()
  }

  const applyQualityCap = () => {
    if (!clip) {
      return
    }
    const capSeconds = Math.max(1 / Math.max(1, effectiveFrameRate), Math.min(qualityMaxSeconds, clip.durationSeconds))
    const nextEnd = keptSeconds > capSeconds
      ? sourceEndForKeptDuration(videoClipSegments, capSeconds)
      : trimEnd
    const nextAudioEnd = audioKeptSeconds > capSeconds
      ? sourceEndForKeptDuration(audioClipSegments, capSeconds)
      : audioTrimEnd
    if (keptSeconds <= capSeconds && (!syncLinked || audioKeptSeconds <= capSeconds)) {
      setStatus('Already under max length')
      return
    }
    beginEdit('Length limit')
    if (keptSeconds > capSeconds) {
      setTrimEnd(nextEnd)
    }
    if (syncLinked) {
      setAudioTrimEnd(nextEnd)
    } else if (audioKeptSeconds > capSeconds) {
      setAudioTrimEnd(nextAudioEnd)
    }
    const nextTime = normalizePlayableSourceTime(Math.min(currentTimeRef.current, nextEnd), cuts, trimStart, nextEnd)
    currentTimeRef.current = nextTime
    setCurrentTime(nextTime)
    finishEdit()
    setStatus(`Max length applied at ${formatTime(capSeconds)}`)
    void showExactFrame(nextTime)
  }

  const resetClipEdits = () => {
    if (!clip) {
      return
    }
    beginEdit('Reset edits')
    setIsPlaying(false)
    isStepRepeatingRef.current = false
    currentTimeRef.current = 0
    setCurrentTime(0)
    clearExactFrame()
    setTrimStart(0)
    setTrimEnd(clip.durationSeconds)
    setTimelineOffset(0)
    setAudioTrimStart(0)
    setAudioTrimEnd(clip.durationSeconds)
    setAudioTimelineOffset(0)
    setCuts([])
    setAudioCuts([])
    setSpeedRanges([])
    setSpeedMarkStart(null)
    setSpeedMarkEnd(null)
    setPendingCutStart(null)
    clearClipSelection()
    setCrop({ x: 0, y: 0, width: clip.width, height: clip.height })
    setOutputWidth(makeEven(clip.width))
    setOutputHeight(makeEven(clip.height))
    setAutoFit720(false)
    setTimelineZoom(1)
    setTimelineStart(0)
    setSyncLinked(true)
    setSettings((value) => ({ ...value, audioGainDb: 0 }))
    if (playbackRef.current) {
      playbackRef.current.currentTime = 0
      playbackRef.current.pause()
    }
    finishEdit()
    setStatus('Edits reset')
  }

  const applyCropChange = (nextCrop: Crop) => {
    setCrop(nextCrop)
    if (!autoFit720) {
      setOutputWidth(makeOutputDimension(nextCrop.width))
      setOutputHeight(makeOutputDimension(nextCrop.height))
    }
  }

  useEffect(() => {
    toggleRecordingRef.current = (mode) => {
      void toggleRecording(mode)
    }
    resetRecordingRef.current = () => {
      void resetRecording()
    }
  })

  const setTrimPoint = (edge: 'in' | 'out') => {
    if (!clip) return
    beginEdit('Set ' + edge)
    const audioOnly = !syncLinked && selectedClip?.track === 'audio'
    if (edge === 'in') {
      const value = clamp(currentTime, 0, Math.max(0, (audioOnly ? audioTrimEnd : trimEnd) - 0.033))
      if (!audioOnly) setTrimStart(value)
      if (audioOnly || syncLinked) setAudioTrimStart(value)
    } else {
      const value = clamp(currentTime, Math.min(clip.durationSeconds, (audioOnly ? audioTrimStart : trimStart) + 0.033), clip.durationSeconds)
      if (!audioOnly) setTrimEnd(value)
      if (audioOnly || syncLinked) setAudioTrimEnd(value)
    }
    finishEdit()
  }

  const goToTrimPoint = (edge: 'in' | 'out') => {
    const audio = selectedClip?.track === 'audio'
    if (edge === 'in') seek(audio ? audioTrimStart : trimStart, true)
    else seek(audio ? audioTrimEnd : trimEnd, true)
  }

  const setTrimFromKey = useEffectEvent(setTrimPoint)
  const goToTrimFromKey = useEffectEvent(goToTrimPoint)
  const undoEditFromKey = useEffectEvent(undoEdit)
  const redoEditFromKey = useEffectEvent(redoEdit)
  const deleteSelectedClipFromKey = useEffectEvent(deleteSelectedClip)
  const stepFrameFromKey = useEffectEvent(stepFrame)
  const togglePlaybackFromKey = useEffectEvent(togglePlayback)
  const toggleCutFromKey = useEffectEvent(toggleCut)
  const markSpeedFromKey = useEffectEvent((edge: 'start' | 'end') => markSpeed(edge))
  const startCScrubFromKey = useEffectEvent(() => {
    cScrubModeRef.current = true
    setIsCScrubbing(true)
    const media = playbackRef.current
    if (media && canSeekVideo(media)) {
      if (isPlaying) {
        media.pause()
        const pausedAt = Number.isFinite(media.currentTime)
          ? normalizePlayableSourceTime(media.currentTime, cuts, trimStart, trimEnd)
          : currentTimeRef.current
        currentTimeRef.current = pausedAt
        setCurrentTime(pausedAt)
        setIsPlaying(false)
      }
      setSuppressProxyCache(true)
    }
  })
  const stopCScrubFromKey = useEffectEvent(() => {
    cScrubModeRef.current = false
    setIsCScrubbing(false)
    flushPendingVideoSeek()
  })
  const finishStepRepeatFromKey = useEffectEvent(() => {
    isStepRepeatingRef.current = false
    flushPendingVideoSeek()
  })
  const flushScrubBlur = useEffectEvent(() => {
    cutPress.current = null
    cScrubModeRef.current = false
    isStepRepeatingRef.current = false
    setIsCScrubbing(false)
    flushPendingVideoSeek()
  })

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement | null
      if (event.isComposing || event.defaultPrevented) return
      const isEditable = target?.matches('textarea, select, input:not([type=checkbox]):not([type=range]):not([type=radio])') || target?.isContentEditable
      if (event.key === 'Escape' && settingsOpen) {
        event.preventDefault()
        setSettingsOpen(false)
        return
      }
      if (event.key === 'Escape' && isViewerFullscreen) {
        event.preventDefault()
        exitViewerFullscreen()
        return
      }
      if (target instanceof HTMLInputElement && isEditable && (event.key === 'Enter' || event.key === 'Escape')) {
        target.blur()
        return
      }
      if (isEditable || settingsOpen || event.altKey) {
        return
      }
      // Keep the native Space/arrow behavior of a focused checkbox or slider.
      if (target?.matches('input') && (event.code === 'Space' || event.key.startsWith('Arrow'))) return
      const letter = /^[a-z]$/i.test(event.key) ? event.key.toLowerCase() : event.code.replace(/^Key/, '').toLowerCase()
      if (!event.ctrlKey && !event.metaKey && letter === 'f' && !event.repeat) {
        event.preventDefault()
        toggleViewerFullscreen()
        return
      }
      const commandKey = event.ctrlKey || event.metaKey
      if (commandKey && (event.key === '+' || event.key === '=' || event.code === 'NumpadAdd')) {
        event.preventDefault()
        zoomViewerBy(1.25)
        return
      }
      if (commandKey && (event.key === '-' || event.code === 'NumpadSubtract')) {
        event.preventDefault()
        zoomViewerBy(1 / 1.25)
        return
      }
      if (commandKey && (event.key === '0' || event.code === 'Numpad0')) {
        event.preventDefault()
        resetViewer()
        return
      }
      if (commandKey && (event.key === '1' || event.code === 'Numpad1')) {
        event.preventDefault()
        showViewerActualSize()
        return
      }
      if (commandKey && letter === 'z') {
        event.preventDefault()
        if (event.shiftKey) {
          redoEditFromKey()
        } else {
          undoEditFromKey()
        }
        return
      }
      if (commandKey && letter === 'y') {
        event.preventDefault()
        redoEditFromKey()
        return
      }
      if (commandKey || !clip) return
      if (event.code === 'Space') {
        event.preventDefault()
        if (!event.repeat) togglePlaybackFromKey()
        return
      }
      if (event.key === 'ArrowLeft') {
        event.preventDefault()
        stepFrameFromKey(-1, !event.repeat)
        return
      }
      if (event.key === 'ArrowRight') {
        event.preventDefault()
        stepFrameFromKey(1, !event.repeat)
        return
      }
      if (event.key === 'Delete' || event.key === 'Backspace') {
        event.preventDefault()
        if (!event.repeat) deleteSelectedClipFromKey()
        return
      }
      if (letter === 'i' || letter === 'o') {
        event.preventDefault()
        const edge = letter === 'i' ? 'in' : 'out'
        if (!event.repeat) {
          if (event.shiftKey) goToTrimFromKey(edge)
          else setTrimFromKey(edge)
        }
        return
      }
      if (letter === 'x') {
        event.preventDefault()
        if (!event.repeat) toggleCutFromKey()
        return
      }
      if (event.key === '[' || event.key === ']') {
        event.preventDefault()
        if (!event.repeat) markSpeedFromKey(event.key === '[' ? 'start' : 'end')
        return
      }
      if (letter === 'c') {
        event.preventDefault()
        if (!event.repeat) cutPress.current = { started: event.timeStamp, travel: 0 }
      }
    }
    const onKeyUp = (event: KeyboardEvent) => {
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        finishStepRepeatFromKey()
        if (exactFrameAfterStepRef.current) {
          exactFrameAfterStepRef.current = false
          setIsTimelinePreviewing(false)
          requestExactFrameFromKey(currentTimeRef.current)
        }
        return
      }
      if (cutPress.current && (event.key.toLowerCase() === 'c' || event.code === 'KeyC')) {
        const held = event.timeStamp - cutPress.current.started
        cutPress.current = null
        if (cScrubModeRef.current) stopCScrubFromKey()
        else if (held < 350 && !settingsOpen && !event.ctrlKey && !event.metaKey && !event.altKey) toggleCutFromKey()
      }
    }
    window.addEventListener('keydown', onKeyDown)
    window.addEventListener('keyup', onKeyUp)
    return () => {
      window.removeEventListener('keydown', onKeyDown)
      window.removeEventListener('keyup', onKeyUp)
    }
  }, [clip, exitViewerFullscreen, isViewerFullscreen, resetViewer, settingsOpen, showViewerActualSize, toggleViewerFullscreen, zoomViewerBy])

  const secondsFromTimelinePointer = (element: HTMLElement, clientX: number, bounded = true) => {
    const rect = element.getBoundingClientRect()
    const rawX = clientX - rect.left
    const x = bounded ? clamp(rawX, 0, rect.width) : rawX
    return timelineViewport.start + (x / Math.max(1, rect.width)) * timelineViewport.span
  }

  const setTimelineZoomAround = (nextZoom: number, anchorSeconds = sourceToTimelineTime(currentTime, videoClipSegments), anchorRatio = 0.5) => {
    const duration = timelineDuration
    const zoom = clamp(nextZoom, 1, 80)
    const nextSpan = duration / zoom
    setTimelineZoom(zoom)
    setTimelineStart(clamp(anchorSeconds - nextSpan * anchorRatio, 0, Math.max(0, duration - nextSpan)))
  }

  const applyTimelineDrag = (element: HTMLElement, clientX: number) => {
    const secondsAt = secondsFromTimelinePointer(element, clientX, false)
    const drag = timelineDragRef.current
    if (!drag) {
      return
    }
    const sourceDuration = Math.max(clip?.durationSeconds ?? 0, 0)
    if (drag.mode === 'trim-start') {
      const trackEnd = drag.track === 'audio' ? audioTrimEnd : trimEnd
      const sourceAt = snapSourceTime(drag.sourceAnchor + (secondsAt - drag.timelineAnchor) * drag.speed, drag.track)
      const nextStart = clamp(sourceAt, 0, Math.min(trackEnd - 0.033, sourceDuration))
      const nextOffset = Math.max(0, drag.timelineOffsetAnchor + (nextStart - drag.sourceAnchor) / drag.speed)
      if (syncLinked) {
        setTrimStart(nextStart)
        setAudioTrimStart(nextStart)
        setTimelineOffset(nextOffset)
        setAudioTimelineOffset(nextOffset)
      } else if (drag.track === 'audio') {
        setAudioTrimStart(nextStart)
        setAudioTimelineOffset(nextOffset)
      } else {
        setTrimStart(nextStart)
        setTimelineOffset(nextOffset)
      }
      previewSourceTime(nextStart)
      const media = playbackRef.current
      exactFrameAfterDragRef.current = !canSeekVideo(media)
      return
    }
    if (drag.mode === 'trim-end') {
      const trackStart = drag.track === 'audio' ? audioTrimStart : trimStart
      const sourceAt = snapSourceTime(drag.sourceAnchor + (secondsAt - drag.timelineAnchor) * drag.speed, drag.track)
      const nextEnd = clamp(sourceAt, Math.max(trackStart + 0.033, 0), sourceDuration)
      if (syncLinked) {
        setTrimEnd(nextEnd)
        setAudioTrimEnd(nextEnd)
      } else if (drag.track === 'audio') {
        setAudioTrimEnd(nextEnd)
      } else {
        setTrimEnd(nextEnd)
      }
      previewSourceTime(nextEnd)
      const media = playbackRef.current
      exactFrameAfterDragRef.current = !canSeekVideo(media)
      return
    }
    if (drag.mode === 'cut-start' || drag.mode === 'cut-end') {
      const sourceAt = snapSourceTime(drag.sourceAnchor + (secondsAt - drag.timelineAnchor) * drag.speed, drag.track)
      const activeCuts = drag.track === 'audio' ? audioCuts : cuts
      const trackStart = drag.track === 'audio' ? audioTrimStart : trimStart
      const trackEnd = drag.track === 'audio' ? audioTrimEnd : trimEnd
      const bounds = cutEditBounds(activeCuts, drag.cutIndex, drag.mode, trackStart, trackEnd)
      const previewAt = clamp(sourceAt, bounds.min, bounds.max)
      const updateCuts = (current: CutRange[]) => current.map((cut, index) => {
        if (index !== drag.cutIndex) {
          return cut
        }
        const nextBounds = cutEditBounds(current, drag.cutIndex, drag.mode, trackStart, trackEnd)
        const nextAt = clamp(sourceAt, nextBounds.min, nextBounds.max)
        return drag.mode === 'cut-start'
          ? { ...cut, start: nextAt }
          : { ...cut, end: nextAt }
      })
      if (syncLinked) {
        setCuts(updateCuts)
        setAudioCuts(updateCuts)
      } else if (drag.track === 'audio') {
        setAudioCuts(updateCuts)
      } else {
        setCuts(updateCuts)
      }
      previewSourceTime(previewAt)
      const media = playbackRef.current
      exactFrameAfterDragRef.current = !canSeekVideo(media)
      return
    }
    seekTimeline(secondsAt)
  }

  const snapSourceTime = (value: number, track: TimelineTrack) => {
    if (!snappingEnabled || !clip) {
      return value
    }
    const threshold = Math.max(1 / Math.max(1, effectiveFrameRate), timelineViewport.span / 180)
    const trackCuts = track === 'audio' ? audioCuts : cuts
    const otherCuts = track === 'audio' ? cuts : audioCuts
    const trackStart = track === 'audio' ? audioTrimStart : trimStart
    const trackEnd = track === 'audio' ? audioTrimEnd : trimEnd
    const otherStart = track === 'audio' ? trimStart : audioTrimStart
    const otherEnd = track === 'audio' ? trimEnd : audioTrimEnd
    const candidates = [
      currentTime,
      trackStart,
      trackEnd,
      otherStart,
      otherEnd,
      0,
      clip.durationSeconds,
      ...trackCuts.flatMap((cut) => [cut.start, cut.end]),
      ...otherCuts.flatMap((cut) => [cut.start, cut.end]),
    ]
    let best = value
    let bestDistance = threshold
    for (const candidate of candidates) {
      const distance = Math.abs(candidate - value)
      if (distance <= bestDistance) {
        best = candidate
        bestDistance = distance
      }
    }
    return best
  }

  useEffect(() => {
    const onPointerMove = (event: PointerEvent) => {
      const surface = timelineSurfaceRef.current
      if (!clip || !surface || !cutPress.current || timelineDragRef.current || settingsOpen) {
        return
      }
      if (!cScrubModeRef.current) {
        cutPress.current.travel += Math.abs(event.movementX) + Math.abs(event.movementY)
        if (cutPress.current.travel < 4 && event.timeStamp - cutPress.current.started < 180) return
        startCScrubFromKey()
      }
      const rect = surface.getBoundingClientRect()
      const x = clamp(event.clientX - rect.left, 0, rect.width)
      const timelineSeconds = timelineViewport.start + (x / Math.max(1, rect.width)) * timelineViewport.span
      seekTimelineFromScrub(timelineSeconds)
    }
    const onBlur = () => {
      flushScrubBlur()
    }
    window.addEventListener('pointermove', onPointerMove)
    window.addEventListener('blur', onBlur)
    return () => {
      window.removeEventListener('pointermove', onPointerMove)
      window.removeEventListener('blur', onBlur)
    }
  }, [clip, settingsOpen, timelineViewport])

  useEffect(() => {
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as HTMLElement | null
      // Timeline drags prevent the browser's normal focus transfer.
      const active = document.activeElement
      if (active instanceof HTMLElement && active.matches('input, textarea, select') && !target?.closest('label, input, textarea, select')) {
        active.blur()
      }
      if (!target?.closest('.timeline-clip, .speed-panel, .transport, .trim-controls')) {
        clearClipSelection()
      }
    }
    window.addEventListener('pointerdown', onPointerDown, true)
    return () => window.removeEventListener('pointerdown', onPointerDown, true)
  }, [])

  const handleDragDropEvent = useEffectEvent((payload: DragDropEvent) => {
    const transition = reduceFileDropEvent(fileDropOverlayRef.current, payload)
    fileDropOverlayRef.current = transition.overlay
    setFileDropOverlay(transition.overlay)
    if (transition.droppedPath) {
      void openVideoPath(transition.droppedPath)
    } else if (transition.unsupportedFileName) {
      setStatus(`Unsupported file: ${transition.unsupportedFileName} (drop a video file)`)
    }
  })

  useEffect(() => {
    const preventNavigation = (event: DragEvent) => {
      event.preventDefault()
    }
    const clearStaleOverlay = () => {
      if (fileDropOverlayRef.current !== null) {
        fileDropOverlayRef.current = null
        setFileDropOverlay(null)
      }
    }
    window.addEventListener('dragover', preventNavigation)
    window.addEventListener('drop', preventNavigation)
    window.addEventListener('pointerdown', clearStaleOverlay)

    let disposed = false
    let unlisten: (() => void) | null = null
    if (canUseTauri()) {
      void getCurrentWebview()
        .onDragDropEvent((event) => {
          if (!disposed) {
            handleDragDropEvent(event.payload)
          }
        })
        .then((cleanup) => {
          if (disposed) {
            cleanup()
          } else {
            unlisten = cleanup
          }
        })
        .catch(() => undefined)
    }

    return () => {
      disposed = true
      unlisten?.()
      window.removeEventListener('dragover', preventNavigation)
      window.removeEventListener('drop', preventNavigation)
      window.removeEventListener('pointerdown', clearStaleOverlay)
    }
  }, [])

  useEffect(() => {
    if (!canUseTauri()) {
      return
    }
    const cleanups = Promise.all([
      listen('record-area', () => toggleRecordingRef.current('area')),
      listen('tray-record-toggle', () => toggleRecordingRef.current()),
      listen('tray-record-reset', () => resetRecordingRef.current()),
    ])
    return () => {
      void cleanups.then((items) => items.forEach((cleanup) => cleanup()))
    }
  }, [])

  const getSegmentFrames = (segment: DisplayClip) => {
    if (!preview || preview.frames.length === 0) {
      return []
    }
    const startIndex = clamp(Math.floor(segment.sourceStart * preview.fps), 0, preview.frames.length - 1)
    const endIndex = clamp(Math.ceil(segment.sourceEnd * preview.fps), startIndex + 1, preview.frames.length)
    const frames = preview.frames.slice(startIndex, endIndex)
    const visibleShare = (segment.end - segment.start) / Math.max(0.001, timelineViewport.span)
    const desired = clamp(Math.ceil(visibleShare * 42), 1, 36)
    return sampleSegmentFrames(frames, desired)
  }

  const selectClipsInMarquee = (element: HTMLElement, selection: NonNullable<MarqueeSelection>) => {
    const rect = element.getBoundingClientRect()
    const left = Math.min(selection.startX, selection.currentX)
    const right = Math.max(selection.startX, selection.currentX)
    const top = Math.min(selection.startY, selection.currentY)
    const bottom = Math.max(selection.startY, selection.currentY)
    const selections: ClipSelection[] = []

    const collect = (track: TimelineTrack, segments: DisplayClip[]) => {
      const trackElement = element.querySelector<HTMLElement>(track === 'video' ? '.video-track' : '.audio-track')
      if (!trackElement) {
        return
      }
      const trackRect = trackElement.getBoundingClientRect()
      const trackTop = trackRect.top - rect.top
      const trackBottom = trackRect.bottom - rect.top
      if (bottom < trackTop || top > trackBottom) {
        return
      }
      segments.forEach((segment, index) => {
        const segmentLeft = ((segment.start - timelineViewport.start) / Math.max(0.001, timelineViewport.span)) * rect.width
        const segmentRight = ((segment.end - timelineViewport.start) / Math.max(0.001, timelineViewport.span)) * rect.width
        if (segmentRight >= left && segmentLeft <= right) {
          selections.push({ track, index })
        }
      })
    }

    collect('video', videoClipSegments)
    collect('audio', audioClipSegments)
    return uniqueClipSelections(selections)
  }

  const updateMarqueeSelection = (drag: Extract<TimelineDragState, { mode: 'marquee' }>, clientX: number, clientY: number) => {
    const rect = drag.element.getBoundingClientRect()
    const nextSelection = {
      startX: drag.startX,
      startY: drag.startY,
      currentX: clamp(clientX - rect.left, 0, rect.width),
      currentY: clamp(clientY - rect.top, 0, rect.height),
    }
    timelineDragRef.current = { ...drag, currentX: nextSelection.currentX, currentY: nextSelection.currentY }
    setMarqueeSelection(nextSelection)
    const nextClips = selectClipsInMarquee(drag.element, nextSelection)
    setSelectedClips(nextClips)
    setSelectedClip(nextClips[0] ?? null)
  }

  const beginTimelineDrag = (event: ReactPointerEvent<HTMLElement>, drag: TimelineDragInput) => {
    const element = timelineSurfaceRef.current
    if (!element) {
      return
    }
    event.preventDefault()
    event.stopPropagation()
    if (drag.mode !== 'pan' && isPlaying) {
      playbackRef.current?.pause()
      setIsPlaying(false)
    }
    if (drag.mode !== 'seek' && drag.mode !== 'pan') {
      beginEdit('Timeline drag')
      setIsTimelinePreviewing(true)
      setLockedTimelineDuration(timelineViewport.duration)
    }
    if (drag.mode === 'pan' || drag.mode === 'seek') {
      timelineDragRef.current = { ...drag, element } as TimelineDragState
    } else {
      timelineDragRef.current = {
        ...drag,
        element,
        timelineAnchor: secondsFromTimelinePointer(element, event.clientX, false),
        timelineOffsetAnchor: drag.mode === 'trim-start' || drag.mode === 'trim-end'
          ? (drag.track === 'audio' ? audioTimelineOffset : timelineOffset)
          : timelineOffset,
      } as TimelineDragState
    }
    event.currentTarget.setPointerCapture(event.pointerId)
  }

  // Edges that only mark a speed change have nothing to drag, so they get no handle.
  const edgeDragForSegment = (segment: DisplayClip, edge: 'left' | 'right', track: TimelineTrack): TimelineDragInput | null => {
    const trackCuts = track === 'audio' ? audioCuts : cuts
    const speed = segment.speed ?? 1
    if (edge === 'left') {
      const cutIndex = trackCuts.findIndex((cut) => Math.abs(cut.end - segment.sourceStart) < 0.01)
      if (cutIndex >= 0) {
        return { mode: 'cut-end', cutIndex, track, sourceAnchor: segment.sourceStart, speed }
      }
      const trackStart = track === 'audio' ? audioTrimStart : trimStart
      return Math.abs(segment.sourceStart - trackStart) < 0.01
        ? { mode: 'trim-start', track, sourceAnchor: segment.sourceStart, speed }
        : null
    }
    const cutIndex = trackCuts.findIndex((cut) => Math.abs(cut.start - segment.sourceEnd) < 0.01)
    if (cutIndex >= 0) {
      return { mode: 'cut-start', cutIndex, track, sourceAnchor: segment.sourceEnd, speed }
    }
    const trackEnd = track === 'audio' ? audioTrimEnd : trimEnd
    return Math.abs(segment.sourceEnd - trackEnd) < 0.01
      ? { mode: 'trim-end', track, sourceAnchor: segment.sourceEnd, speed }
      : null
  }


  const isClipSelected = (track: TimelineTrack, index: number) => {
    if (selectedClips.some((selection) => selection.track === track && selection.index === index)) {
      return true
    }
    if (syncLinked && selectedClips.some((selection) => selection.index === index)) {
      return true
    }
    if (!selectedClip || selectedClip.index !== index) {
      return false
    }
    return selectedClip.track === track || syncLinked
  }

  const toggleTrackLink = () => {
    const nextLinked = !syncLinked
    if (nextLinked && clip) {
      beginEdit('Link tracks')
      setAudioTrimStart(trimStart)
      setAudioTrimEnd(trimEnd)
      setAudioTimelineOffset(timelineOffset)
      setAudioCuts(cloneCuts(cuts))
      finishEdit()
    }
    setSyncLinked(nextLinked)
  }

  return (
    <main className="editor-shell">
      <header className="topbar">
        <div className="brand">
          <Aperture className="size-5 text-[#5fb1ff]" />
          <div>
            <strong>QuickClipper</strong>
            <span>{clipName}</span>
          </div>
        </div>
        <div className="top-center">
          <span>{clip ? `${formatTime(keptSeconds)} kept` : 'Open, drop, or record a clip'}</span>
        </div>
        <div className="top-actions">
          <Button size="icon" variant="subtle" disabled={!canUndo} title={`Undo (${commandLabel}+Z)`} onClick={undoEdit}>
            <Undo2 />
          </Button>
          <Button size="icon" variant="subtle" disabled={!canRedo} title={`Redo (${commandLabel}+Shift+Z)`} onClick={redoEdit}>
            <Redo2 />
          </Button>
          <label className="top-toggle">
            <input
              type="checkbox"
              checked={settings.includeVideo}
              onChange={(event) => setSettings((value) => ({
                ...value,
                includeVideo: event.target.checked,
                includeAudio: event.target.checked ? value.includeAudio : true,
              }))}
            />
            Video
          </label>
          <label className="top-toggle">
            <input
              type="checkbox"
              checked={settings.includeAudio}
              onChange={(event) => setSettings((value) => ({
                ...value,
                includeAudio: event.target.checked,
                includeVideo: event.target.checked ? value.includeVideo : true,
              }))}
            />
            Audio
          </label>
          {settings.includeAudio && (
            <select
              className="top-select has-tooltip"
              data-tooltip="Audio Quality: Best uses 24-bit PCM for WAV and 320 kbps AAC for MP4; Optimized uses 16-bit PCM or 320 kbps AAC; Standard uses 16-bit 44.1 kHz PCM or 160 kbps AAC. Unedited AAC that fits the setting is copied without re-encoding."
              title="Audio quality preset"
              value={settings.audioQuality ?? (settings.bestAudio ? 'best' : 'standard')}
              onChange={(event) => setSettings((value) => ({
                ...value,
                audioQuality: event.target.value as 'optimized' | 'best' | 'standard',
                bestAudio: event.target.value === 'best',
              }))}
            >
              <option value="optimized">Optimized (320k)</option>
              <option value="best">Best Audio</option>
              <option value="standard">Standard (160k)</option>
            </select>
          )}
          <label
            className="top-toggle has-tooltip"
            data-tooltip={`Size Cap targets ${settings.maxMegabytes.toFixed(1)} MB by adjusting export bitrate and retrying up to 5 times. Audio-only WAV uses the highest PCM profile that fits. Turn it off to preserve source quality.`}
            title="Target a maximum exported file size."
          >
            <input
              type="checkbox"
              checked={settings.sizeCapEnabled}
              onChange={(event) => setSettings((value) => ({ ...value, sizeCapEnabled: event.target.checked }))}
            />
            Size Cap
          </label>
          {isExporting ? (
            <Button variant="danger" disabled={isStoppingExport} onClick={stopExport}>
              <Square />
              {isStoppingExport ? 'Stopping…' : 'Stop Export'}
            </Button>
          ) : (
            <Button variant="primary" disabled={!clip} onClick={exportClip}>
              <Upload />
              {settings.includeVideo ? 'Export' : 'Export WAV'}
            </Button>
          )}
          <Button size="icon" variant="subtle" disabled={!lastExport} onClick={copyLastExport} title="Copy exported file to clipboard">
            <Clipboard />
          </Button>
          <Button size="icon" variant="subtle" onClick={openSaveFolder} title="Open export folder">
            <FolderOpen />
          </Button>
          <Button size="icon" variant="subtle" aria-label="Settings" title="Settings" onClick={() => setSettingsOpen(true)}>
            <Settings2 />
          </Button>
        </div>
      </header>

      <section className="workspace">
        <aside className="media-column">
          <Card className="media-bin">
            <CardHeader className="flex-row items-center justify-between">
              <CardTitle>Media Pool</CardTitle>
              {interrupted.length ? (
                <button className="recovery-button" disabled={isRecording || isExporting} title="Review interrupted recordings"
                  onClick={() => { if (!recordingBusy.current) setRecoveryOpen(true) }}>
                  <RotateCcw size={13} /> Recover ({interrupted.length})
                </button>
              ) : <Badge>{clip ? '1 clip' : 'empty'}</Badge>}
            </CardHeader>
            <CardContent className="space-y-3">
              <Button className="w-full justify-start" variant="primary" onClick={openVideo}>
                <FolderOpen />
                Open Video
              </Button>
              <Button className="w-full justify-start" variant={isRecording ? 'danger' : 'default'} onClick={() => void toggleRecording()}>
                {isRecording ? <Square /> : <Radio />}
                {isRecording ? 'Stop Recording' : isWindows ? 'Choose Source…' : 'Record Region'}
                {(recordKey || (isRecording && areaKey)) && <kbd className="ml-auto">{recordKey || areaKey}</kbd>}
              </Button>
              {isWindows && !isRecording && (
                <Button className="w-full justify-start" variant="subtle" onClick={() => void toggleRecording('area')}>
                  <CropIcon /> Record Area
                  {areaKey && <kbd className="ml-auto">{areaKey}</kbd>}
                </Button>
              )}
              <Button className="w-full justify-start" variant="subtle" disabled={!isRecording} onClick={resetRecording}>
                <Timer />
                Reset Recording
                {resetKey && <kbd className="ml-auto">{resetKey}</kbd>}
              </Button>
              {hotkeys.errors.length > 0 && <p className="shortcut-error" role="alert">{hotkeys.errors.join('. ')}. Check Settings.</p>}
              <Button className="w-full justify-start" variant="subtle" disabled={!clip} onClick={resetClipEdits}>
                <RotateCcw />
                Reset Edits
              </Button>
              <div className="media-item selected">
                <Film className="size-8" />
                <div>
                  <strong>{clipName}</strong>
                  <span>{clip ? `${clip.width}x${clip.height} | ${formatTime(clip.durationSeconds)}` : 'No active source'}</span>
                </div>
              </div>
              {lastExport && (
                <div className="grid grid-cols-2 gap-2">
                  <Button className="justify-start" variant="subtle" onClick={copyLastExport}>
                    <Copy />
                    Copy File
                  </Button>
                  <Button className="justify-start" variant="subtle" onClick={() => void tauriInvoke('reveal_path', { path: lastExport.path })}>
                    <Upload />
                    Reveal
                  </Button>
                </div>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>{isWindows ? 'Screen & Area' : 'Capture Region'}</CardTitle>
            </CardHeader>
            <CardContent className="space-y-2">
              <div className="space-y-1">
                <Label>Capture Method</Label>
                {isMac ? (
                  <Select value="avfoundation" disabled>
                    <option value="avfoundation">AVFoundation (macOS)</option>
                  </Select>
                ) : (
                  <Select value={settings.captureBackend} disabled={isRecording} onChange={(event) => selectCaptureBackend(event.target.value as AppSettings['captureBackend'])}>
                    <option value="desktopDuplication">Desktop Duplication (GPU)</option>
                    <option value="gdi">GDI (legacy)</option>
                  </Select>
                )}
              </div>
              <div className="grid grid-cols-2 gap-2">
                <NumberField label="X" value={recordingRegion.x} onChange={(x) => setRecordingRegion((region) => ({ ...region, x }))} />
                <NumberField label="Y" value={recordingRegion.y} onChange={(y) => setRecordingRegion((region) => ({ ...region, y }))} />
                <NumberField label="W" value={recordingRegion.width} onChange={(width) => setRecordingRegion((region) => ({ ...region, width }))} />
                <NumberField label="H" value={recordingRegion.height} onChange={(height) => setRecordingRegion((region) => ({ ...region, height }))} />
              </div>
            </CardContent>
          </Card>
        </aside>

        <section className={`viewer-column${isViewerFullscreen ? ' viewer-fullscreen' : ''}`}>
          <div className="viewer-toolbar">
            <span className="viewer-title">Viewer</span>
            <div className="viewer-toolbar-actions">
              <Button size="sm" variant="subtle" disabled={!clip || isCopyingFrame} onClick={copyVideoFrame} title="Copy the current video frame to the clipboard at full source resolution, without crop or resize">
                <Camera />
                {isCopyingFrame ? 'Copying…' : 'Copy Frame'}
              </Button>
              <div className="viewer-zoom-controls" aria-label="Viewer zoom controls">
                <Button size="icon" variant="ghost" disabled={!viewerSourceSize} aria-label="Zoom out" title={`Zoom Out (${commandLabel}+-)`} onClick={() => zoomViewerBy(1 / 1.25)}>
                  <Minus />
                </Button>
                <span className="viewer-zoom-readout" aria-live="polite">{Math.round(viewerView.scale * 100)}%</span>
                <Button size="icon" variant="ghost" disabled={!viewerSourceSize} aria-label="Zoom in" title={`Zoom In (${commandLabel}++)`} onClick={() => zoomViewerBy(1.25)}>
                  <Plus />
                </Button>
                <Button size="sm" variant={viewerView.mode === 'fit' ? 'primary' : 'ghost'} disabled={!viewerSourceSize} title={`Fit / Reset View (${commandLabel}+0)`} onClick={resetViewer}>
                  Fit <kbd className="zoom-key">{commandLabel}+0</kbd>
                </Button>
                <Button size="sm" variant={viewerView.mode === 'actual' ? 'primary' : 'ghost'} disabled={!viewerSourceSize} title={`Actual Size (${commandLabel}+1)`} onClick={showViewerActualSize}>
                  1:1 <kbd className="zoom-key">{commandLabel}+1</kbd>
                </Button>
                <Button size="icon" variant={isViewerFullscreen ? 'primary' : 'ghost'} disabled={!viewerSourceSize} aria-label={isViewerFullscreen ? 'Exit fullscreen viewer' : 'Fullscreen viewer'} title={`${isViewerFullscreen ? 'Exit Fullscreen' : 'Fullscreen Viewer'} (F)`} onClick={toggleViewerFullscreen}>
                  {isViewerFullscreen ? <Minimize2 /> : <Maximize2 />}
                </Button>
              </div>
              <Badge>{clip ? `${formatTime(editedCurrentTime)} / ${formatTime(keptSeconds)}` : '00:00.000'}</Badge>
            </div>
          </div>
          <div
            className={`viewer${isViewerPanning ? ' panning' : ''}`}
            ref={viewerSurfaceRef}
            onPointerDown={beginViewerPan}
            onPointerMove={moveViewerPan}
            onPointerUp={endViewerPan}
            onPointerCancel={endViewerPan}
            onLostPointerCapture={endViewerPan}
          >
            {clipMediaSrc && (
              <video
                className="viewer-video"
                ref={playbackRef}
                src={clipMediaSrc}
                preload="auto"
                playsInline
                onLoadedMetadata={(event) => {
                  const media = event.currentTarget
                  if (media.videoWidth > 0 && media.videoHeight > 0) {
                    setViewerMediaSize({ width: media.videoWidth, height: media.videoHeight })
                  }
                  bumpViewerDraw()
                }}
                onLoadedData={() => bumpViewerDraw()}
                onSeeked={handleVideoSeeked}
              />
            )}
            {previewSrc && (
              <img
                className="viewer-still"
                ref={viewerStillRef}
                src={previewSrc}
                alt=""
                onLoad={(event) => {
                  const image = event.currentTarget
                  const video = playbackRef.current
                  const videoHasSize = Boolean(video && video.videoWidth > 0 && video.videoHeight > 0)
                  if (image.naturalWidth > 0 && image.naturalHeight > 0 && !videoHasSize) {
                    setViewerMediaSize({ width: image.naturalWidth, height: image.naturalHeight })
                  }
                  bumpViewerDraw()
                }}
              />
            )}
            <canvas className="viewer-canvas" ref={viewerCanvasRef} />
            {!previewSrc && !clipMediaSrc && !suppressProxyCache && (
              <div className="empty-viewer">
                <Film className="size-12" />
                <span>{isPreparing ? 'Preparing preview' : 'Drop a video here, or open / record a clip'}</span>
              </div>
            )}
            {clip && <CropOverlay crop={crop} sourceWidth={clip.width} sourceHeight={clip.height} view={viewerView} forceAspectLock={autoFit720} onBeginEdit={() => beginEdit('Crop')} onEndEdit={finishEdit} onChange={applyCropChange} />}
          </div>
          <div className="transport">
            <Button size="icon" variant="ghost" title="Previous frame (←)" onClick={() => stepFrame(-1, true)}>
              <SkipBack />
            </Button>
            <Button size="icon" variant="primary" disabled={!clip} title={isPlaying ? 'Pause (Space)' : 'Play (Space)'} onClick={togglePlayback}>
              {isPlaying ? <Pause /> : <Play />}
            </Button>
            <Button size="icon" variant="ghost" title="Next frame (→)" onClick={() => stepFrame(1, true)}>
              <SkipForward />
            </Button>
            <Button variant="subtle" disabled={!clip} title="Tap C to mark a cut, or hold C and move to scrub. X also marks a cut." onClick={toggleCut}>
              <Scissors />
              {pendingCutStart === null ? 'Start Cut (C)' : 'End Cut (C)'}
            </Button>
            <Button variant="subtle" disabled={!clip || (selectedClip?.track === 'audio' ? audioCuts.length === 0 : cuts.length === 0)} onClick={removeCut}>
              Remove Cut
            </Button>
            <Button variant="subtle" disabled={!selectedClip && selectedClips.length === 0} onClick={deleteSelectedClip}>
              <Trash2 />
              Delete Clip (Del)
            </Button>
          </div>
        </section>

        <aside className="inspector">
          <Card>
            <CardHeader>
              <CardTitle>Inspector</CardTitle>
            </CardHeader>
            <CardContent className="space-y-4">
              <div className="section-label">
                <FolderOpen className="size-4" />
                Output
              </div>
              <div className="grid grid-cols-2 gap-2">
                <NumberField label="FPS" value={settings.frameRate} onChange={(frameRate) => setSettings((value) => ({ ...value, frameRate: clamp(frameRate, 5, 60) }))} />
                <NumberField label="Quality" value={settings.qualityTargetKbps} step={500} suffix="kbps" onChange={(qualityTargetKbps) => setSettings((value) => ({ ...value, qualityTargetKbps: clamp(qualityTargetKbps, 500, 50000) }))} />
              </div>
              <NumberField label="Max MB" value={settings.maxMegabytes} step={0.1} onChange={(maxMegabytes) => setSettings((value) => ({ ...value, maxMegabytes }))} />
              <Button className="w-full" variant="subtle" disabled={!clip} onClick={applyQualityCap}>
                <Timer />
                Apply Max Length
              </Button>
              <Separator />
              <div className="speed-panel space-y-3">
                <div className="section-label">
                  <FastForward className="size-4" />
                  Speed / Timelapse
                </div>
                <div className="speed-target">
                  {speedTarget
                    ? `${speedTarget.label}: ${formatTime(speedTargetFootage)} of footage`
                    : 'Select clips, or mark a range with [ and ]'}
                </div>
                <div className="grid grid-cols-2 gap-2">
                  <Button variant="subtle" disabled={!clip} onClick={() => markSpeed('start')}>Mark Start <kbd>[</kbd></Button>
                  <Button variant="subtle" disabled={!clip} onClick={() => markSpeed('end')}>Mark End <kbd>]</kbd></Button>
                </div>
                <div className="grid grid-cols-2 gap-2">
                  <div className="inline-number">
                    <Label>Speed</Label>
                    <Input type="number" min={MIN_SPEED} step={0.5} value={speedText} onChange={(event) => changeSpeedText(event.target.value)} />
                    <span>×</span>
                  </div>
                  <div className="inline-number">
                    <Label>Length</Label>
                    <Input type="number" min={0} step={1} value={speedLengthText} disabled={!speedTarget} onChange={(event) => changeSpeedLengthText(event.target.value)} />
                    <span>s</span>
                  </div>
                </div>
                <label className="speed-mute">
                  <input type="checkbox" checked={speedMuteAudio} onChange={(event) => setSpeedMuteAudio(event.target.checked)} />
                  Mute audio in changed range
                </label>
                <div className="grid grid-cols-2 gap-2">
                  <Button variant="primary" disabled={!speedTarget} onClick={() => applySpeed()}>Apply Speed</Button>
                  <Button variant="subtle" disabled={!speedTarget} onClick={() => applySpeed(true)}>Normal Speed</Button>
                </div>
              </div>
              <Separator />
              <div className="section-label">
                <CropIcon className="size-4" />
                Crop
              </div>
              <div className="grid grid-cols-2 gap-2">
                <NumberField label="X" value={crop.x} onChange={(x) => { beginEdit('Crop field'); applyCropChange(clip ? clampCrop({ ...crop, x }, clip.width, clip.height) : { ...crop, x }); finishEdit() }} />
                <NumberField label="Y" value={crop.y} onChange={(y) => { beginEdit('Crop field'); applyCropChange(clip ? clampCrop({ ...crop, y }, clip.width, clip.height) : { ...crop, y }); finishEdit() }} />
                <NumberField label="W" value={crop.width} onChange={(width) => { beginEdit('Crop field'); applyCropChange(clip ? clampCrop({ ...crop, width: makeEven(width) }, clip.width, clip.height) : { ...crop, width: makeEven(width) }); finishEdit() }} />
                <NumberField label="H" value={crop.height} onChange={(height) => { beginEdit('Crop field'); applyCropChange(clip ? clampCrop({ ...crop, height: makeEven(height) }, clip.width, clip.height) : { ...crop, height: makeEven(height) }); finishEdit() }} />
              </div>
              <Separator />
              <div className="section-label">
                <Maximize2 className="size-4" />
                Resize
              </div>
              <div className="grid grid-cols-2 gap-2">
                <NumberField label="W" value={outputWidth} onChange={(width) => { beginEdit('Resize field'); setAutoFit720(false); setOutputWidth(makeOutputDimension(width)); finishEdit() }} />
                <NumberField label="H" value={outputHeight} onChange={(height) => { beginEdit('Resize field'); setAutoFit720(false); setOutputHeight(makeOutputDimension(height)); finishEdit() }} />
              </div>
              <div className="output-size-summary">Crop {crop.width}x{crop.height} → Output {outputWidth}x{outputHeight}</div>
              {Math.abs(crop.width / Math.max(1, crop.height) - outputWidth / Math.max(1, outputHeight)) > 0.001 && (
                <div className="output-size-warning">Aspect mismatch: export will stretch</div>
              )}
              <Button
                className="w-full"
                variant={autoFit720 ? 'primary' : 'default'}
                onClick={() => {
                  if (!clip) {
                    return
                  }
                  beginEdit('Auto resize')
                  setAutoFit720(true)
                  setCrop(cropForAspect(clip.width, clip.height, 16 / 9))
                  setOutputWidth(1280)
                  setOutputHeight(720)
                  finishEdit()
                }}
                disabled={!clip}
              >
                Auto 1280 x 720
              </Button>
              <Button className="w-full" variant="subtle" onClick={saveSettings}>
                <Settings2 />
                Save Settings
              </Button>
              <Button className="w-full" variant="subtle" disabled={!clip || isExporting || !settings.includeVideo} onClick={benchmarkEncoders}>
                <Gauge />
                Benchmark Encoders
              </Button>
              {benchmarkResults.length > 0 && (
                <div className="benchmark-list">
                  {benchmarkResults.map((result) => (
                    <div key={result.encoderKey} className={result.success ? 'benchmark-row' : 'benchmark-row failed'}>
                      <strong>{result.encoderLabel}</strong>
                      <span>{result.success ? `${result.seconds.toFixed(1)}s | ${formatBytes(result.bytes)}` : 'unavailable'}</span>
                    </div>
                  ))}
                </div>
              )}
            </CardContent>
          </Card>
        </aside>
      </section>

      <section className="timeline-panel">
        <div className="timeline-header">
          <div className="timecode">{formatTime(editedCurrentTime)}</div>
          <div className="zoom-control">
            <Button size="icon" variant={snappingEnabled ? 'primary' : 'subtle'} onClick={() => setSnappingEnabled((value) => !value)}>
              <Magnet />
            </Button>
            <Button size="icon" variant={syncLinked ? 'primary' : 'subtle'} onClick={toggleTrackLink}>
              <Link2 />
            </Button>
            <span>Zoom</span>
            <input
              aria-label="Timeline zoom"
              className="timeline-zoom"
              type="range"
              min={1}
              max={80}
              step={0.1}
              value={timelineZoom}
              disabled={!clip}
              onChange={(event) => setTimelineZoomAround(Number(event.target.value))}
            />
            <Badge>{timelineZoom.toFixed(1)}x</Badge>
          </div>
          <div className="timeline-stats">
            <Badge>{formatTime(0)} to {formatTime(keptSeconds)}</Badge>
            <Badge>{formatTime(keptSeconds)} kept</Badge>
            <Badge>{settings.sizeCapEnabled ? `${settings.maxMegabytes.toFixed(1)} MB target` : 'source quality'}</Badge>
            <Badge>{formatTime(qualityMaxSeconds)} max length</Badge>
          </div>
        </div>
        <div className="timeline-grid">
          <div className="track-labels">
            <div className="track-label-spacer" />
            <TrackLabel name="V1" detail="Video 1" />
            <TrackLabel name="A1" detail={clip ? 'Source' : ''} />
          </div>
          <div
            className={isTimelinePanning ? 'tracks panning' : isCScrubbing ? 'tracks c-scrub' : 'tracks'}
            ref={timelineSurfaceRef}
            onPointerDown={(event) => {
              if (!clip) {
                return
              }
              if (event.button === 1) {
                event.preventDefault()
                setIsTimelinePanning(true)
                timelineDragRef.current = { mode: 'pan', element: event.currentTarget, startX: event.clientX, startTimelineStart: timelineStart }
                event.currentTarget.setPointerCapture(event.pointerId)
                return
              }
              if (event.button === 0 && !cScrubModeRef.current) {
                const target = event.target as HTMLElement | null
                if (target?.closest('.timeline-clip') || target?.closest('.ruler')) {
                  return
                }
                const rect = event.currentTarget.getBoundingClientRect()
                const startX = clamp(event.clientX - rect.left, 0, rect.width)
                const startY = clamp(event.clientY - rect.top, 0, rect.height)
                const selection = { startX, startY, currentX: startX, currentY: startY }
                clearClipSelection()
                setMarqueeSelection(selection)
                timelineDragRef.current = { mode: 'marquee', element: event.currentTarget, ...selection }
                event.currentTarget.setPointerCapture(event.pointerId)
                return
              }
              if (event.button === 0 && cScrubModeRef.current) {
                timelineDragRef.current = { mode: 'seek', element: event.currentTarget }
                event.currentTarget.setPointerCapture(event.pointerId)
                applyTimelineDrag(event.currentTarget, event.clientX)
              }
            }}
            onPointerMove={(event) => {
              const drag = timelineDragRef.current
              if (!clip || !drag) {
                return
              }
              if (drag.mode === 'marquee') {
                updateMarqueeSelection(drag, event.clientX, event.clientY)
                return
              }
              if (drag.mode === 'pan') {
                const deltaSeconds = ((drag.startX - event.clientX) / Math.max(1, drag.element.getBoundingClientRect().width)) * timelineViewport.span
                setTimelineStart(clamp(drag.startTimelineStart + deltaSeconds, 0, Math.max(0, timelineViewport.duration - timelineViewport.span)))
                return
              }
              applyTimelineDrag(drag.element, event.clientX)
            }}
            onPointerUp={(event) => {
              const drag = timelineDragRef.current
              if (drag?.mode === 'marquee') {
                updateMarqueeSelection(drag, event.clientX, event.clientY)
              }
              timelineDragRef.current = null
              setMarqueeSelection(null)
              setIsTimelinePanning(false)
              setIsTimelinePreviewing(false)
              setLockedTimelineDuration(null)
              flushPendingVideoSeek()
              finishEdit()
              if (exactFrameAfterDragRef.current) {
                exactFrameAfterDragRef.current = false
                void showExactFrame(currentTimeRef.current)
              }
              if (event.currentTarget.hasPointerCapture(event.pointerId)) {
                event.currentTarget.releasePointerCapture(event.pointerId)
              }
            }}
            onPointerCancel={(event) => {
              timelineDragRef.current = null
              setMarqueeSelection(null)
              setIsTimelinePanning(false)
              setIsTimelinePreviewing(false)
              setLockedTimelineDuration(null)
              exactFrameAfterDragRef.current = false
              flushPendingVideoSeek()
              finishEdit()
              if (event.currentTarget.hasPointerCapture(event.pointerId)) {
                event.currentTarget.releasePointerCapture(event.pointerId)
              }
            }}
            onAuxClick={(event) => {
              if (event.button === 1) {
                event.preventDefault()
              }
            }}
            onWheel={(event) => {
              if (!clip) {
                return
              }
              event.preventDefault()
              const rect = event.currentTarget.getBoundingClientRect()
              const ratio = clamp((event.clientX - rect.left) / Math.max(1, rect.width), 0, 1)
              const anchor = timelineViewport.start + ratio * timelineViewport.span
              if (event.ctrlKey || event.altKey) {
                setTimelineZoomAround(timelineZoom * (event.deltaY < 0 ? 1.18 : 0.85), anchor, ratio)
              } else {
                const deltaSeconds = (event.deltaY / Math.max(1, rect.width)) * timelineViewport.span
                setTimelineStart((value) => clamp(value + deltaSeconds, 0, Math.max(0, timelineViewport.duration - timelineViewport.span)))
              }
            }}
          >
            <div
              className="ruler"
              onPointerDown={(event) => {
                if (!clip || event.button !== 0) {
                  return
                }
                beginTimelineDrag(event, { mode: 'seek' })
                seekTimeline(secondsFromTimelinePointer(event.currentTarget, event.clientX))
              }}
            >
              {Array.from({ length: 12 }, (_, index) => (
                <span key={index}>{formatTime(timelineViewport.start + timelineViewport.span * (index / 11))}</span>
              ))}
            </div>
            <div className="playhead" style={{ left: `${clip ? timelinePercent(sourceToTimelineTime(currentTime, videoClipSegments), timelineViewport) : 0}%` }} />
            <div className="video-track">
              {videoClipSegments.map((segment, index) => (
                <div
                  className={`video-clip timeline-clip${segment.speed ? ' speed-clip' : ''}${isClipSelected('video', index) ? ' selected' : ''}`}
                  key={`video-${segment.start}-${segment.end}`}
                  onPointerDown={(event) => {
                    if (event.button !== 0) {
                      return
                    }
                    if (cScrubModeRef.current && timelineSurfaceRef.current) {
                      seekTimeline(secondsFromTimelinePointer(timelineSurfaceRef.current, event.clientX))
                      return
                    }
                    event.stopPropagation()
                    selectClip({ track: 'video', index })
                  }}
                  style={timelineRangeStyle(segment.start, segment.end, timelineViewport)}
                >
                  {(['left', 'right'] as const).map((edge) => {
                    const drag = edgeDragForSegment(segment, edge, 'video')
                    return drag && <span className={`clip-edge clip-edge-${edge}`} key={edge} onPointerDown={(event) => beginTimelineDrag(event, drag)} />
                  })}
                  {getSegmentFrames(segment).map((frame, tileIndex) => (
                    <img key={`${frame}-${tileIndex}`} src={convertFileSrc(frame)} alt="" />
                  ))}
                  {segment.speed && <span className="speed-badge">{formatSpeed(segment.speed)}×</span>}
                  <strong>{index === 0 ? clipName : `${clipName} (${index + 1})`}</strong>
                </div>
              ))}
            </div>
            <div className={clip ? 'audio-track has-source' : 'audio-track'}>
              {audioClipSegments.map((segment, index) => (
                <div
                  className={`audio-clip timeline-clip${segment.speed ? ' speed-clip' : ''}${isClipSelected('audio', index) ? ' selected' : ''}`}
                  key={`audio-${segment.start}-${segment.end}`}
                  onPointerDown={(event) => {
                    if (event.button !== 0) {
                      return
                    }
                    if (cScrubModeRef.current && timelineSurfaceRef.current) {
                      seekTimeline(secondsFromTimelinePointer(timelineSurfaceRef.current, event.clientX))
                      return
                    }
                    event.stopPropagation()
                    selectClip({ track: 'audio', index })
                  }}
                  style={timelineRangeStyle(segment.start, segment.end, timelineViewport)}
                >
                  {(['left', 'right'] as const).map((edge) => {
                    const drag = edgeDragForSegment(segment, edge, 'audio')
                    return drag && <span className={`clip-edge clip-edge-${edge}`} key={edge} onPointerDown={(event) => beginTimelineDrag(event, drag)} />
                  })}
                  {segment.speed && <span className="speed-badge">{formatSpeed(segment.speed)}×</span>}
                  <TimelineWaveform
                    gainDb={settings.audioGainDb}
                    isLoading={isGeneratingWaveform}
                    onBeginEdit={() => beginEdit('Audio gain')}
                    onEndEdit={finishEdit}
                    onGainChange={(audioGainDb) => setSettings((value) => ({ ...value, audioGainDb }))}
                    range={{ start: segment.sourceStart, end: segment.sourceEnd }}
                    waveform={waveform}
                  />
                </div>
              ))}
            </div>
            {pendingCutStart !== null && (
              <div
                className="pending-cut-band"
                style={timelineRangeStyle(
                  sourceToTimelineTime(Math.min(pendingCutStart, currentTime), videoClipSegments),
                  sourceToTimelineTime(Math.max(pendingCutStart, currentTime), videoClipSegments),
                  timelineViewport,
                )}
              />
            )}
            {speedMarkStart !== null && (
              <div
                className="speed-mark-band"
                style={timelineRangeStyle(
                  sourceToTimelineTime(Math.min(speedMarkStart, speedMarkEnd ?? currentTime), videoClipSegments),
                  sourceToTimelineTime(Math.max(speedMarkStart, speedMarkEnd ?? currentTime), videoClipSegments),
                  timelineViewport,
                )}
              />
            )}
            {marqueeSelection && (
              <div className="selection-marquee" style={marqueeSelectionStyle(marqueeSelection)} />
            )}
          </div>
        </div>
        <div className="trim-controls">
          <Button variant="subtle" disabled={!clip} onClick={() => setTrimPoint('in')}>
            <ChevronLeft /> Set In (I)
          </Button>
          <Button variant="subtle" disabled={!clip} onClick={() => setTrimPoint('out')}>
            Set Out (O) <ChevronRight />
          </Button>
          <Button variant="subtle" disabled={!clip} onClick={() => goToTrimPoint('in')}>Go In (Shift+I)</Button>
          <Button variant="subtle" disabled={!clip} onClick={() => goToTrimPoint('out')}>Go Out (Shift+O)</Button>
        </div>
      </section>
      {recoveryOpen && (
        <RecordingRecovery takes={interrupted} settings={settings} hasClip={!!clip}
          close={() => setRecoveryOpen(false)}
          finished={(id, recovered) => {
            setInterrupted(items => items.filter(item => item.id !== id))
            if (recovered || interrupted.length === 1) setRecoveryOpen(false)
            if (recovered) void loadClip(recovered)
          }} />
      )}
      {settingsOpen && (
        <div className="modal-backdrop" role="presentation" onMouseDown={() => setSettingsOpen(false)}>
          <section className="settings-modal" role="dialog" aria-modal="true" aria-label="Settings" onMouseDown={(event) => event.stopPropagation()}>
            <div className="modal-header">
              <div className="section-label">
                <Settings2 className="size-4" />
                Settings
              </div>
              <Button size="icon" variant="ghost" onClick={() => setSettingsOpen(false)}>
                x
              </Button>
            </div>
            <div className="modal-grid">
              <div className="inline-field">
                <LabeledInput label="Save Folder" value={settings.saveFolder} onChange={(saveFolder) => setSettings((value) => ({ ...value, saveFolder }))} />
                <Button size="icon" variant="subtle" onClick={browseSaveFolder}>
                  <FolderOpen />
                </Button>
              </div>
              <Button className="w-full" variant="subtle" onClick={openSaveFolder}>
                <FolderOpen />
                Open Save Folder
              </Button>
              <div className="inline-field">
                <LabeledInput label="FFmpeg Path" value={settings.ffmpegPath} onChange={(ffmpegPath) => setSettings((value) => ({ ...value, ffmpegPath }))} />
                <Button size="icon" variant="subtle" onClick={browseFfmpeg}>
                  <FolderOpen />
                </Button>
              </div>
              <div className="space-y-1">
                <Label>Encoder</Label>
                <Select value={settings.exportEncoderKey} onChange={(event) => setSettings((value) => ({ ...value, exportEncoderKey: event.target.value }))}>
                  {encoders.map(([value, label]) => (
                    <option key={value} value={value}>
                      {label}
                    </option>
                  ))}
                </Select>
                {settings.exportEncoderKey === 'h264-nvenc-balanced' && (
                  <p className="text-xs text-muted-foreground">Faster exports. With Size Cap on, the first file that fits is kept.</p>
                )}
              </div>
              <div className="space-y-1">
                <Label>Audio Quality</Label>
                <Select
                  value={settings.audioQuality ?? (settings.bestAudio ? 'best' : 'standard')}
                  onChange={(event) => setSettings((value) => ({
                    ...value,
                    audioQuality: event.target.value as 'optimized' | 'best' | 'standard',
                    bestAudio: event.target.value === 'best',
                  }))}
                >
                  <option value="optimized">Optimized (320 kbps AAC compressed - Recommended)</option>
                  <option value="best">Best Audio (24-bit Lossless WAV / 320 kbps MP4)</option>
                  <option value="standard">Standard (160 kbps AAC)</option>
                </Select>
              </div>
              <div className="inline-field">
                <div className="space-y-1">
                  <Label>Audio Device</Label>
                  <Select value={settings.audioDeviceName} onChange={(event) => setSettings((value) => ({ ...value, audioDeviceName: event.target.value }))}>
                    <option value="">System audio (default)</option>
                    {audioDevices.map((device) => (
                      <option key={device} value={device}>
                        {device}
                      </option>
                    ))}
                  </Select>
                </div>
                <Button size="icon" variant="subtle" onClick={scanAudioDevices}>
                  <Gauge />
                </Button>
              </div>
              <LabeledInput label={isWindows ? 'Area Hotkey' : 'Record Hotkey'} value={settings.recordHotkey} onChange={(recordHotkey) => setSettings((value) => ({ ...value, recordHotkey }))} />
              <LabeledInput label="Reset Hotkey" value={settings.resetHotkey} onChange={(resetHotkey) => setSettings((value) => ({ ...value, resetHotkey }))} />
              {isWindows && <>
                <LabeledInput label="Window Picker Hotkey" value={settings.pickerHotkey} onChange={(pickerHotkey) => setSettings((value) => ({ ...value, pickerHotkey }))} />
                <LabeledInput label="Alternate Picker Hotkey" value={settings.alternatePickerHotkey} onChange={(alternatePickerHotkey) => setSettings((value) => ({ ...value, alternatePickerHotkey }))} />
              </>}
              <LabeledInput label="GitHub Update URL" value={settings.githubRepositoryUrl} onChange={(githubRepositoryUrl) => setSettings((value) => ({ ...value, githubRepositoryUrl }))} />
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={settings.startWithWindows}
                  onChange={(event) => setSettings((value) => ({ ...value, startWithWindows: event.target.checked }))}
                />
                {isMac ? 'Open at login' : 'Start with Windows'}
              </label>
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={settings.startHiddenInTray}
                  disabled={!settings.startWithWindows}
                  onChange={(event) => setSettings((value) => ({ ...value, startHiddenInTray: event.target.checked }))}
                />
                {isMac ? 'Start hidden in menu bar' : 'Start hidden in tray'}
              </label>
            </div>
            <div className="modal-actions">
              {(settingsError || hotkeys.errors.length > 0) && <span className="shortcut-error mr-auto" role="alert">{settingsError || hotkeys.errors.join('. ')}</span>}
              <Button variant="subtle" disabled={isCheckingUpdate} onClick={checkForUpdates}>
                <Upload />
                Update
              </Button>
              <Button variant="primary" onClick={saveSettings}>
                <Settings2 />
                Save Settings
              </Button>
            </div>
          </section>
        </div>
      )}
      {fileDropOverlay && (
        <div
          className={`file-drop-overlay${fileDropOverlay.kind === 'unsupported' ? ' unsupported' : ''}`}
          aria-live="polite"
        >
          <div className="file-drop-frame">
            <div className="file-drop-card">
              <Film className="size-8" />
              <strong>{fileDropOverlay.kind === 'valid' ? 'Drop video to open' : 'Unsupported file'}</strong>
              <span className="file-drop-name">{fileDropOverlay.fileName}</span>
              {fileDropOverlay.kind === 'valid' && fileDropOverlay.totalCount > 1 && (
                <span className="file-drop-hint">Opening the first video file</span>
              )}
              {fileDropOverlay.kind === 'unsupported' && (
                <span className="file-drop-hint">Drop a video file (MP4, MOV, MKV, WebM, AVI, GIF…)</span>
              )}
            </div>
          </div>
        </div>
      )}
      <div className="debug-status">{status}</div>
    </main>
  )
}

function TimelineWaveform({
  waveform,
  range,
  gainDb,
  isLoading,
  onBeginEdit,
  onEndEdit,
  onGainChange,
}: {
  waveform: WaveformPeakData | null
  range: { start: number; end: number }
  gainDb: number
  isLoading: boolean
  onBeginEdit: () => void
  onEndEdit: () => void
  onGainChange: (gainDb: number) => void
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null)
  const dragRef = useRef<{ startY: number; startGain: number; isDragging: boolean } | null>(null)
  const [cursor, setCursor] = useState('default')

  const finishGainDrag = (event: ReactPointerEvent<HTMLCanvasElement>) => {
    const drag = dragRef.current
    dragRef.current = null
    if (drag?.isDragging) {
      onEndEdit()
    }
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  useEffect(() => {
    const canvas = canvasRef.current
    const channel = waveform?.channels[0]
    if (!canvas) {
      return
    }
    const rect = canvas.getBoundingClientRect()
    const dpr = window.devicePixelRatio || 1
    canvas.width = Math.max(1, Math.floor(rect.width * dpr))
    canvas.height = Math.max(1, Math.floor(rect.height * dpr))
    const context = canvas.getContext('2d')
    if (!context) {
      return
    }
    context.setTransform(dpr, 0, 0, dpr, 0, 0)
    context.clearRect(0, 0, rect.width, rect.height)
    context.fillStyle = '#203f31'
    context.fillRect(0, 0, rect.width, rect.height)
    const centerY = rect.height / 2
    const gainY = gainToY(gainDb, rect.height)
    context.strokeStyle = '#d6f7e5'
    context.globalAlpha = 0.9
    context.lineWidth = 1
    if (channel && channel.maximums.length > 0) {
      const count = Math.min(channel.minimums.length, channel.maximums.length)
      const gain = dbToLinear(gainDb)
      const amp = Math.max(1, rect.height * 0.47)
      for (let x = 0; x < rect.width; x += 1) {
        const secondA = range.start + (x / Math.max(1, rect.width)) * Math.max(0.001, range.end - range.start)
        const secondB = range.start + ((x + 1) / Math.max(1, rect.width)) * Math.max(0.001, range.end - range.start)
        const indexA = clamp(Math.floor((secondA / Math.max(0.001, waveform.durationSeconds)) * count), 0, count - 1)
        const indexB = clamp(Math.ceil((secondB / Math.max(0.001, waveform.durationSeconds)) * count), indexA + 1, count)
        let minValue = 0
        let maxValue = 0
        for (let index = indexA; index < indexB; index += 1) {
          minValue = Math.min(minValue, channel.minimums[index])
          maxValue = Math.max(maxValue, channel.maximums[index])
        }
        const min = clamp(minValue * gain, -1, 1)
        const max = clamp(maxValue * gain, -1, 1)
        context.beginPath()
        context.moveTo(x + 0.5, centerY - max * amp)
        context.lineTo(x + 0.5, centerY - min * amp)
        context.stroke()
      }
    }
    context.globalAlpha = 1
    context.strokeStyle = 'rgba(255,255,255,0.42)'
    context.beginPath()
    context.moveTo(0, centerY)
    context.lineTo(rect.width, centerY)
    context.stroke()
    context.strokeStyle = '#f4f7fb'
    context.globalAlpha = 0.88
    context.lineWidth = 1.5
    context.beginPath()
    context.moveTo(0, gainY)
    context.lineTo(rect.width, gainY)
    context.stroke()
    context.globalAlpha = 1
  }, [gainDb, range.end, range.start, waveform])

  return (
    <div className="waveform-canvas-wrap">
      <canvas
        aria-label="Source waveform"
        className="waveform-canvas"
        onDoubleClick={(event) => {
          const rect = event.currentTarget.getBoundingClientRect()
          const y = event.clientY - rect.top
          const gainY = gainToY(gainDb, rect.height)
          if (Math.abs(y - gainY) <= 12) {
            event.preventDefault()
            event.stopPropagation()
            onBeginEdit()
            onGainChange(0)
            onEndEdit()
          }
        }}
        onPointerDown={(event) => {
          if (event.button !== 0) {
            return
          }
          const rect = event.currentTarget.getBoundingClientRect()
          const y = event.clientY - rect.top
          const gainY = gainToY(gainDb, rect.height)
          if (Math.abs(y - gainY) > 8) {
            // Clicking above or below line will NOT change audio level!
            // Let the event bubble up to select the audio clip.
            return
          }
          event.preventDefault()
          event.stopPropagation()
          dragRef.current = { startY: y, startGain: gainDb, isDragging: false }
          event.currentTarget.setPointerCapture(event.pointerId)
        }}
        onPointerMove={(event) => {
          const rect = event.currentTarget.getBoundingClientRect()
          const y = event.clientY - rect.top
          const gainY = gainToY(gainDb, rect.height)
          const drag = dragRef.current
          if (!drag) {
            setCursor(Math.abs(y - gainY) <= 8 ? 'ns-resize' : 'default')
            return
          }
          event.preventDefault()
          event.stopPropagation()
          const dy = y - drag.startY
          if (!drag.isDragging) {
            if (Math.abs(dy) >= 3) {
              drag.isDragging = true
              onBeginEdit()
            }
          }
          if (drag.isDragging) {
            const newY = gainToY(drag.startGain, rect.height) + dy
            onGainChange(yToGain(newY, rect.height))
          }
        }}
        onPointerUp={finishGainDrag}
        onPointerCancel={finishGainDrag}
        onLostPointerCapture={finishGainDrag}
        ref={canvasRef}
        style={{ cursor }}
      />
      <div className="waveform-readout">{isLoading ? 'Waveform' : `${gainDb >= 0 ? '+' : ''}${gainDb.toFixed(1)} dB`}</div>
    </div>
  )
}

function RegionSelector() {
  const [start, setStart] = useState<{ x: number; y: number } | null>(null)
  const [current, setCurrent] = useState<{ x: number; y: number } | null>(null)
  const finishedRef = useRef(false)
  // Each display gets its own selector window; its origin turns window
  // coordinates into global display points.
  const origin = useMemo(() => {
    const params = new URLSearchParams(window.location.search)
    return { x: Number(params.get('originX')) || 0, y: Number(params.get('originY')) || 0 }
  }, [])

  const finish = async (region: Omit<RecordingRequest, 'settings'> | null) => {
    if (finishedRef.current) {
      return
    }
    finishedRef.current = true
    await invoke('finish_region_selection', { region })
  }

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        void finish(null)
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [])

  const rect = start && current
    ? {
        left: Math.min(start.x, current.x),
        top: Math.min(start.y, current.y),
        width: Math.abs(current.x - start.x),
        height: Math.abs(current.y - start.y),
      }
    : null

  return (
    <main
      className="region-selector"
      onContextMenu={(event) => {
        event.preventDefault()
        void finish(null)
      }}
      onPointerDown={(event) => {
        if (event.button !== 0) {
          return
        }
        setStart({ x: event.clientX, y: event.clientY })
        setCurrent({ x: event.clientX, y: event.clientY })
        event.currentTarget.setPointerCapture(event.pointerId)
      }}
      onPointerMove={(event) => {
        if (start) {
          setCurrent({ x: event.clientX, y: event.clientY })
        }
      }}
      onPointerUp={(event) => {
        if (!start || event.button !== 0) {
          return
        }
        if (event.currentTarget.hasPointerCapture(event.pointerId)) {
          event.currentTarget.releasePointerCapture(event.pointerId)
        }
        const width = Math.round(Math.abs(event.clientX - start.x))
        const height = Math.round(Math.abs(event.clientY - start.y))
        if (width < 8 || height < 8) {
          setStart(null)
          setCurrent(null)
          return
        }
        void finish({
          x: Math.round(origin.x + Math.min(start.x, event.clientX)),
          y: Math.round(origin.y + Math.min(start.y, event.clientY)),
          width,
          height,
        })
      }}
      tabIndex={0}
    >
      <div className="selector-help">Drag to select recording region. Escape cancels.</div>
      {rect && <div className="selector-rect" style={rect} />}
    </main>
  )
}

function RecordingOverlay() {
  const [elapsed, setElapsed] = useState(0)

  useEffect(() => {
    const started = performance.now()
    const timer = window.setInterval(() => setElapsed((performance.now() - started) / 1000), 100)
    return () => window.clearInterval(timer)
  }, [])

  const total = Math.floor(elapsed)
  const hours = Math.floor(total / 3600)
  const minutes = Math.floor((total % 3600) / 60)
  const secondsPart = total % 60
  const pad = (value: number) => value.toString().padStart(2, '0')
  const label = hours > 0 ? `${pad(hours)}:${pad(minutes)}:${pad(secondsPart)}` : `${pad(minutes)}:${pad(secondsPart)}`

  return (
    <main className="recording-overlay">
      <div className="recording-overlay-timer">{label}</div>
      <div className="recording-overlay-frame" />
    </main>
  )
}

function NumberField({
  label,
  value,
  step = 1,
  compact = false,
  suffix,
  onChange,
}: {
  label: string
  value: number
  step?: number
  compact?: boolean
  suffix?: string
  onChange: (value: number) => void
}) {
  return (
    <div className={compact ? 'compact-number inline-number' : 'inline-number'}>
      <Label>{label}</Label>
      <Input type="number" value={value} step={step} onChange={(event) => onChange(Number(event.target.value) || 0)} />
      {suffix && <span>{suffix}</span>}
    </div>
  )
}

function LabeledInput({ label, value, onChange }: { label: string; value: string; onChange: (value: string) => void }) {
  return (
    <div className="space-y-1">
      <Label>{label}</Label>
      <Input value={value} onChange={(event) => onChange(event.target.value)} />
    </div>
  )
}

function TrackLabel({ name, detail }: { name: string; detail: string }) {
  return (
    <div className="track-label">
      <Badge>{name}</Badge>
      <span>{detail}</span>
    </div>
  )
}

function CropOverlay({
  crop,
  sourceWidth,
  sourceHeight,
  view,
  forceAspectLock,
  onBeginEdit,
  onEndEdit,
  onChange,
}: {
  crop: Crop
  sourceWidth: number
  sourceHeight: number
  view: ViewerView
  forceAspectLock: boolean
  onBeginEdit: () => void
  onEndEdit: () => void
  onChange: (crop: Crop) => void
}) {
  const layerRef = useRef<HTMLDivElement | null>(null)
  const dragRef = useRef<{ mode: 'move' | 'tl' | 'tr' | 'bl' | 'br'; start: ViewerPoint; crop: Crop } | null>(null)
  const rect = sourceRectToViewport(crop, view)

  const sourcePointFromClient = (clientX: number, clientY: number) => {
    const bounds = layerRef.current?.getBoundingClientRect()
    return viewportToSource({
      x: clientX - (bounds?.left ?? 0),
      y: clientY - (bounds?.top ?? 0),
    }, view)
  }

  const applyDrag = (clientX: number, clientY: number, lockAspect: boolean) => {
    const drag = dragRef.current
    if (!drag) {
      return
    }
    const current = sourcePointFromClient(clientX, clientY)
    const dx = Math.round(current.x - drag.start.x)
    const dy = Math.round(current.y - drag.start.y)
    const c = drag.crop
    const next = (lockAspect || forceAspectLock) && drag.mode !== 'move'
      ? resizeRectWithLockedAspect(c, { width: sourceWidth, height: sourceHeight }, drag.mode, { x: dx, y: dy })
      : drag.mode === 'move'
        ? { ...c, x: c.x + dx, y: c.y + dy }
        : drag.mode === 'tl'
          ? { x: c.x + dx, y: c.y + dy, width: c.width - dx, height: c.height - dy }
          : drag.mode === 'tr'
            ? { x: c.x, y: c.y + dy, width: c.width + dx, height: c.height - dy }
            : drag.mode === 'bl'
              ? { x: c.x + dx, y: c.y, width: c.width - dx, height: c.height + dy }
              : { x: c.x, y: c.y, width: c.width + dx, height: c.height + dy }
    onChange(clampCropForDrag(next, sourceWidth, sourceHeight, drag.mode))
  }

  const beginDrag = (event: ReactPointerEvent<HTMLElement>, mode: 'move' | 'tl' | 'tr' | 'bl' | 'br') => {
    if (event.button !== 0) {
      return
    }
    event.stopPropagation()
    onBeginEdit()
    dragRef.current = { mode, start: sourcePointFromClient(event.clientX, event.clientY), crop }
    event.currentTarget.setPointerCapture(event.pointerId)
  }

  const finishDrag = (event: ReactPointerEvent<HTMLElement>) => {
    if (!dragRef.current) {
      return
    }
    dragRef.current = null
    onEndEdit()
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  return (
    <div className="crop-layer" ref={layerRef}>
      <div
        className="crop-overlay"
        title="Drag to move. Hold Shift while dragging a corner to lock the current aspect ratio."
        style={{
          left: rect.x,
          top: rect.y,
          width: rect.width,
          height: rect.height,
        }}
        onPointerDown={(event) => beginDrag(event, 'move')}
        onPointerMove={(event) => applyDrag(event.clientX, event.clientY, event.shiftKey)}
        onPointerUp={finishDrag}
        onPointerCancel={finishDrag}
        onLostPointerCapture={finishDrag}
      >
        {(['tl', 'tr', 'bl', 'br'] as const).map((mode) => (
          <i
            className={`crop-handle ${mode}`}
            key={mode}
            onPointerDown={(event) => beginDrag(event, mode)}
            onPointerMove={(event) => applyDrag(event.clientX, event.clientY, event.shiftKey)}
            onPointerUp={finishDrag}
            onPointerCancel={finishDrag}
            onLostPointerCapture={finishDrag}
          />
        ))}
      </div>
    </div>
  )
}

function mergeCuts(cuts: CutRange[]) {
  const ordered = [...cuts].sort((a, b) => a.start - b.start)
  const merged: CutRange[] = []
  for (const cut of ordered) {
    if (cut.end <= cut.start) {
      continue
    }
    const previous = merged[merged.length - 1]
    if (!previous || cut.start > previous.end) {
      merged.push(cut)
    } else {
      previous.end = Math.max(previous.end, cut.end)
    }
  }
  return merged
}

function cloneCuts(cuts: CutRange[]) {
  return cuts.map((cut) => ({ ...cut }))
}

function editSnapshotsEqual(left: EditSnapshot, right: EditSnapshot) {
  return left.trimStart === right.trimStart
    && left.trimEnd === right.trimEnd
    && left.timelineOffset === right.timelineOffset
    && left.audioTrimStart === right.audioTrimStart
    && left.audioTrimEnd === right.audioTrimEnd
    && left.audioTimelineOffset === right.audioTimelineOffset
    && left.outputWidth === right.outputWidth
    && left.outputHeight === right.outputHeight
    && left.autoFit720 === right.autoFit720
    && left.audioGainDb === right.audioGainDb
    && left.crop.x === right.crop.x
    && left.crop.y === right.crop.y
    && left.crop.width === right.crop.width
    && left.crop.height === right.crop.height
    && cutsEqual(left.cuts, right.cuts)
    && cutsEqual(left.audioCuts, right.audioCuts)
    && left.speedRanges.length === right.speedRanges.length
    && left.speedRanges.every((range, index) => {
      const other = right.speedRanges[index]
      return range.start === other.start && range.end === other.end && range.speed === other.speed && range.muteAudio === other.muteAudio
    })
}

function cutsEqual(left: CutRange[], right: CutRange[]) {
  return left.length === right.length
    && left.every((cut, index) => cut.start === right[index].start && cut.end === right[index].end)
}

function cutEditBounds(cuts: CutRange[], index: number, mode: 'cut-start' | 'cut-end', trimStart: number, trimEnd: number) {
  const cut = cuts[index]
  if (!cut) {
    return { min: trimStart, max: trimEnd }
  }
  if (mode === 'cut-start') {
    const previous = cuts[index - 1]
    return {
      min: previous ? previous.end + 0.033 : trimStart,
      max: cut.end - 0.033,
    }
  }
  const next = cuts[index + 1]
  return {
    min: cut.start + 0.033,
    max: next ? next.start - 0.033 : trimEnd,
  }
}

function normalizePlayableSourceTime(value: number, cuts: CutRange[], trimStart: number, trimEnd: number) {
  let next = clamp(value, trimStart, trimEnd)
  for (const cut of [...cuts].sort((a, b) => a.start - b.start)) {
    if (next >= cut.start && next < cut.end) {
      next = cut.end
    }
  }
  return clamp(next, trimStart, trimEnd)
}

function nextPlayableSourceTime(previous: number, rawNext: number, cuts: CutRange[], trimStart: number, trimEnd: number) {
  let next = clamp(rawNext, trimStart, trimEnd)
  for (const cut of [...cuts].sort((a, b) => a.start - b.start)) {
    if (cut.end <= trimStart || cut.start >= trimEnd) {
      continue
    }
    const cutStart = clamp(cut.start, trimStart, trimEnd)
    const cutEnd = clamp(cut.end, trimStart, trimEnd)
    if (previous <= cutStart && next >= cutStart) {
      next = cutEnd + Math.max(0, next - cutStart)
    } else if (next >= cutStart && next < cutEnd) {
      next = cutEnd
    }
  }
  return clamp(next, trimStart, trimEnd)
}

function buildDisplayClips(start: number, end: number, cuts: CutRange[], offset = 0, speedRanges: SpeedRange[] = []): DisplayClip[] {
  return buildTimelineSegments(start, end, cuts, offset, speedRanges)
}

function formatSpeed(speed: number) {
  return speed >= 10 ? String(Math.round(speed * 10) / 10) : String(Math.round(speed * 100) / 100)
}

function formatSeconds(value: number) {
  return String(Math.round(value * 100) / 100)
}




function timelineHasClipAt(timelineSeconds: number, clips: DisplayClip[]) {
  return clips.some((clip) => timelineSeconds >= clip.start && timelineSeconds <= clip.end)
}


function uniqueClipSelections(selections: ClipSelection[]) {
  const seen = new Set<string>()
  return selections.filter((selection) => {
    const key = `${selection.track}:${selection.index}`
    if (seen.has(key)) {
      return false
    }
    seen.add(key)
    return true
  })
}

function marqueeSelectionStyle(selection: NonNullable<MarqueeSelection>) {
  const left = Math.min(selection.startX, selection.currentX)
  const top = Math.min(selection.startY, selection.currentY)
  return {
    left: `${left}px`,
    top: `${top}px`,
    width: `${Math.abs(selection.currentX - selection.startX)}px`,
    height: `${Math.abs(selection.currentY - selection.startY)}px`,
  }
}

function clampCrop(crop: Crop, sourceWidth: number, sourceHeight: number) {
  return clampCropRect(crop, { width: sourceWidth, height: sourceHeight })
}

function clampCropForDrag(crop: Crop, sourceWidth: number, sourceHeight: number, mode: 'move' | 'tl' | 'tr' | 'bl' | 'br') {
  return clampCropRect(crop, { width: sourceWidth, height: sourceHeight }, mode)
}

function cropForAspect(sourceWidth: number, sourceHeight: number, aspect: number) {
  const sourceAspect = sourceWidth / Math.max(1, sourceHeight)
  if (sourceAspect > aspect) {
    const width = makeEven(sourceHeight * aspect)
    return clampCrop({ x: Math.round((sourceWidth - width) / 2), y: 0, width, height: sourceHeight }, sourceWidth, sourceHeight)
  }
  const height = makeEven(sourceWidth / aspect)
  return clampCrop({ x: 0, y: Math.round((sourceHeight - height) / 2), width: sourceWidth, height }, sourceWidth, sourceHeight)
}

function makeEven(value: number) {
  const rounded = Math.max(2, Math.round(value))
  return rounded % 2 === 0 ? rounded : rounded - 1
}

function makeOutputDimension(value: number) {
  return clamp(makeEven(value), 2, 16384)
}

function timelinePercent(secondsAt: number, viewport: { start: number; span: number }) {
  return ((secondsAt - viewport.start) / Math.max(0.001, viewport.span)) * 100
}

function timelineRangeStyle(start: number, end: number, viewport: { start: number; span: number }) {
  const left = timelinePercent(start, viewport)
  return {
    left: `${left}%`,
    width: `${Math.max(0, ((end - start) / Math.max(0.001, viewport.span)) * 100)}%`,
  }
}

function dbToLinear(db: number) {
  return 10 ** (clamp(db, -24, 36) / 20)
}

function gainToY(db: number, height: number) {
  return height - ((clamp(db, -24, 36) + 24) / 60) * height
}

function yToGain(y: number, height: number) {
  return clamp((1 - clamp(y, 0, height) / Math.max(1, height)) * 60 - 24, -24, 36)
}

function clamp(value: number, min: number, max: number) {
  return Math.min(max, Math.max(min, value))
}

function fileName(path: string) {
  return path.split(/[\\/]/).pop() ?? path
}

function joinPath(folder: string, name: string) {
  const clean = folder.trim().replace(/[\\/]+$/, '')
  if (!clean) {
    return name
  }
  return `${clean}\\${name}`
}

function formatTime(value: number) {
  const safe = Math.max(0, value)
  const minutes = Math.floor(safe / 60)
  const seconds = Math.floor(safe % 60)
  const millis = Math.floor((safe % 1) * 1000)
  return `${minutes.toString().padStart(2, '0')}:${seconds.toString().padStart(2, '0')}.${millis.toString().padStart(3, '0')}`
}

function formatBytes(bytes: number) {
  return `${(bytes / 1024 / 1024).toFixed(2)} MB`
}

function dateStamp() {
  const now = new Date()
  const pad = (value: number) => value.toString().padStart(2, '0')
  return `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`
}

function shortError(error: unknown) {
  const message = error instanceof Error ? error.message : String(error)
  return message.split('\n').filter(Boolean)[0]?.slice(0, 180) || 'Operation failed'
}

function isInterruptedPlaybackError(error: unknown) {
  const message = error instanceof Error ? error.message : String(error)
  return message.includes('play() request was interrupted') || message.includes('The play() request was interrupted')
}

function canUseTauri() {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

function nextPaint() {
  return new Promise<void>((resolve) => {
    requestAnimationFrame(() => setTimeout(resolve, 0))
  })
}

function tauriInvoke<T = unknown>(command: string, args?: Record<string, unknown>) {
  if (!canUseTauri()) {
    return Promise.reject(new Error('Run inside the Tauri app for file and FFmpeg commands.'))
  }
  return invoke<T>(command, args)
}

async function notify(title: string, body: string) {
  if (!canUseTauri()) {
    return
  }
  let granted = await isPermissionGranted()
  if (!granted) {
    granted = (await requestPermission()) === 'granted'
  }
  if (granted) {
    sendNotification({ title, body })
  }
}

export default App
