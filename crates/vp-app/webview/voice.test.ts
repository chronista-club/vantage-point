// 音声入力（push-to-talk）: chat 入力欄の🎙。creo mem_1CfTjYYiCsiCUgazoGGugP（[音声入力 1]）。
// 裁定: 録音中・認識中は入力欄を編集できない / 認識結果は入力欄に入れるだけ（送信はユーザーが Enter）。
// 書きかけ中でも録音でき、結果はカーソル位置に入る（範囲選択は置換）— creo mem_1ChaZV9XuQRmAjqLS2zPcD
// （初版の「入力欄が空のときだけ」を解除）。
import { describe, expect, it } from 'vitest'
import { applyVoiceInsertion, voiceSnapshot } from './voice'
import { build } from 'esbuild'
import { solidTestPlugin as solidPlugin, callDom, flushDom, evalDom, clickDom, dispatchDom } from './test-utils/solid'
import { Window, type HTMLButtonElement, type HTMLElement, type HTMLTextAreaElement } from 'happy-dom'

type Harness = {
  sent: Array<Record<string, any>>
  voiceText: (lane: string, session: number, text: string) => void
  voiceError: (lane: string, session: number, message: string) => void
  unmount: () => void
  emit: (event: unknown, session: number) => void
}

async function mountChat() {
  const result = await build({ stdin: { contents: `
    import {installChatView} from './chatview'
    import {deliverVoiceText, deliverVoiceError} from './voice'
    window.sent=[]
    window.ipc={postMessage: m=>window.sent.push(JSON.parse(m))}
    window.voiceText=deliverVoiceText
    window.voiceError=deliverVoiceError
    const api=installChatView({attachRenderer:(lane,fn)=>window.emit=fn})
    api.showLane('voice-test/main')
    document.dispatchEvent(new CustomEvent('vp:conversation-sessions',{detail:{lane:'voice-test/main',focused:1,sessions:[{key:1,agent:'claude',kind:'chat',root:true,model_choices:[],permission_choices:[]}]}}))
    const mount=document.createElement('div');document.body.append(mount)
    window.unmount=api.mountSession(mount,'voice-test/main',1)
  `, resolveDir: process.cwd(), loader: 'tsx' }, bundle: true, write: false, format: 'iife', conditions: ['browser'], preserveSymlinks: true, plugins: [solidPlugin()] })
  const window = new Window()
  evalDom(window, result.outputFiles[0].text)
  const h = window as unknown as Harness
  const input = window.document.querySelector<HTMLTextAreaElement>('textarea')!
  const mic = () => window.document.querySelector<HTMLButtonElement>('button.conversation-mic')!
  const press = () => dispatchDom(mic(), new window.PointerEvent('pointerdown', { bubbles: true }))
  const release = () => dispatchDom(mic(), new window.PointerEvent('pointerup', { bubbles: true }))
  const voiceSent = () => h.sent.filter(m => String(m.t).startsWith('voice:'))
  return { window, h, input, mic, press, release, voiceSent }
}

it('press → voice:start, release → voice:stop, and the recognized text lands in the composer without sending', async () => {
  const { window, h, input, mic, press, release, voiceSent } = await mountChat()
  try {
    expect(mic()).not.toBeNull()
    expect(mic().disabled).toBe(false)

    press()
    expect(voiceSent()).toEqual([{ t: 'voice:start', lane: 'voice-test/main', session: 1 }])
    expect(input.disabled).toBe(true) // 録音中は編集できない

    release()
    expect(voiceSent().at(-1)).toEqual({ t: 'voice:stop', lane: 'voice-test/main', session: 1 })
    expect(input.disabled).toBe(true) // 認識中も編集できない
    expect(mic().disabled).toBe(true) // 認識が返るまで次を録らない

    // 別の session 宛ての結果は、この入力欄に入らない
    callDom(h, () => h.voiceText('voice-test/main', 2, '別の欄'))
    expect(input.value).toBe('')

    callDom(h, () => h.voiceText('voice-test/main', 1, 'board に今の差分を貼って'))
    expect(input.value).toBe('board に今の差分を貼って')
    expect(input.disabled).toBe(false)
    // 入れるだけ — 送信はしない
    expect(h.sent.some(m => m.t === 'conversation:submit')).toBe(false)
  } finally {
    await window.happyDOM.close()
  }
}, 20000) // esbuild bundle 込み（codex-queue.test.ts と同じ）

