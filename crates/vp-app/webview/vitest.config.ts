import { defineConfig } from 'vitest/config'
import { resolve } from 'path'
import solid from '@solidjs/vite-plugin'

// vitest は happy-dom で node_modules を externalize し resolve.conditions が届かないため、
// solid-js と creo-ui 系を inline にしないと solid-js の server build が選ばれて落ちる。
const solidConditions = ['development', 'browser']

export default defineConfig({
  plugins: [solid()],
  test: {
    environment: 'happy-dom',
    include: ['**/*.test.ts', '**/*.test.tsx'],
    exclude: ['node_modules', 'dist'],
    server: {
      deps: {
        inline: [/solid-js/, /@solidjs\/(web|signals)/, /@chronista-club\/creo-ui/],
      },
    },
  },
  resolve: {
    conditions: solidConditions,
    // 共有 package（@chronista-club/agent-chat）は file: 依存でファイル単位の symlink。
    // 実体の場所でなく node_modules に置かれた場所から solid-js を解決する。
    preserveSymlinks: true,
    // solid-js の多重解決を防ぐ (HistoryStrip.test.ts の "multiple instances" warning 対策)
    alias: [
      { find: /^solid-js$/, replacement: resolve('./node_modules/solid-js/dist/solid.dev.js') },
      { find: /^@solidjs\/web$/, replacement: resolve('./node_modules/@solidjs/web/dist/web.dev.js') },
    ],
  },
  ssr: {
    resolve: {
      conditions: solidConditions,
    },
  },
})
