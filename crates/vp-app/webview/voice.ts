export interface VoiceSink {
  text(text: string): void
  error(message: string): void
}

const sinks = new Map<string, VoiceSink>()
const sinkKey = (lane: string, session: number) => `${lane}#${session}`

export function registerVoiceSink(lane: string, session: number, sink: VoiceSink): () => void {
  const key = sinkKey(lane, session)
  sinks.set(key, sink)
  return () => {
    if (sinks.get(key) === sink) sinks.delete(key)
  }
}

export function deliverVoiceText(lane: string, session: number, text: string): void {
  sinks.get(sinkKey(lane, session))?.text(text)
}

export function deliverVoiceError(lane: string, session: number, message: string): void {
  sinks.get(sinkKey(lane, session))?.error(message)
}

export function sendVoice(action: 'start' | 'stop', lane: string, session: number): void {
  const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } }).ipc
  ipc?.postMessage(JSON.stringify({ t: `voice:${action}`, lane, session }))
}

export interface VoiceSnapshot {
  baseDraft: string
  start: number
  end: number
}

export function voiceSnapshot(
  baseDraft: string,
  selectionStart: number | null | undefined,
  selectionEnd: number | null | undefined,
): VoiceSnapshot {
  const len = baseDraft.length
  if (selectionStart == null) return { baseDraft, start: len, end: len }
  const clamp = (n: number) => Math.min(Math.max(n, 0), len)
  const a = clamp(selectionStart)
  const b = clamp(selectionEnd ?? selectionStart)
  return { baseDraft, start: Math.min(a, b), end: Math.max(a, b) }
}

/** 認識中に draft が変わった場合は控えた index が無効なので、末尾に空白区切りで足す。 */
export function applyVoiceInsertion(
  snapshot: VoiceSnapshot,
  current: string,
  recognized: string,
): { draft: string; caret: number } {
  if (current === snapshot.baseDraft) {
    const { baseDraft, start, end } = snapshot
    return {
      draft: baseDraft.slice(0, start) + recognized + baseDraft.slice(end),
      caret: start + recognized.length,
    }
  }
  const draft = current === '' ? recognized : `${current} ${recognized}`
  return { draft, caret: draft.length }
}
