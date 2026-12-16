import assert from 'node:assert/strict'
import test from 'node:test'
import {
  fileBaseName,
  isSupportedVideoPath,
  pickDroppedVideoPath,
  reduceFileDropEvent,
} from '../src/fileDrop.ts'

test('isSupportedVideoPath matches video extensions across platforms and casing', () => {
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\Videos\\clip.mp4'), true)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\Videos\\GAMEPLAY.MOV'), true)
  assert.equal(isSupportedVideoPath('/Users/david/Movies/capture.Mkv'), true)
  assert.equal(isSupportedVideoPath('D:\\clips\\funny.gif'), true)
  assert.equal(isSupportedVideoPath('D:\\clips\\recording.webm'), true)
  assert.equal(isSupportedVideoPath('D:\\clips\\stream.ts'), true)

  assert.equal(isSupportedVideoPath('C:\\Users\\David\\notes.txt'), false)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\frame.png'), false)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\song.mp3'), false)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\my.videos\\noext'), false)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\.mp4'), false)
  assert.equal(isSupportedVideoPath('C:\\Users\\David\\clip.'), false)
})

test('fileBaseName strips trailing separators and works on Windows and POSIX paths', () => {
  assert.equal(fileBaseName('C:\\Videos\\demo.mp4'), 'demo.mp4')
  assert.equal(fileBaseName('/tmp/clips/demo.mov'), 'demo.mov')
  assert.equal(fileBaseName('C:\\Videos\\folder\\'), 'folder')
})

test('pickDroppedVideoPath selects the first supported video from a mixed drop', () => {
  assert.equal(
    pickDroppedVideoPath([
      'C:\\Temp\\readme.txt',
      'C:\\Temp\\thumb.png',
      'C:\\Temp\\clip-a.MP4',
      'C:\\Temp\\clip-b.mov',
    ]),
    'C:\\Temp\\clip-a.MP4',
  )
  assert.equal(pickDroppedVideoPath(['C:\\Temp\\readme.txt', 'C:\\Temp\\photo.jpg']), null)
  assert.equal(pickDroppedVideoPath([]), null)
})

test('reduceFileDropEvent transitions through enter, over, leave, and drop for valid videos', () => {
  const entered = reduceFileDropEvent(null, {
    type: 'enter',
    paths: ['C:\\Temp\\notes.txt', 'C:\\Temp\\highlight.mp4'],
  })
  assert.deepEqual(entered, {
    overlay: { kind: 'valid', fileName: 'highlight.mp4', totalCount: 2 },
    droppedPath: null,
    unsupportedFileName: null,
  })

  const hovered = reduceFileDropEvent(entered.overlay, { type: 'over' })
  assert.deepEqual(hovered.overlay, entered.overlay)
  assert.equal(hovered.droppedPath, null)

  const left = reduceFileDropEvent(hovered.overlay, { type: 'leave' })
  assert.deepEqual(left, {
    overlay: null,
    droppedPath: null,
    unsupportedFileName: null,
  })

  const dropped = reduceFileDropEvent(entered.overlay, {
    type: 'drop',
    paths: ['C:\\Temp\\notes.txt', 'C:\\Temp\\highlight.mp4'],
  })
  assert.deepEqual(dropped, {
    overlay: null,
    droppedPath: 'C:\\Temp\\highlight.mp4',
    unsupportedFileName: null,
  })
})

test('reduceFileDropEvent surfaces unsupported file drops and ignores empty drags', () => {
  const emptyEnter = reduceFileDropEvent(null, { type: 'enter', paths: [] })
  assert.deepEqual(emptyEnter, {
    overlay: null,
    droppedPath: null,
    unsupportedFileName: null,
  })

  const badEnter = reduceFileDropEvent(null, {
    type: 'enter',
    paths: ['C:\\Temp\\screenshot.png'],
  })
  assert.deepEqual(badEnter, {
    overlay: { kind: 'unsupported', fileName: 'screenshot.png' },
    droppedPath: null,
    unsupportedFileName: null,
  })

  const badDrop = reduceFileDropEvent(badEnter.overlay, {
    type: 'drop',
    paths: ['C:\\Temp\\screenshot.png'],
  })
  assert.deepEqual(badDrop, {
    overlay: null,
    droppedPath: null,
    unsupportedFileName: 'screenshot.png',
  })

  const emptyDrop = reduceFileDropEvent(badEnter.overlay, { type: 'drop', paths: [] })
  assert.deepEqual(emptyDrop, {
    overlay: null,
    droppedPath: null,
    unsupportedFileName: null,
  })
})
