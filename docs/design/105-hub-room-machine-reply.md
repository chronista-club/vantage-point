# 105. Hub Room の `@` 宛てに Machine Agent で返信する

> **Status**: Draft（実 Hub（v0.17.0）との往復は未確認。fake Hub と実 wire store の往復テストは緑）
> **Task**: `mem_1CiRN8piALwEriLZNb23fo`（裁定 `mem_1CiRN68B4vBZQ8exNaPVyi`）
> **対象**: `crates/vantage-point/src/daemon/hub_rooms.rs`、`crates/vantage-point/src/daemon/hub_client.rs`（`run_hub_federation` / `start_room_bridge`）、`crates/vantage-point/src/repo/server.rs`
> **相手側**: chronista-hub の `crates/chronista-hub-server/src/hub_protocol.kdl`（channel `rooms`）と `unison_server.rs`（`serve_rooms`）

## 何を・なぜ

Chronista Hub の Room チャットで Machine を `@` 指定しても、これまで返事は返ってこなかった。
VP daemon は Hub に `nodes.Register` しているが、Room を購読していなかったため。

> 裁定: 「@で、マシンエージェント指定したけど、これってチャットの返信は、返ってこない？今の実装どう？出来れば返ってきて欲しい」
> 裁定: 「マシン単位で」
> 裁定: 「2は、1にしよう。どうなるか、分からんけど。」（複数マシンが在籍する Room への全体宛て `agent@machine` は、在籍マシンがそれぞれ返事する）

応答するのは repo の lane ではなく、各マシンに 1 つの **Machine Agent**（World runtime、wire の正本アドレス `agent@world`）。
daemon は自機が在籍（Enroll）する Room を購読し、自機宛ての発言を wire で Machine Agent に渡し、
その返信を `rooms.SendMessage(as_machine: <node_id>)` で同じ Room に書き戻す。

## 流れ

```mermaid
sequenceDiagram
    participant H as Human（Hub の Room）
    participant Hub as chronista-hub
    participant B as daemon の bridge<br/>(hub-room@world)
    participant W as wire store
    participant M as Machine Agent<br/>(agent@world)

    B->>Hub: ListRooms / GetRoom（45 秒ごと）
    B->>Hub: SubscribeRoom（Room ごとに専用 channel）
    Hub-->>B: snapshot { lastSeq, messages }
    H->>Hub: "@mito-mac 状況は？"
    Hub-->>B: Event "message"（RoomMessage）
    B->>B: 宛先判定・cursor 確認
    B->>W: wire send（id = (node, room, seq) の固定 UUID、category command）
    W-->>M: native delivery（未 ack なら再掲示）
    M->>W: wire_send(reply_to = 依頼の id, body.message)
    W-->>B: 返信（prev.from として bridge に届く）
    B->>B: root を辿って hub_room.room_id と TTL を確認
    B->>Hub: SendMessage { room_id, body, as_machine: node_id }
    Hub-->>H: Machine の返事（senderKind = machine）
```

## Hub との契約（実物で照合したもの）

chronista-hub `f014ce8`（v0.17.0 系）の `hub_protocol.kdl` と server 実装を読んで合わせた。

