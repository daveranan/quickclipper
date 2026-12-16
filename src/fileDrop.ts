export const SUPPORTED_VIDEO_EXTENSIONS = [
  'mp4',
  'mov',
  'mkv',
  'webm',
  'avi',
  'wmv',
  'm4v',
  'gif',
  'flv',
  'ts',
  'm2ts',
  'mts',
  'mpg',
  'mpeg',
  'ogv',
  '3gp',
  'mxf',
] as const

const SUPPORTED_VIDEO_EXTENSION_SET = new Set<string>(SUPPORTED_VIDEO_EXTENSIONS)

export type FileDropOverlayState =
  | null
  | { kind: 'valid'; fileName: string; totalCount: number }
  | { kind: 'unsupported'; fileName: string }

export type FileDropPayload =
  | { type: 'enter'; paths: readonly string[] }
  | { type: 'over' }
  | { type: 'drop'; paths: readonly string[] }
  | { type: 'leave' }

export type FileDropTransition = {
  overlay: FileDropOverlayState
  droppedPath: string | null
  unsupportedFileName: string | null
}

export function fileBaseName(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, '')
  return trimmed.split(/[\\/]/).pop() ?? trimmed
}

export function isSupportedVideoPath(path: string): boolean {
  const name = fileBaseName(path)
  const dotIndex = name.lastIndexOf('.')
  if (dotIndex <= 0 || dotIndex === name.length - 1) {
    return false
  }
  const extension = name.slice(dotIndex + 1).toLowerCase()
  return SUPPORTED_VIDEO_EXTENSION_SET.has(extension)
}

export function pickDroppedVideoPath(paths: readonly string[]): string | null {
  for (const path of paths) {
    if (isSupportedVideoPath(path)) {
      return path
    }
  }
  return null
}

export function reduceFileDropEvent(
  current: FileDropOverlayState,
  payload: FileDropPayload,
): FileDropTransition {
  if (payload.type === 'enter') {
    if (payload.paths.length === 0) {
      return { overlay: current, droppedPath: null, unsupportedFileName: null }
    }
    const videoPath = pickDroppedVideoPath(payload.paths)
    if (videoPath) {
      return {
        overlay: {
          kind: 'valid',
          fileName: fileBaseName(videoPath),
          totalCount: payload.paths.length,
        },
        droppedPath: null,
        unsupportedFileName: null,
      }
    }
    return {
      overlay: {
        kind: 'unsupported',
        fileName: fileBaseName(payload.paths[0]),
      },
      droppedPath: null,
      unsupportedFileName: null,
    }
  }

  if (payload.type === 'over') {
    return { overlay: current, droppedPath: null, unsupportedFileName: null }
  }

  if (payload.type === 'leave') {
    return { overlay: null, droppedPath: null, unsupportedFileName: null }
  }

  if (payload.paths.length === 0) {
    return { overlay: null, droppedPath: null, unsupportedFileName: null }
  }
  const videoPath = pickDroppedVideoPath(payload.paths)
  if (videoPath) {
    return { overlay: null, droppedPath: videoPath, unsupportedFileName: null }
  }
  return {
    overlay: null,
    droppedPath: null,
    unsupportedFileName: fileBaseName(payload.paths[0]),
  }
}
