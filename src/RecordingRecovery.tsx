import { useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { FolderOpen, RotateCcw, Trash2, X } from 'lucide-react'
import { Button } from '@/components/ui/button'
import type { AppSettings, VideoInfo } from './types'

export type InterruptedRecording = {
  id: string
  startedAt: string
  folder: string
  bytes: number
  hasAudio: boolean
}

type Props = {
  takes: InterruptedRecording[]
  settings: AppSettings
  hasClip: boolean
  close: () => void
  finished: (id: string, clip?: VideoInfo) => void
}

export function RecordingRecovery({ takes, settings, hasClip, close, finished }: Props) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [working, setWorking] = useState('')
  const [confirmDiscard, setConfirmDiscard] = useState('')
  const [failure, setFailure] = useState<{ id: string, message: string }>()
  useEffect(() => {
    const element = dialog.current!
    element.showModal()
    return () => element.close()
  }, [])

  const act = async (take: InterruptedRecording, action: 'recover' | 'video' | 'discard' | 'show') => {
    if (working) return
    setWorking(take.id)
    setConfirmDiscard('')
    try {
      if (action === 'show') {
        await invoke('reveal_path', { path: take.folder })
      } else if (action === 'discard') {
        await invoke('discard_recording', { id: take.id })
        finished(take.id)
      } else {
        const clip = await invoke<VideoInfo>('recover_recording', {
          id: take.id, settings, videoOnly: action === 'video',
        })
        finished(take.id, clip)
      }
    } catch (error) {
      setFailure({ id: take.id, message: String(error).slice(0, 320) })
    } finally {
      setWorking('')
    }
  }

  return (
    <dialog ref={dialog} className="recovery-dialog" aria-labelledby="recovery-title"
      onCancel={event => {
        event.preventDefault()
        if (confirmDiscard) setConfirmDiscard('')
        else if (!working) close()
      }}
      onKeyDown={event => event.stopPropagation()} onKeyUp={event => event.stopPropagation()}>
      <header className="modal-header">
        <h2 id="recovery-title">Interrupted recordings</h2>
        <Button size="icon" variant="ghost" disabled={!!working} onClick={close} aria-label="Close recovery"><X /></Button>
      </header>
      <p>Recover the complete fragments as an MP4. The last few moments may be missing.
        {hasClip && ' Opening a recovered take will replace the clip in the editor.'}</p>
      <div className="recovery-list">
        {takes.map(take => (
          <section key={take.id}>
            <div className="recovery-details">
              <strong>{take.startedAt}</strong>
              <span>{(take.bytes / 1048576).toFixed(1)} MB · {take.hasAudio ? 'Video and audio files' : 'Video only'}</span>
            </div>
            {failure?.id === take.id && <p role="alert">{failure.message}</p>}
            {working === take.id ? <p role="status">Working…</p> : confirmDiscard === take.id ? (
              <div className="recovery-actions">
                <span>Delete this take permanently?</span>
                <Button variant="subtle" onClick={() => setConfirmDiscard('')}>Cancel</Button>
                <Button variant="danger" onClick={() => void act(take, 'discard')}>Delete take</Button>
              </div>
            ) : (
              <div className="recovery-actions">
                <Button variant="subtle" disabled={!!working} onClick={() => void act(take, 'show')}><FolderOpen />Show files</Button>
                <Button variant="ghost" disabled={!!working} onClick={() => setConfirmDiscard(take.id)}><Trash2 />Discard</Button>
                {failure?.id === take.id && take.hasAudio && (
                  <Button variant="subtle" disabled={!!working} onClick={() => void act(take, 'video')}>Recover video only</Button>
                )}
                <Button variant="primary" disabled={!!working} onClick={() => void act(take, 'recover')}><RotateCcw />Recover &amp; open</Button>
              </div>
            )}
          </section>
        ))}
      </div>
    </dialog>
  )
}
