export type FrameRequest = {
  clipEpoch: number
  requestId: number
  secondsAt: number
}

export type TimelineFrameSegment = {
  start: number
  end: number
  sourceStart: number
  sourceEnd: number
  // Source seconds played per timeline second. Missing means 1.
  speed?: number
}

export type SourceRange = {
  start: number
  end: number
}

export type SpeedRange = SourceRange & {
  speed: number
  muteAudio: boolean
}

export const MIN_SPEED = 0.05
export const MAX_SPEED = 1000

function segmentSpeed(segment: TimelineFrameSegment) {
  return segment.speed && Number.isFinite(segment.speed) && segment.speed > 0 ? segment.speed : 1
}

export type ViewerDrawSource = 'video' | 'still' | 'hold' | 'clear'

export type ViewerDrawState = {
  isPlaying: boolean
  isCScrubbing: boolean
  exactFrameReady: boolean
  exactFramePending: boolean
  suppressProxyCache: boolean
  videoDrawable: boolean
  videoCurrent: boolean
  stillDrawable: boolean
  hasPaintedContent: boolean
}

export function frameDuration(frameRate: number) {
  return 1 / Math.max(1, Number.isFinite(frameRate) ? frameRate : 1)
}

export function effectiveVideoFrameRate(
  clipFrameRate: number | null | undefined,
  fallbackFrameRate: number,
) {
  if (typeof clipFrameRate === 'number' && Number.isFinite(clipFrameRate) && clipFrameRate > 0) {
    return clipFrameRate
  }
  return Math.max(1, Number.isFinite(fallbackFrameRate) ? fallbackFrameRate : 30)
}

export function isFrameAtTime(actualSeconds: number, requestedSeconds: number, frameRate: number) {
  return Number.isFinite(actualSeconds)
    && Number.isFinite(requestedSeconds)
    && Math.abs(actualSeconds - requestedSeconds) <= Math.max(frameDuration(frameRate), 0.01)
}

export function isCurrentFrameRequest(
  request: FrameRequest,
  currentClipEpoch: number,
  currentRequestId: number,
  currentSeconds: number,
  frameRate: number,
) {
  return request.clipEpoch === currentClipEpoch
    && request.requestId === currentRequestId
    && isFrameAtTime(request.secondsAt, currentSeconds, frameRate)
}

export function cachedPreviewIndex(secondsAt: number, fps: number, frameCount: number) {
  if (!Number.isFinite(secondsAt) || secondsAt < 0 || !Number.isFinite(fps) || fps <= 0 || frameCount <= 0) {
    return null
  }
  const index = Math.round(secondsAt * fps)
  return index >= 0 && index < frameCount ? index : null
}

export function videoFrameSeekTime(sourceSeconds: number, frameRate: number, maxDuration?: number) {
  if (!Number.isFinite(sourceSeconds) || sourceSeconds <= 0) {
    return 0
  }
  // Nudge slightly inside the target frame boundary to avoid microsecond truncation landing one frame early.
  const nudge = Math.min(0.00005, frameDuration(frameRate) * 0.05)
  const target = sourceSeconds + nudge
  if (maxDuration !== undefined && Number.isFinite(maxDuration) && maxDuration > 0) {
    return Math.min(maxDuration, target)
  }
  return target
}

export function isVideoSettledForFrame(
  videoCurrentTime: number,
  expectedVideoTime: number,
  frameRate: number,
  strictExact: boolean,
) {
  if (!Number.isFinite(videoCurrentTime) || !Number.isFinite(expectedVideoTime)) {
    return false
  }
  if (strictExact) {
    const strictTolerance = Math.min(0.002, frameDuration(frameRate) * 0.25)
    return Math.abs(videoCurrentTime - expectedVideoTime) <= strictTolerance
  }
  return isFrameAtTime(videoCurrentTime, expectedVideoTime, frameRate)
}

export function resolvePreviewStillPath(options: {
  isPlaying: boolean
  exactFrame: string | null
  suppressProxyCache: boolean
  currentTime: number
  preview: { fps: number; frames: string[] } | null
}) {
  if (options.isPlaying && !options.exactFrame) {
    return null
  }
  // Never fall back to low-res timeline filmstrip thumbnails in the viewer.
  return options.exactFrame
}