it('text that came back into the composer while transcribing is kept — the result is appended, not overwritten', async () => {
  // 録音中・認識中は draft が空なので「送信を戻す」等のボタンが押せる。戻した文章を
  // 認識結果で上書きして消さない（moody-blues #1、2026-09-30）。
  const { window, h, input, press, release } = await mountChat()
  try {
    // Claude の turn 中に「次に実行する」で溜め、認識中に「送信待ち」を押して入力欄に戻す
    callDom(h, () => h.emit({ kind: 'message_chunk', text: 'working' }, 1))
    input.value = '戻した文章'
    dispatchDom(input, new window.Event('input', { bubbles: true }))
    const queue = [...window.document.querySelectorAll<HTMLButtonElement>('button')].find(b => b.textContent?.includes('次に実行する'))!
    clickDom(queue)
    expect(input.value).toBe('')
    press(); release()
    clickDom(window.document.querySelector<HTMLElement>('.conversation-msg.user.pending')!)
    expect(input.value).toBe('戻した文章')
    callDom(h, () => h.voiceText('voice-test/main', 1, '続き'))
    expect(input.value).toBe('戻した文章 続き')
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

it('unmounting while recording sends voice:stop so the mic is not left open', async () => {
  const { window, h, press, voiceSent } = await mountChat()
  try {
    press()
    expect(voiceSent().at(-1)?.t).toBe('voice:start')
    // session が閉じると mountSession の戻り値（dispose）で unmount される
    callDom(h, () => h.unmount())
    expect(voiceSent().at(-1)).toEqual({ t: 'voice:stop', lane: 'voice-test/main', session: 1 })
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

// ---- カーソル位置への挿入（純関数）----
describe('voiceSnapshot / applyVoiceInsertion', () => {
  it('clamps and normalizes the selection, falling back to the end', () => {
    expect(voiceSnapshot('abc', 1, 2)).toEqual({ baseDraft: 'abc', start: 1, end: 2 })
    expect(voiceSnapshot('abc', 3, 1)).toEqual({ baseDraft: 'abc', start: 1, end: 3 })
    expect(voiceSnapshot('abc', -4, 99)).toEqual({ baseDraft: 'abc', start: 0, end: 3 })
    expect(voiceSnapshot('abc', null, null)).toEqual({ baseDraft: 'abc', start: 3, end: 3 })
    expect(voiceSnapshot('', undefined, undefined)).toEqual({ baseDraft: '', start: 0, end: 0 })
  })
  it('inserts at the caret without adding spaces, and replaces a selection', () => {
    const base = 'こんにちは世界'
    expect(applyVoiceInsertion(voiceSnapshot(base, 5, 5), base, '美しい')).toEqual({ draft: 'こんにちは美しい世界', caret: 8 })
    expect(applyVoiceInsertion(voiceSnapshot(base, 0, 0), base, '美しい')).toEqual({ draft: '美しいこんにちは世界', caret: 3 })
    expect(applyVoiceInsertion(voiceSnapshot(base, 7, 7), base, '美しい')).toEqual({ draft: 'こんにちは世界美しい', caret: 10 })
    expect(applyVoiceInsertion(voiceSnapshot(base, 3, 7), base, 'X')).toEqual({ draft: 'こんにX', caret: 4 })
  })
  it('appends to text that changed while recognizing instead of trusting stale indices', () => {
    expect(applyVoiceInsertion(voiceSnapshot('', 0, 0), '戻した文章', '続き')).toEqual({ draft: '戻した文章 続き', caret: 8 })
    expect(applyVoiceInsertion(voiceSnapshot('abc', 1, 1), '', '続き')).toEqual({ draft: '続き', caret: 2 })
  })
})

const typeDraft = (window: Window, input: HTMLTextAreaElement, value: string) => {
  input.value = value
  dispatchDom(input, new window.Event('input', { bubbles: true }))
}

it('the mic records while a draft is written and inserts at the caret', async () => {
  const { window, h, input, mic, press, release, voiceSent } = await mountChat()
  try {
    typeDraft(window, input, 'こんにちは世界')
    expect(mic().disabled).toBe(false)
    expect(mic().title).toContain('カーソル位置')
    input.setSelectionRange(5, 5)
    press()
    expect(voiceSent().map(m => m.t)).toEqual(['voice:start'])
    expect(input.value).toBe('こんにちは世界') // 録音中も書きかけは残る
    release()
    callDom(h, () => h.voiceText('voice-test/main', 1, '美しい'))
    await Promise.resolve()
    expect(input.value).toBe('こんにちは美しい世界')
    expect([input.selectionStart, input.selectionEnd]).toEqual([8, 8])
    expect(h.sent.some(m => m.t === 'conversation:submit')).toBe(false)
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

it('right Option inserts at the caret too (head, tail and a replaced selection)', async () => {
  const { window, h, input } = await mountChat()
  const tap = () => {
    dispatchDom(window, new window.KeyboardEvent('keydown', { code: 'AltRight', altKey: true }))
    dispatchDom(window, new window.KeyboardEvent('keyup', { code: 'AltRight' }))
  }
  const say = async (start: number, end: number, text: string) => {
    input.setSelectionRange(start, end)
    tap(); tap()
    callDom(h, () => h.voiceText('voice-test/main', 1, text))
    await Promise.resolve()
  }
  try {
    typeDraft(window, input, 'こんにちは世界')
    await say(5, 5, '美しい')
    expect(input.value).toBe('こんにちは美しい世界')
    expect([input.selectionStart, input.selectionEnd]).toEqual([8, 8])
    await say(0, 0, 'あ')
    expect(input.value).toBe('あこんにちは美しい世界')
    expect([input.selectionStart, input.selectionEnd]).toEqual([1, 1])
    await say(11, 11, '。')
    expect(input.value).toBe('あこんにちは美しい世界。')
    expect([input.selectionStart, input.selectionEnd]).toEqual([12, 12])
    await say(3, 6, 'X') // 「にちは」を置換
    expect(input.value).toBe('あこんX美しい世界。')
    expect([input.selectionStart, input.selectionEnd]).toEqual([4, 4])
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

it('empty recognition or an error keeps the draft and the caret', async () => {
  const { window, h, input, press, release } = await mountChat()
  const error = () => window.document.querySelector('.conversation-voice-error')?.textContent ?? ''
  try {
    typeDraft(window, input, '書きかけの文')
    input.setSelectionRange(2, 4)
    press(); release()
    callDom(h, () => h.voiceText('voice-test/main', 1, ''))
    await Promise.resolve()
    expect(error()).toContain('聞き取れませんでした')
    expect(input.value).toBe('書きかけの文')
    expect([input.selectionStart, input.selectionEnd]).toEqual([2, 4])

    input.setSelectionRange(3, 3)
    press(); release()
    callDom(h, () => h.voiceError('voice-test/main', 1, '認識モデルがありません'))
    await Promise.resolve()
    expect(error()).toContain('認識モデルがありません')
    expect(input.value).toBe('書きかけの文')
    expect([input.selectionStart, input.selectionEnd]).toEqual([3, 3])
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

it('the mic does not start while IME composition is in progress', async () => {
  const { window, input, press, release, voiceSent } = await mountChat()
  const error = () => window.document.querySelector('.conversation-voice-error')?.textContent ?? ''
  try {
    typeDraft(window, input, 'へんかん')
    dispatchDom(input, new window.Event('compositionstart', { bubbles: true }))
    press()
    expect(voiceSent()).toEqual([])
    expect(error()).toContain('変換を確定してから')
    expect(input.value).toBe('へんかん')
    dispatchDom(input, new window.Event('compositionend', { bubbles: true }))
    press(); release()
    expect(voiceSent().map(m => m.t)).toEqual(['voice:start', 'voice:stop'])
  } finally {
    await window.happyDOM.close()
  }
}, 20000)

it('an error is shown and the composer is released; empty recognition is reported too', async () => {
  const { window, h, input, mic, press, release } = await mountChat()
  const error = () => window.document.querySelector('.conversation-voice-error')?.textContent ?? ''
  try {
    press(); release()
    callDom(h, () => h.voiceError('voice-test/main', 1, '認識モデルがありません'))
    expect(error()).toContain('認識モデルがありません')
    expect(input.disabled).toBe(false)
    expect(mic().disabled).toBe(false)

    // 次の録音を始めたらエラー表示は消える
    press()
    expect(error()).toBe('')
    release()
    // 無音などで何も認識できなかった
    callDom(h, () => h.voiceText('voice-test/main', 1, ''))
    expect(input.value).toBe('')
    expect(error()).toContain('聞き取れませんでした')
  } finally {
    await window.happyDOM.close()
  }
}, 20000) // esbuild bundle 込み（codex-queue.test.ts と同じ）

// mem_1CgAPJPpcCwy2s1QohP3Zj: ROTO no longer owns a voice input.
it('retired ROTO events cannot start or stop keyboard voice; unload stops its owner once', async () => {
  const {window,h,voiceSent} = await mountChat()
  const ptt = (pressed:boolean) => dispatchDom(window, new window.CustomEvent('vp:roto-ptt',{detail:{pressed}}))
  try {
    ptt(true);ptt(false)
    expect(voiceSent()).toEqual([])
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight'}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
    ptt(false)
    evalDom(window, "window.dispatchEvent(new CustomEvent('vp:midi-target',{detail:false}))")
    dispatchDom(window, new window.CustomEvent('vp:midi-unavailable',{detail:{port_name:'Roto-Control'}}))
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start'])
    dispatchDom(window, new window.Event('beforeunload'))
    callDom(h, () => h.unmount())
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:stop'])
  } finally { await window.happyDOM.close() }
},20000)

it('keyboard voice stops its original session on focus change and recognition does not steal focus', async () => {
  const {window,h,input,voiceSent} = await mountChat()
  try {
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight'}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
    dispatchDom(window.document, new window.CustomEvent('vp:conversation-sessions',{detail:{lane:'voice-test/main',focused:2,sessions:[{key:1},{key:2}]}}))
    expect(voiceSent()).toEqual([{t:'voice:start',lane:'voice-test/main',session:1},{t:'voice:stop',lane:'voice-test/main',session:1}])
    const next=window.document.createElement('textarea');window.document.body.append(next);next.focus()
    callDom(h, () => h.voiceText('voice-test/main',1,'元の宛先'))
    await Promise.resolve()
    expect(input.value).toBe('元の宛先')
    expect(window.document.activeElement).toBe(next)
  } finally { await window.happyDOM.close() }
},20000)

it('unmount stops the active keyboard recording exactly once', async () => {
  const {window,h,voiceSent} = await mountChat()
  try {
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight'}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
    callDom(h, () => h.unmount())
    dispatchDom(window, new window.Event('beforeunload'))
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:stop'])
  } finally { await window.happyDOM.close() }
},20000)

// mem_1CgANNcfXDjfnXyBQtSCsZ: right Option toggles the shared voice owner.
it('right Option taps toggle start/stop and wait for recognition without sending the draft', async () => {
  const {window,h,input,voiceSent} = await mountChat()
  const tap = () => {
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight',altKey:true}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
  }
  try {
    tap(); tap(); tap()
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:stop'])
    callDom(h, () => h.voiceText('voice-test/main',1,''))
    tap();tap()
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:stop','voice:start','voice:stop'])
    callDom(h, () => h.voiceText('voice-test/main',1,'入力した声'))
    expect(input.value).toBe('入力した声')
    expect(h.sent.some(m=>m.t==='conversation:submit')).toBe(false)
  } finally { await window.happyDOM.close() }
},20000)

it('right Option records over a draft, respects console and hidden composer gates, then stops on blur', async () => {
  const {window,h,input,voiceSent} = await mountChat()
  let sent0 = 0
  const later = () => voiceSent().slice(sent0)
  const tap = () => {
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight',altKey:true}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
  }
  try {
    // 書きかけがあっても録音できる（初版の「空のときだけ」は解除）
    input.value='書きかけ';dispatchDom(input, new window.Event('input',{bubbles:true}));tap();tap()
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:stop'])
    expect(input.value).toBe('書きかけ')
    callDom(h, () => h.voiceText('voice-test/main',1,''))
    sent0 = voiceSent().length
    const term=window.document.createElement('div');term.className='term-session-host pane-focused';window.document.body.append(term)
    tap();expect(later()).toEqual([]);term.remove()
    input.parentElement!.setAttribute('hidden','');tap();expect(later()).toEqual([]);input.parentElement!.removeAttribute('hidden')
    tap();dispatchDom(window, new window.Event('blur'))
    expect(later().map(m=>m.t)).toEqual(['voice:start','voice:stop'])
  } finally { await window.happyDOM.close() }
},20000)

it('right Option ignores chords, left Option, repeats, IME and interrupted gestures', async () => {
  const {window,voiceSent} = await mountChat()
  const down = (code:string,extra:Record<string,boolean>={}) => dispatchDom(window, new window.KeyboardEvent('keydown',{code,...extra}))
  const up = (code:string,extra:Record<string,boolean>={}) => dispatchDom(window, new window.KeyboardEvent('keyup',{code,...extra}))
  try {
    down('AltLeft');up('AltLeft')
    down('AltRight');down('ArrowLeft');up('ArrowLeft');up('AltRight')
    down('KeyA');down('AltRight');up('KeyA');up('AltRight')
    down('AltRight',{shiftKey:true});up('AltRight')
    down('AltRight',{isComposing:true});up('AltRight')
    down('AltRight');up('AltRight',{isComposing:true})
    down('AltRight');dispatchDom(window, new window.Event('compositionstart'));dispatchDom(window, new window.Event('compositionend'));up('AltRight')
    down('AltRight');dispatchDom(window, new window.Event('blur'));up('AltRight')
    expect(voiceSent()).toEqual([])
    down('AltRight');down('AltRight',{repeat:true});up('AltRight');up('AltRight')
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start'])
  } finally { await window.happyDOM.close() }
},20000)

it('a recording error releases the shared owner so the next tap starts immediately', async () => {
  const {window,h,voiceSent} = await mountChat()
  const tap = () => {
    dispatchDom(window, new window.KeyboardEvent('keydown',{code:'AltRight'}))
    dispatchDom(window, new window.KeyboardEvent('keyup',{code:'AltRight'}))
  }
  try {
    tap();callDom(h, () => h.voiceError('voice-test/main',1,'マイクの許可がありません'));tap()
    expect(voiceSent().map(m=>m.t)).toEqual(['voice:start','voice:start'])
  } finally { await window.happyDOM.close() }
},20000)

it('a draft cannot be sent while recording or transcribing (toggle hotkeys leave the hands free)', async () => {
  // moody-blues #1（2026-12-01）: 書きかけのまま録音できるようになったので、録音中・認識中に
  // 「送信」を押すと音声抜きで送れてしまう。入力欄と同じく、認識が返るまで送らない。
  const { window, h, input } = await mountChat()
  const send = () => [...window.document.querySelectorAll<HTMLButtonElement>('button.conversation-send')].at(-1)!
  const tap = () => {
    dispatchDom(window, new window.KeyboardEvent('keydown', { code: 'AltRight', altKey: true }))
    dispatchDom(window, new window.KeyboardEvent('keyup', { code: 'AltRight' }))
  }
  try {
    typeDraft(window, input, '書きかけ')
    expect(send().disabled).toBe(false)
    tap() // 録音中
    expect(send().disabled).toBe(true)
    clickDom(send())
    tap() // 認識中
    expect(send().disabled).toBe(true)
    clickDom(send())
    expect(h.sent.some(m => m.t === 'conversation:submit')).toBe(false)
    callDom(h, () => h.voiceText('voice-test/main', 1, 'です'))
    await Promise.resolve()
    expect(input.value).toBe('書きかけです')
    expect(send().disabled).toBe(false)
  } finally {
    await window.happyDOM.close()
  }
}, 20000)
