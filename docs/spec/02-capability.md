# VP-SPEC-002: Capability / MIDI 仕様

> **Status**: Active
> **Created**: 2025-12-16
> **Updated**: 2026-12-08

## Capability と runtime

repo runtime と daemon が保持する機能、agent 間の wire、MIDI Gear 連携の責務を定義する。

| 要素 | 責務 | 実装 |
|---|---|---|
| Capability | 識別情報、状態、初期化・終了、イベント処理の trait | [core.rs](../../crates/vantage-point/src/capability/core.rs) |
| EventBus | イベント種別の pattern による購読と非同期配信 | [eventbus.rs](../../crates/vantage-point/src/capability/eventbus.rs) |
| ActorRegistry | task / service の登録・状態・停止と scope 管理 | [actor_registry.rs](../../crates/vantage-point/src/capability/actor_registry.rs) |
| TopicRouter | repo 内の表示・状態イベントの broadcast | [repo/topic_router.rs](../../crates/vantage-point/src/repo/topic_router.rs) |

trait や registry の存在を、動的 plugin の実装済み保証とはしない。
永続メッセージの store と、画面へ状態を配信する router は別の責務を持つ。

## wiremsg（wire accumulation）

中央 store は [capability/wiremsg_store.rs](../../crates/vantage-point/src/capability/wiremsg_store.rs)。
daemon の操作口は [daemon/wire_ops.rs](../../crates/vantage-point/src/daemon/wire_ops.rs)、
repo 側の接続は [repo/daemon_wire.rs](../../crates/vantage-point/src/repo/daemon_wire.rs)、
CLI は [commands/wire.rs](../../crates/vantage-point/src/commands/wire.rs) が担う。

- `wire_send` で message を蓄積し、`wire_recv` は agent ごとの cursor を進めて未読を取得する。
- `reply_to` は元 message の thread への返信。`wire_thread` は ancestor chain を取得する。
- `wire_ack` は実際に処理した message の記録で、read cursor とは独立する。
- command の配送は [repo/delivery_actor.rs](../../crates/vantage-point/src/repo/delivery_actor.rs) が担う。
  TUI の PTY nudge と GUI chat の経路を使い、engine の能力や稼働状態に応じて配送する。
- アクションを求める kind の正規化と、root GUI session の送信時に未読を合流する経路は
  [design 93](../design/93-wire-native-delivery.md) を参照。hook の通知だけには依存しない。
- MCP の `wire_send` / `wire_recv` / `wire_inbox` / `wire_thread` / `wire_ack` と、
  CLI の `vp wire send|recv|inbox|thread|ack|watch` を提供する。
- address と alias の規則は [wire-address-v3 spec](wire-address-v3.md)、運用は
  [messaging](../guide/messaging.md) を正本とする。

## MIDI / device 連携

使用権・物理ポート所有は lnx-server が正本。VP の machine scope の devices registry は
lnx の snapshot から機材を表示し、貸与された仮想ポートだけを開く。
CLI の操作面は `vp midi devices|use|nanokontrol|scripts`。

- 実装: [devices.rs](../../crates/vantage-point/src/devices.rs) / [machine_capabilities.rs](../../crates/vantage-point/src/daemon/machine_capabilities.rs)
- 設計: [design 92](../design/92-midi-luau-surface.md)

### REQ-CAP-022: MIDI Luau スクリプティング層（`vp-midi-script`）& LNX 一本道

**実装**: `crates/vp-midi-script/` + `crates/vantage-point/src/devices.rs` + `crates/vantage-point/src/nanokontrol_sysex.rs` + `crates/vantage-point/src/commands/midi.rs` + `crates/vp-app/webview/`
**設計**: [design/92-midi-luau-surface.md](../design/92-midi-luau-surface.md) / **ガイド**: [guide/midi-luau-scripts.md](../guide/midi-luau-scripts.md)

- [x] **LNX 100% 一本道**: すべての MIDI 入出力・LED 投影・KORG nanoKONTROL2 SysEx 送受信は daemon が `lnx-server` から lease した専用仮想ポート（`Lnx/vp/...`）のみを経由し、物理 CoreMIDI ポートへの直接接続・フォールバックを行わない
- [x] **サンドボックス化 Luau ランタイム（`vp-midi-script`）**: `mlua`（Luau）を専用クレートに隔離し、`midi` feature 配下の optional 依存として `--no-default-features` ビルドを壊さない。メモリ上限・命令割り込み上限・読み取り専用 `state` で無限ループや暴走から daemon を守る
- [x] **ビルドレス拡張と無停止ホットリロード**: `~/.config/vp/midi/<gear_id>.luau` を配置・編集するだけで、daemon / `vp-app` の再ビルド・再起動なしに Devices UI のトグル解放・入力リスナー確保・LED 投影が自動追随する。ロード失敗時は直前の正常 VM を保持する。`on_midi` / `render_leds` の実行時エラーでは当該出力を破棄し、エラーを記録して UI / CLI に表示する（以前の VM への復元は行わない）
- [x] **`nanokontrol2.luau` ビルトイン**: KORG nanoKONTROL2 の S1〜S8（ピン選択・選択中 Lane 点灯）、TRACK ◀/▶（CURRENTs 前後移動）、フェーダー 1〜8（gallery pane share）、ノブ 1〜8（Editor を開いている間は現在のバンクの数値フィールド、それ以外は pane share）をビルトイン Luau スクリプトで提供し、`vp midi scripts eject` / `check` でユーザーや AI Agent が安全にカスタマイズできる
- [x] **KORG Kontrol Editor 不要の `led-mode` CLI**: `vp midi nanokontrol status` / `led-mode external|internal` で LNX lease 仮想ポート経由のバックアップ・1 バイト書き換え・ACK 確認・readback 検証・即時 LED 再投影を行える


## References

- [コアコンセプト](01-core-concept.md)
- [MIDI Luau scripts](../guide/midi-luau-scripts.md)
- [capability 実装](../../crates/vantage-point/src/capability/)