export function sampleSegmentFrames(frames: string[], desired: number) {
  if (frames.length === 0 || desired <= 0) {
    return []
  }
  if (frames.length >= desired) {
    const step = Math.max(1, Math.floor(frames.length / desired))
    return frames.filter((_, index) => index % step === 0).slice(0, desired)
  }
  // Repeat tiles evenly when zoomed in so the filmstrip stays full without gaps.
  return Array.from({ length: desired }, (_, index) => {
    const frameIndex = desired === 1
      ? 0
      : Math.min(frames.length - 1, Math.floor((index / desired) * frames.length))
    return frames[frameIndex]
  })
}

export function selectViewerDrawSource(state: ViewerDrawState): ViewerDrawSource {
  if (state.isPlaying) {
    return state.videoDrawable ? 'video' : 'hold'
  }
  if (state.isCScrubbing) {
    if (state.suppressProxyCache) {
      return state.videoCurrent ? 'video' : 'hold'
    }
    return state.stillDrawable ? 'still' : 'hold'
  }
  if (state.exactFramePending) {
    if (state.hasPaintedContent) {
      return 'hold'
    }
    if (state.exactFrameReady && state.stillDrawable) {
      return 'still'
    }
    if (state.videoCurrent) {
      return 'video'
    }
    return state.videoDrawable ? 'video' : 'clear'
  }
  if (state.exactFrameReady && state.stillDrawable) {
    return 'still'
  }
  if (state.videoCurrent) {
    return 'video'
  }
  if (state.suppressProxyCache) {
    if (state.hasPaintedContent) {
      return 'hold'
    }
    return state.videoDrawable ? 'video' : 'clear'
  }
  if (state.stillDrawable) {
    return 'still'
  }
  if (state.videoDrawable && !state.hasPaintedContent) {
    return 'video'
  }
  if (!state.hasPaintedContent) {
    return 'clear'
  }
  return 'hold'
}

export function adjacentSourceFrame(
  currentSourceSeconds: number,
  direction: -1 | 1,
  frameRate: number,
  clips: TimelineFrameSegment[],
) {
  if (clips.length === 0) {
    return 0
  }
  const currentClip = clips.find((clip) => currentSourceSeconds >= clip.sourceStart && currentSourceSeconds <= clip.sourceEnd)
  const previousClip = [...clips].reverse().find((clip) => currentSourceSeconds >= clip.sourceEnd)
  const currentTimeline = currentClip
    ? currentClip.start + (currentSourceSeconds - currentClip.sourceStart) / segmentSpeed(currentClip)
    : previousClip?.end ?? clips[0].start
  const start = clips[0].start
  const end = clips[clips.length - 1].end
  const nextTimeline = Math.min(end, Math.max(start, currentTimeline + direction * frameDuration(frameRate)))
  const nextClip = clips.find((clip, index) => (
    nextTimeline >= clip.start
    && (index === clips.length - 1 ? nextTimeline <= clip.end : nextTimeline < clip.end)
  ))
  if (nextClip) {
    return Math.min(nextClip.sourceEnd, nextClip.sourceStart + (nextTimeline - nextClip.start) * segmentSpeed(nextClip))
  }
  const priorClip = [...clips].reverse().find((clip) => nextTimeline >= clip.end)
  return priorClip?.sourceEnd ?? clips[0].sourceStart
}

export function sourceToEditedTime(sourceSeconds: number, clips: TimelineFrameSegment[]) {
  if (clips.length === 0 || !Number.isFinite(sourceSeconds)) {
    return 0
  }
  let elapsed = 0
  for (let index = 0; index < clips.length; index += 1) {
    const clip = clips[index]
    const speed = segmentSpeed(clip)
    const clipLength = Math.max(0, clip.sourceEnd - clip.sourceStart) / speed
    if (sourceSeconds <= clip.sourceStart) {
      return elapsed
    }
    if (sourceSeconds < clip.sourceEnd || (index === clips.length - 1 && sourceSeconds <= clip.sourceEnd)) {
      return elapsed + (sourceSeconds - clip.sourceStart) / speed
    }
    elapsed += clipLength
  }
  return elapsed
}

export function normalizeSourceToSegments(sourceSeconds: number, clips: TimelineFrameSegment[]) {
  const safe = Number.isFinite(sourceSeconds) ? Math.max(0, sourceSeconds) : 0
  if (clips.length === 0) {
    return safe
  }
  for (let index = 0; index < clips.length; index += 1) {
    const clip = clips[index]
    if (safe < clip.sourceStart) {
      return clip.sourceStart
    }
    if (safe < clip.sourceEnd || (index === clips.length - 1 && safe <= clip.sourceEnd)) {
      return safe
    }
  }
  return clips[clips.length - 1].sourceEnd
}