| 項目 | 実物 | VP 側 |
|---|---|---|
| channel | `rooms`（`from="client"`、persistent） | `HubClient::open_channel("rooms")` |
| request の field | snake_case。`RoomsRequest` は `deny_unknown_fields` | 未知 field を送らない。初回の `SubscribeRoom` は `after_seq` 自体を送らない |
| response / Event の field | camelCase（`roomId` / `lastSeq` / `senderKind` …） | `RoomMessage` は `rename_all = "camelCase"` |
| error | in-band の `{"error": "..."}` | `ensure_ok` で Err に変える |
| `ListRooms` | `{ rooms, invites }`。人の所属と、この接続で verified な Machine の Room | `roomId` と `name` だけ読む |
| `GetRoom` | `machines: ["nd_..."]` を含む | 自機の node_id を含む Room だけ購読する |
| `SubscribeRoom` | **channel 1 本に購読 1 つ**（`serve_rooms` の `sub` は stream ごと）。応答は `event: "snapshot"` 付きの snapshot か `event: "revoked"` | Room ごとに専用 channel を開く |
| snapshot | `after_seq` 省略時は `messages: []`、`lastSeq` は Room の最新 seq。指定時は seq > after_seq を最大 200 件、残りは Event で追いつく | 初回は `lastSeq` を cursor の起点に、再接続時は snapshot の messages も処理する |
| Event | `message` / `message_deleted`（payload は RoomMessage）/ `revoked`（`{ roomId }`） | `message` だけ処理、`message_deleted` と未知は無視 |
| `SendMessage` | `{ room_id, body, target?, as_machine? }`。本文は trim 後 1〜4000 字。`as_machine` は「この接続で verified かつ Room に在籍」の Machine | 4000 字で切る（末尾 `…`）。`target` は送らない |
| Machine の verified | **接続単位**。同じ接続の `nodes.Register` 成功で付く | Register したのと同じ `ProtocolClient` で rooms を開く |
| 認証 | rooms は user principal が要る（匿名は `SubscribeRoom` 等の公開 Room 読み取りだけ） | Credentialed のときだけ bridge を起動する |

## 宛先の判定（`addressing`、純関数）

1. **ループ防止（最優先）**: `deleted == true` または `senderKind == "machine"`（大文字小文字無視）は無視する。cursor は進める。
2. **`target` があればそれだけで決める**（本文の名指しには倒さない。他マシン宛ての誤爆を防ぐ）。大文字小文字と前後の空白は無視。
   - `agent@machine` → 全マシン宛て
   - `agent@<name>` / `@<name>` / `<name>` → 自機宛て。`<name>` は handle（例 `mito-mac.local`）か、その `.` より前（`mito-mac`）
   - それ以外 → 無視
3. **`target` が無い・空**なら、本文の最初の空白区切りトークンを見る（先頭の空白は許す）。
   - `@machine` → 全マシン宛て、`@<name>` → 自機宛て
   - トークンが完全一致するときだけ。`@machinery`、`@mito-macbook`、`@mito-mac,`、文中の `@mito-mac` は対象外

handle は `resolve_handle(None)`（`nodes.Register` に渡すものと同じ）。

## cursor（過去ログへの多重返信を防ぐ）

`<state_dir>/hub-room-cursors.json`（既定 `~/.local/state/vp/`、dev profile は `vp-dev`）に `room_id → 最終処理済み seq` を持つ。
書き込みは一時ファイル → fsync → rename。読めない・壊れているファイルは空として扱う（初回扱い = 過去ログへは遡らない側）。

| 場面 | 振る舞い |
|---|---|
| 初めての Room（cursor 無し） | `after_seq` を送らない。snapshot の `lastSeq` を cursor にする。起動前の発言には返信しない |
| 再接続・daemon 再起動（cursor あり） | `after_seq: <cursor>` で購読し、snapshot の messages と後続 Event の seq > cursor だけ処理する |
| 1 件処理するたび | 宛先が自機かどうかに関わらず cursor を進めて保存する |
| `revoked` | その Room の購読を閉じ、cursor を捨てる |
| 同期で在籍していないと分かった Room | 購読を止め、cursor を捨てる。再参加は初回扱い（不在中の発言には返信しない） |

在籍同期（`ListRooms` → 各 `GetRoom`）が 1 Room でも失敗したら、その周期は何も変えない（脱退と取り違えて購読を止めないため）。

## wire への配送と返信の書き戻し

### 依頼（bridge → Machine Agent）

