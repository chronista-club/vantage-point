import { For, Show, createSignal } from 'solid-js'
import { CreoIcon } from '@chronista-club/creo-ui-icons-web'
import type { IconName } from '@chronista-club/creo-ui-icons-web'

export type ContextMenuItem = {
  label: string
  icon: IconName
  danger?: boolean
  confirm?: { label: string; icon: IconName }
  onSelect: () => void
}

type MenuState = { header: string; items: ContextMenuItem[]; x: number; y: number }

const [menu, setMenu] = createSignal<MenuState | null>(null)

const MENU_W = 200
const ITEM_H = 30

export function openContextMenu(
  header: string,
  items: ContextMenuItem[],
  x: number,
  y: number,
): void {
  if (items.length === 0) return
  const clampedX = Math.min(x, window.innerWidth - MENU_W - 4)
  const clampedY = Math.min(y, window.innerHeight - ITEM_H * (items.length + 1) - 4)
  setMenu({ header, items, x: Math.max(4, clampedX), y: Math.max(4, clampedY) })
}

export function ContextMenu() {
  const close = () => setMenu(null)

  return (
    <Show when={menu()}>
      {(m) => {
        const [confirming, setConfirming] = createSignal<number | null>(null)

        const onItem = (item: ContextMenuItem, idx: number) => {
          if (item.confirm && confirming() !== idx) {
            setConfirming(idx)
            return
          }
          item.onSelect()
          close()
        }

        return (
          <>
            <div
              class="vp-ctx-backdrop"
              onClick={close}
              onContextMenu={(e) => {
                e.preventDefault()
                close()
              }}
            />
            <div class="vp-ctx-menu" style={{ left: `${m().x}px`, top: `${m().y}px` }}>
              <div class="vp-ctx-header">{m().header}</div>
              <For each={m().items}>
                {(item, idx) => {
                  const isConfirming = () => confirming() === idx()
                  const label = () =>
                    isConfirming() && item.confirm ? item.confirm.label : item.label
                  const icon = () =>
                    isConfirming() && item.confirm ? item.confirm.icon : item.icon
                  return (
                    <div
                      class={["vp-ctx-item", { danger: !!item.danger, confirming: isConfirming() }]}

                      onClick={() => onItem(item, idx())}
                    >
                      <CreoIcon name={icon()} size={13} />
                      <span>{label()}</span>
                    </div>
                  )
                }}
              </For>
            </div>
          </>
        )
      }}
    </Show>
  )
}