export function timelineDurationForEdited(
  keptSeconds: number,
  timelineOffset: number,
  audioKeptSeconds = 0,
  audioTimelineOffset = 0,
) {
  return Math.max(1, Math.max(timelineOffset + keptSeconds, audioTimelineOffset + audioKeptSeconds) + 30)
}

// HAVE_METADATA is enough to schedule a seek. During decoding the browser
// temporarily drops below HAVE_CURRENT_DATA, even on a fully loaded clip.
export function canSeekVideo(media: { readyState: number, videoWidth: number, error: unknown } | null) {
  return Boolean(media && !media.error && media.readyState >= 1 && media.videoWidth > 0)
}

export type VideoSeekPlan =
  | { action: 'queue'; target: number }
  | { action: 'already-at-target' }
  | { action: 'seek-now'; target: number }

export function planVideoSeek(options: {
  currentVideoTime: number
  targetVideoTime: number
  isSeeking: boolean
  coalesce: boolean
}): VideoSeekPlan {
  if (options.coalesce && options.isSeeking) {
    return { action: 'queue', target: options.targetVideoTime }
  }
  if (
    Number.isFinite(options.currentVideoTime)
    && Math.abs(options.currentVideoTime - options.targetVideoTime) <= 1e-6
  ) {
    return { action: 'already-at-target' }
  }
  return { action: 'seek-now', target: options.targetVideoTime }
}

export type SeekedFollowUpPlan = {
  paintNow: boolean
  nextSeekTarget: number | null
}

export function planSeekedFollowUp(options: {
  currentVideoTime: number
  pendingSeekTarget: number | null
  activelyScrubbing: boolean
}): SeekedFollowUpPlan {
  if (options.pendingSeekTarget === null) {
    return { paintNow: true, nextSeekTarget: null }
  }
  if (
    Number.isFinite(options.currentVideoTime)
    && Math.abs(options.currentVideoTime - options.pendingSeekTarget) <= 1e-6
  ) {
    return { paintNow: true, nextSeekTarget: null }
  }
  return {
    paintNow: options.activelyScrubbing,
    nextSeekTarget: options.pendingSeekTarget,
  }
}

/** Source stretches between start and end that survive the cuts, in order. */
export function keptSourceRanges(start: number, end: number, cuts: SourceRange[]) {
  const kept: SourceRange[] = []
  let cursor = start
  for (const cut of [...cuts].sort((a, b) => a.start - b.start)) {
    const cutStart = Math.min(end, Math.max(start, cut.start))
    const cutEnd = Math.min(end, Math.max(start, cut.end))
    if (cutEnd <= cutStart) {
      continue
    }
    if (cutStart > cursor) {
      kept.push({ start: cursor, end: cutStart })
    }
    cursor = Math.max(cursor, cutEnd)
  }
  if (cursor < end) {
    kept.push({ start: cursor, end })
  }
  return kept
}

/**
 * Lays kept source stretches end to end on the timeline, split wherever a speed range
 * begins or ends so every segment has one constant speed. Mirrors speed_pieces in lib.rs.
 */
export function buildTimelineSegments(
  start: number,
  end: number,
  cuts: SourceRange[],
  offset = 0,
  speedRanges: SpeedRange[] = [],
) {
  const ranges = [...speedRanges]
    .filter((range) => range.end > range.start && Number.isFinite(range.speed) && range.speed > 0)
    .sort((a, b) => a.start - b.start)
  const segments: TimelineFrameSegment[] = []
  let timelineCursor = Math.max(0, offset)
  const push = (sourceStart: number, sourceEnd: number, speed: number) => {
    if (sourceEnd - sourceStart <= 0.0005) {
      return
    }
    const length = (sourceEnd - sourceStart) / speed
    segments.push(speed === 1
      ? { start: timelineCursor, end: timelineCursor + length, sourceStart, sourceEnd }
      : { start: timelineCursor, end: timelineCursor + length, sourceStart, sourceEnd, speed })
    timelineCursor += length
  }
  for (const kept of keptSourceRanges(start, end, cuts)) {
    let cursor = kept.start
    for (const range of ranges) {
      const rangeStart = Math.max(range.start, kept.start, cursor)
      const rangeEnd = Math.min(range.end, kept.end)
      if (rangeEnd <= rangeStart) {
        continue
      }
      push(cursor, rangeStart, 1)
      push(rangeStart, rangeEnd, Math.min(MAX_SPEED, Math.max(MIN_SPEED, range.speed)))
      cursor = rangeEnd
    }
    push(cursor, kept.end, 1)
  }
  return segments
}

