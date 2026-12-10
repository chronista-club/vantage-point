export type DirectiveSemantic =
  | 'focus-preserving'
  | 'focus-transferring'
  | 'panel-local'
  | 'layout'
  | 'system'

export interface DirectiveEntry {
  description: string
  semantic: DirectiveSemantic
}

export const DIRECTIVE_TABLE: Record<string, DirectiveEntry> = {
  f: {
    description: 'Code pane（コードブラウザ）の toggle + 検索 focus',
    semantic: 'focus-transferring',
  },
  r: {
    description:
      'active lane を restart（lane:restart）。lane を選んでいない時は何もしない',
    semantic: 'focus-preserving',
  },
  n: {
    description: 'active repo の AddSub form を keyboard で open',
    semantic: 'focus-transferring',
  },
  s: {
    description: 'Lane / repo switcher picker overlay (fuzzy + list)',
    semantic: 'focus-transferring',
  },
  d: {
    description:
      '設定で選んだ枠（Chat / Console、既定 shell · Console）を active lane に追加。非 Mac は Ctrl+Shift+D（素の Ctrl+D は shell の EOF に残す）。割り当てなし / lane 未選択なら何もしない',
    semantic: 'focus-preserving',
  },
  l: {
    description:
      'lane number switcher mode: ⌘ hold l で mode 突入、 5 秒以内に 1-9 で expanded repo 内 lane を上から N 番目で lane:select',
    semantic: 'focus-transferring',
  },
  // `a` は使わない: directive は capture phase で preventDefault するので ⌘A（全選択）を奪う。
  b: {
    description:
      'ACTIONS capture mode: ⌘ hold b で mode 突入、5 秒以内に 1-5 で区画を選ぶと空の Action が 1 行足って focus',
    semantic: 'focus-transferring',
  },
  '[': {
    description: '左 edge の peek を開く ⇄ 畳む（slim = rail 列だけ）',
    semantic: 'layout',
  },
  ']': {
    description: '右を edge rail ⇄ R sidebar (debug log) に変身',
    semantic: 'layout',
  },
}
