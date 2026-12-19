import { useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { AppWindow, Monitor, Scan, X } from 'lucide-react'
import type { RecordingRequest } from './types'

type Source = Omit<RecordingRequest, 'settings'> & { hwnd: number, pid: number, title: string }
export type Choice = Source | 'area' | null
const tabs = [
  { label: 'Applications', Icon: AppWindow },
  { label: 'Entire Screen', Icon: Monitor },
  { label: 'Area', Icon: Scan },
]

export function RecordingPicker({ choose, fps, shortcut, x, y }: {
  x: number
  y: number
  choose: (choice: Choice) => void
  fps: number
  shortcut: string
}) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [tab, setTab] = useState(0)
  const [sources, setSources] = useState<Source[]>()
  const [pictures, setPictures] = useState<Record<string, string>>({})
  const [error, setError] = useState('')
  useEffect(() => {
    const modal = dialog.current!
    modal.showModal()
    let closed = false
    void invoke<Source[]>('recording_sources').then(list => {
      if (closed) return
      setSources(list)
      // Keep names selectable while slow windows paint their thumbnails.
      const pending = [...list].sort((a, b) => Number(!!a.hwnd) - Number(!!b.hwnd))
      const next = async () => {
        while (!closed && pending.length) {
          const source = pending.shift()!
          const picture = await invoke<string | null>('recording_preview', {
            hwnd: source.hwnd, pid: source.pid, region: source,
          }).catch(() => null)
          if (picture && !closed) {
            setPictures(old => ({ ...old, [source.hwnd || source.title]: picture }))
          }
        }
      }
      for (let i = 0; i < 3; i++) void next()
    }).catch(e => setError(String(e)))
    return () => { closed = true; modal.close() }
  }, [])
  const items = sources?.filter(s => tab === 0 ? s.hwnd : !s.hwnd)
  return (
    <dialog ref={dialog} className="record-picker" style={{ left: x + "%", top: y + "%" }} aria-label="Choose what to record"
      onCancel={() => choose(null)} onClick={e => { if (e.target === dialog.current) choose(null) }}>
      <div className="record-card">
        <header><strong>Choose what to record</strong>
          <button aria-label="Cancel" onClick={() => choose(null)}><X size={18} /></button>
        </header>
        <div className="record-tabs">
          {tabs.map(({ label, Icon }, i) => <button key={label} aria-pressed={tab === i} onClick={() => setTab(i)}>
            <Icon size={17} />{label}
          </button>)}
        </div>
        {tab === 2 ? <div className="record-area">
          <Scan size={42} />
          <p>Drag on one display. Release to start recording.</p>
          <button onClick={() => choose('area')}>Select area</button>
        </div> : <div className="record-grid" key={tab}>
          {error || (!items ? 'Looking for sources…' : !items.length ? 'No visible sources found.' : items.map(source => {
            const key = source.hwnd || source.title
            const Icon = source.hwnd ? AppWindow : Monitor
            return <button key={key} title={source.title} onClick={() => choose(source)}>
              <span>{pictures[key] ? <img src={pictures[key]} alt="" /> : <Icon size={32} />}</span>
              <strong>{source.title}</strong>
              <small>{source.width} × {source.height}</small>
            </button>
          }))}
        </div>}
        <footer><span>System audio · {fps} fps</span>
          <span>{shortcut ? shortcut.replace('Super', 'Win') + ' or tray to stop' : 'Stop from the tray'}</span>
        </footer>
      </div>
    </dialog>
  )
}