export function segmentsDuration(segments: TimelineFrameSegment[]) {
  return segments.reduce((sum, segment) => sum + Math.max(0, segment.end - segment.start), 0)
}

export function sourceToTimelineTime(sourceSeconds: number, clips: TimelineFrameSegment[]) {
  if (clips.length === 0) {
    return 0
  }
  for (const clip of clips) {
    if (sourceSeconds >= clip.sourceStart && sourceSeconds <= clip.sourceEnd) {
      return clip.start + (sourceSeconds - clip.sourceStart) / segmentSpeed(clip)
    }
  }
  const previous = [...clips].reverse().find((clip) => sourceSeconds >= clip.sourceEnd)
  if (previous) {
    return previous.end
  }
  return clips[0].start
}

export function timelineToSourceTime(timelineSeconds: number, clips: TimelineFrameSegment[]) {
  if (clips.length === 0) {
    return 0
  }
  for (const clip of clips) {
    if (timelineSeconds >= clip.start && timelineSeconds <= clip.end) {
      return Math.min(clip.sourceEnd, clip.sourceStart + (timelineSeconds - clip.start) * segmentSpeed(clip))
    }
  }
  const previous = [...clips].reverse().find((clip) => timelineSeconds >= clip.end)
  if (previous) {
    return previous.sourceEnd
  }
  return clips[0].sourceStart
}

/** Source time at which the edited (timeline) length reaches maxSeconds. */
export function sourceEndForKeptDuration(clips: TimelineFrameSegment[], maxSeconds: number) {
  if (clips.length === 0) {
    return 0
  }
  let remaining = Math.max(0, maxSeconds)
  for (const clip of clips) {
    const length = Math.max(0, clip.end - clip.start)
    if (remaining <= length) {
      return Math.min(clip.sourceEnd, clip.sourceStart + remaining * segmentSpeed(clip))
    }
    remaining -= length
  }
  return clips[clips.length - 1].sourceEnd
}

/** Speed of the segment playing at a source time, 1 outside any segment. */
export function speedAtSource(sourceSeconds: number, clips: TimelineFrameSegment[]) {
  const clip = clips.find((segment) => sourceSeconds >= segment.sourceStart && sourceSeconds < segment.sourceEnd)
  return clip ? segmentSpeed(clip) : 1
}

/** Kept source seconds inside a range, after cuts. */
export function keptSourceInRange(range: SourceRange, clips: TimelineFrameSegment[]) {
  return clips.reduce(
    (sum, clip) => sum + Math.max(0, Math.min(clip.sourceEnd, range.end) - Math.max(clip.sourceStart, range.start)),
    0,
  )
}

/**
 * Sets one speed across a source range. Overlapping parts of older ranges are replaced;
 * a speed of 1 just clears the range. Adjacent ranges with the same settings are merged.
 */
export function applySpeedRange(ranges: SpeedRange[], next: SpeedRange) {
  const result: SpeedRange[] = []
  for (const range of ranges) {
    if (range.end <= next.start || range.start >= next.end) {
      result.push({ ...range })
      continue
    }
    if (range.start < next.start) {
      result.push({ ...range, end: next.start })
    }
    if (range.end > next.end) {
      result.push({ ...range, start: next.end })
    }
  }
  if (next.end > next.start && Math.abs(next.speed - 1) > 1e-6) {
    result.push({ ...next, speed: Math.min(MAX_SPEED, Math.max(MIN_SPEED, next.speed)) })
  }
  result.sort((a, b) => a.start - b.start)
  const merged: SpeedRange[] = []
  for (const range of result) {
    const previous = merged[merged.length - 1]
    if (
      previous
      && Math.abs(previous.end - range.start) < 1e-6
      && Math.abs(previous.speed - range.speed) < 1e-6
      && previous.muteAudio === range.muteAudio
    ) {
      previous.end = range.end
    } else if (range.end - range.start > 1e-6) {
      merged.push(range)
    }
  }
  return merged
}
