import assert from 'node:assert/strict'
import test from 'node:test'

import {
  adjacentSourceFrame,
  applySpeedRange,
  buildTimelineSegments,
  keptSourceInRange,
  segmentsDuration,
  sourceEndForKeptDuration,
  sourceToEditedTime,
  sourceToTimelineTime,
  speedAtSource,
  timelineToSourceTime,
} from '../src/viewerMedia.ts'

const close = (actual: number, expected: number) => assert.ok(Math.abs(actual - expected) < 1e-9, `${actual} != ${expected}`)

test('a 4x range shrinks its stretch on the timeline', () => {
  const segments = buildTimelineSegments(0, 10, [], 0, [{ start: 2, end: 6, speed: 4, muteAudio: true }])
  assert.deepEqual(segments.map((s) => [s.start, s.end, s.sourceStart, s.sourceEnd, s.speed ?? 1]), [
    [0, 2, 0, 2, 1],
    [2, 3, 2, 6, 4],
    [3, 7, 6, 10, 1],
  ])
  close(segmentsDuration(segments), 7)
  close(speedAtSource(4, segments), 4)
  close(speedAtSource(8, segments), 1)
})

test('source and timeline times round trip through sped and slowed segments', () => {
  const segments = buildTimelineSegments(1, 12, [{ start: 4, end: 5 }], 3, [
    { start: 2, end: 6, speed: 8, muteAudio: true },
    { start: 9, end: 10, speed: 0.25, muteAudio: false },
  ])
  for (const source of [1, 1.5, 2, 3, 3.9, 5.01, 5.5, 6, 8, 9.2, 9.9, 11, 12]) {
    close(timelineToSourceTime(sourceToTimelineTime(source, segments), segments), source)
  }
  // 1s normal + 2s and 1s kept at 8x + 3s normal + 1s at 0.25x + 2s normal
  close(sourceToEditedTime(12, segments), 1 + 0.25 + 0.125 + 3 + 4 + 2)
  close(sourceEndForKeptDuration(segments, 1.125), 3)
  close(keptSourceInRange({ start: 2, end: 6 }, segments), 3)
})

test('frame stepping moves one output frame, covering speed source frames', () => {
  const segments = buildTimelineSegments(0, 10, [], 0, [{ start: 0, end: 10, speed: 10, muteAudio: true }])
  close(adjacentSourceFrame(1, 1, 10, segments), 2)
  close(adjacentSourceFrame(1, -1, 10, segments), 0)
})

test('applying a speed replaces overlap and 1x clears it', () => {
  let ranges = applySpeedRange([], { start: 0, end: 10, speed: 4, muteAudio: true })
  ranges = applySpeedRange(ranges, { start: 3, end: 5, speed: 2, muteAudio: false })
  assert.deepEqual(ranges.map((r) => [r.start, r.end, r.speed]), [[0, 3, 4], [3, 5, 2], [5, 10, 4]])
  ranges = applySpeedRange(ranges, { start: 3, end: 5, speed: 4, muteAudio: true })
  assert.deepEqual(ranges.map((r) => [r.start, r.end, r.speed]), [[0, 10, 4]])
  ranges = applySpeedRange(ranges, { start: 2, end: 8, speed: 1, muteAudio: true })
  assert.deepEqual(ranges.map((r) => [r.start, r.end, r.speed]), [[0, 2, 4], [8, 10, 4]])
})