- `from: hub-room@world`、`to: [agent@world]`、`category: "command"`、`kind: "request"`、`source: "hub_room"`。
  `hub-room@world` は `agent@` でも engine 名でもないので、lane や session の配送先に解決されない（返信が bridge に戻るだけ）。
- `message` に Room の発言そのもの、`hub_room` に `room_id` / `room_name` / `seq` / `msg_id` / `sender_id` / `sender_handle` / `target` / `addressing`、
  `reply_hint` に「`wire_send(reply_to=…)` で返すと `body.message` が Room に出る」ことを書く。
- wire id は `sha256("hub-room\0" + node + room + seq)` から作る UUID。同じ発言を二度配送しても store（`save_prepared`）が 1 件に畳み、再通知もしない。
- 配送は federation relay と同じ `wire_ops::dispatch_wire("send")`。command なので未 ack の間は delivery actor が Machine Agent に再掲示する。

### 返信（Machine Agent → Room）

- `reply_to` の返信は、元の `from` である bridge に自動で届く（`expand_reply_recipients`）。bridge は `WireNotifier` で起き、保険として 10 秒ごとにも見る。
- 返信先の Room は **thread root の body から決める**。root が bridge 発（`from == hub-room@world` かつ `source == "hub_room"`）で、
  root の `created_at` から 60 分以内のときだけ `hub_room.room_id` に投稿する。
  返信待ちをメモリに持たないので、件数が育たず、daemon 再起動をまたいでも書き戻せる。
- 本文は `body.message` → `text` → `body` の順で最初の空でない文字列。`kind: "ack"` は受領の合図なので投稿しない。
- 読んだ wire は Room に出したかどうかに関わらず bridge が ack する（再掲示を止める）。`SendMessage` の失敗は warn ログに残し、再送しない。

## 寿命

`run_hub_federation` の 1 接続ごとに `start_room_bridge` を呼ぶ。

- 起動条件: `RoomBridgeDeps` がある（wire store と node_id がある）、`HubAuthState::Credentialed`、`nodes.Register` 成功。
- 止まるとき: 接続断・health poll 失敗・token 失効前の計画再接続・`hub/reconnect` 要求・daemon shutdown。
  `shutdown.child_token()` を cancel し、Room ごとの task は channel を閉じて終わる。次の接続で張り直す。
- cursor（`RoomBridgeDeps`）は daemon の寿命で共有する。

## テスト

`crates/vantage-point/src/daemon/hub_rooms_tests.rs`（31 件）。

- Small: 宛先判定（全体宛て / handle / short host / 先頭空白 / 部分一致の誤爆 / Machine 発言 / 削除済み / target 優先）、返信本文、4000 字の切り詰め、
  Hub の request / response の形、wire id、依頼 body、root からの Room 決定（bridge 発・TTL）
- Medium: cursor の初回と再接続、単調増加、atomic な保存と再読込、壊れたファイル、脱退した Room の掃除
- 往復: fake Hub（`RoomsApi` の実装）× 実 wire store（mem DB）で、
  購読 → Machine Agent に配送 → `reply_to` 返信 → `SendMessage(as_machine)`、Machine 発言の無視、再接続の `after_seq`、revoked、
  同じ seq の二重配送防止、bridge 以外の thread への返信を出さずに ack

## 未確認・残り

- 実 Hub（hub.chronista.club）との往復。手順: Credentialed で daemon を起動 → Hub で自機を Room に `AddMachine` →
  Room で `@<short-host> テスト` → daemon ログに `hub room → Machine Agent に配送` → Machine Agent が返信 → Room に Machine の発言が出る。
  全体宛て（`agent@machine`）は在籍マシンの数だけ返事が並ぶ。
- Machine Agent が会話中で長く返信しない場合、60 分を過ぎた返信は Room に出ない（ログには残る）。
- Hub 側の表示名解決と `@` 宛先チップは chronista-hub 側のタスク（`mem_1CiRN8bc8K9sTKcW4HMh9X`）。
