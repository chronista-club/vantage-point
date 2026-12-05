/**
 * 音声入力（push-to-talk）の webview 側の線。
 *
 * - 送り: 🎙を押した / 離した → IPC `voice:start` / `voice:stop`（録音・認識は Rust の `voice/`）
 * - 受け: push `voice:text` / `voice:error` → 押した入力欄（lane + session）に届ける
 *
 * 入力欄の文字は chat の component の中の signal にしか無いので、component が mount 時に
 * 受け口を登録し、push はこの登録簿で宛先の欄に振り分ける。
 */

/** 認識結果の受け口（chat の入力欄 1 つ分）。 */
export interface VoiceSink {
  text(text: string): void
  error(message: string): void
}

const sinks = new Map<string, VoiceSink>()
const sinkKey = (lane: string, session: number) => `${lane}#${session}`

/** 入力欄の受け口を登録する。戻り値を呼ぶと外れる（component の cleanup で呼ぶ）。 */
export function registerVoiceSink(lane: string, session: number, sink: VoiceSink): () => void {
  const key = sinkKey(lane, session)
  sinks.set(key, sink)
  return () => {
    if (sinks.get(key) === sink) sinks.delete(key)
  }
}

/** push `voice:text`: 認識した文字（空 = 何も聞き取れなかった）。 */
export function deliverVoiceText(lane: string, session: number, text: string): void {
  sinks.get(sinkKey(lane, session))?.text(text)
}

/** push `voice:error`: 録音・認識の失敗理由。 */
export function deliverVoiceError(lane: string, session: number, message: string): void {
  sinks.get(sinkKey(lane, session))?.error(message)
}

/** 🎙を押した（start）/ 離した（stop）を Rust に伝える。 */
export function sendVoice(action: 'start' | 'stop', lane: string, session: number): void {
  const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } }).ipc
  ipc?.postMessage(JSON.stringify({ t: `voice:${action}`, lane, session }))
}

// ---- カーソル位置への挿入（creo mem_1ChaZV9XuQRmAjqLS2zPcD）-------------------------
// 録音は書きかけ中でも始められ、認識結果は録音を始めた時のカーソル位置に入る（範囲選択は置換）。

/** 録音開始時に控える入力欄の状態。`start <= end` で、どちらも `[0, baseDraft.length]` に収まる。 */
export interface VoiceSnapshot {
  baseDraft: string
  start: number
  end: number
}

/**
 * 録音開始時の draft と selection を控える。selection が取れない（`null` / `undefined`）
 * ときは末尾にカーソルがあったものとして扱う。
 */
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

/**
 * 認識結果（空でない）を入力欄に入れた後の draft とカーソル位置を計算する。
 *
 * - draft が録音開始時のまま: 控えた位置にそのまま差し込む（範囲選択は置換）。日本語の文中に
 *   入ることが多いので空白は挟まない
 * - 認識中に draft が変わった（「送信待ち」から文章が戻された等）: 控えた index はもう別の
 *   文字列を指しているので使わず、戻った文章を消さないよう末尾に空白区切りで足す
 */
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
