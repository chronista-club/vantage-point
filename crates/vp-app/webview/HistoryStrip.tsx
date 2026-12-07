import { For, Show, createSignal, onCleanup, onSettled } from 'solid-js'
import { render } from '@solidjs/web'
import { CreoIcon } from '@chronista-club/creo-ui-icons-web'
import type { IconName } from '@chronista-club/creo-ui-icons-web'
import {
  deleteItem,
  getCanvasState,
  setCursor,
  subscribeCanvasState,
  type BoardItem,
} from './board-handler'

const CONTENT_TYPE_ICON: Record<string, IconName> = {
  markdown: 'ph:file-text',
  html: 'ph:browser',
  text: 'ph:list',
}

const TITLE_MAX_CHARS = 8

export function aliasOf(item: BoardItem): string {
  if (item.title && item.title.trim().length > 0) {
    return item.title.trim()
  }
  const first = item.content.trim().split('\n')[0] ?? ''
  return first.length > 0 ? first : '(empty)'
}

export function truncate(s: string, n: number): string {
  const codepoints = [...s]
  if (codepoints.length <= n) return s
  return codepoints.slice(0, n).join('') + '…'
}

function HistoryStrip() {
  const [state, setState] = createSignal(getCanvasState())

  onSettled(() => {
    const unsub = subscribeCanvasState(() => setState(getCanvasState()))
    return unsub
  })

  return (
    <div class="board-history-strip-inner">
      <For each={state().items}>
        {(item) => {
          const alias = aliasOf(item)
          const isActive = () => state().cursor === item.id
          const isUnread = () => state().unread.has(item.id)
          return (
            <div
              class={["board-history-cell", { active: isActive(), unread: isUnread() }]}

              onClick={() => setCursor(item.id)}
              title={alias}
            >
              {/* 未読 dot は inline に置く（絶対配置 + 負 offset は strip の overflow でクリップされて見えない）。 */}
              <Show when={isUnread()}>
                <span class="board-history-dot" aria-label="未読" />
              </Show>
              <CreoIcon name={CONTENT_TYPE_ICON[item.contentType] ?? 'ph:file'} size={12} />
              <span class="board-history-title">{truncate(alias, TITLE_MAX_CHARS)}</span>
              <button
                class="board-history-close"
                type="button"
                title="この item を削除"
                onClick={(e) => {
                  e.stopPropagation()
                  deleteItem(item.id)
                }}
              >
                <CreoIcon name="ph:x" size={10} />
              </button>
            </div>
          )
        }}
      </For>
    </div>
  )
}

export function mountHistoryStrip(): void {
  const target = document.getElementById('board-history-strip')
  if (!target) {
    console.warn('[history-strip] target #board-history-strip not found, skip mount')
    return
  }
  render(() => <HistoryStrip />, target)
}

export const HISTORY_STRIP_CSS = `
/* doc 19 board Canvas Stack Model: bottom history strip layout */
.board-history-strip{flex:0 0 auto;border-top:1px solid var(--color-surface-border,#1f2233);
  background:var(--color-surface-bg-subtle);padding:6px 8px;overflow:hidden;}
.board-history-strip-inner{display:flex;gap:4px;overflow-x:auto;align-items:center;}
.board-history-strip-inner::-webkit-scrollbar{height:4px;}
.board-history-strip-inner::-webkit-scrollbar-thumb{background:var(--color-surface-border,#1f2233);
  border-radius:2px;}

/* 1 cell: icon + title + close */
.board-history-cell{display:flex;align-items:center;gap:5px;
  padding:4px 6px;border:1px solid var(--color-surface-border,#1f2233);
  border-radius:4px;background:var(--color-surface-bg-raised);
  font-size:11px;cursor:pointer;flex:0 0 auto;
  max-width:140px;min-width:90px;height:24px;
  color:var(--color-text-secondary);
  transition:border-color .12s ease,background .12s ease,color .12s ease;}
.board-history-cell:hover{background:var(--color-surface-bg-emphasis);
  color:var(--color-text-primary);}
.board-history-cell.active{border-color:var(--color-brand-primary);
  background:var(--color-brand-primary-subtle);
  color:var(--color-brand-primary);}
.board-history-cell.active:hover{background:var(--color-brand-primary-subtle);}
/* 未読 dot（doc 52 §5 計器盤）: cursor に流されず届いた新着 = icon の前に灯す。click（= setCursor）で
   消える。「知らせるが奪わない」— pane focus は寄せず、視界の主権は mako に残す。
   inline 配置なのは strip の overflow に負 offset の絶対配置がクリップされるため（実機 dogfood）。 */
.board-history-dot{flex:0 0 auto;width:6px;height:6px;border-radius:50%;
  background:var(--color-brand-primary);}

.board-history-title{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;
  color:inherit;font-family:inherit;}

.board-history-close{border:none;background:transparent;padding:1px;
  display:inline-flex;align-items:center;cursor:pointer;
  color:var(--color-text-tertiary);opacity:.55;border-radius:2px;
  transition:opacity .1s ease,background .1s ease;}
.board-history-close:hover{opacity:1;background:var(--color-surface-bg-emphasis);
  color:var(--color-text-primary);}
.board-history-cell.active .board-history-close{color:var(--color-brand-primary);}

/* board pane（doc 52 §10 wave 0: #lane-board）の内部縦並び。#lane-board 自体が flex column
   （main_area.rs 側で定義）なので、board-content を flex:1 + min-height:0 で内部スクロールさせ、
   history-strip を下端に固定する（flex item の default min-height:auto だと長い content が
   縮まず strip を押し出すため、min-height:0 で縮小を許可 = 長文 item が strip を window 外へ
   追い出す旧症状の予防）。 */
#lane-board .board-content{flex:1;overflow-y:auto;min-height:0;}
#lane-board .board-history-strip{flex:0 0 auto;}
`
