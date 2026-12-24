# 104. iOS Couch Cockpit（`apps/vp-apple`）— ソファーから会話・決定・Board を回す

> Status: Step 1（LAN / Tailscale 直結）実装。Memory: `mem_1CiL32hoJF1ckzbUGhXYTj`

## 目的

iPhone の片手操作で、Mac の `vp daemon` にいる agent と **話す・選ぶ・眺める** を進める。
編集と端末操作は Mac の仕事として残し、PTY も、端末内での script 実行も持たない。

## 構成

| 場所 | 責務 |
|---|---|
| `Wire/` | daemon と交わす JSON。送る形は vp-app の写し |
| `Conversation/` | `ConversationEvent` を表示状態へ畳む（I/O なし） |
| `Worlds/` | 接続先の発見・pair URL・指紋の計算（I/O なし） |
| `Auth/` | Creo ID の PKCE、loopback の受け口、Keychain |
| `Session/` | `WorldSession`（本物 = `LiveWorldSession`、`DemoWorldSession`） |
| `Store/` | 画面の状態と操作の入口 |
| `Board/` `Views/` | 描画 |

Rust は使わない。transport は `UnisonClient`、見た目は `CreoUI`。プロジェクトは XcodeGen が作る。

## 接続と信頼

1. Creo ID でサインインし、Hub の `nodes` / `Discover` から World を引く（OS の証明書検証を必ず通す）。
   Discover は他人の公開 node も返す。Hub は自分の node にだけ `audience` を付けるので、**無いものは候補に出さない**。
2. World へは、証明書を確かめてから `unison.auth` に credential を送る。
   - `CertificateProbe` が leaf 証明書だけを読み、検証失敗で閉じる。何も送らない。
   - 指紋は leaf DER の SHA-256（小文字 hex 64 文字、`cert_sha256`）。
   - 事前に知らされた指紋（Hub の `cert_sha256` / pair URL）→ 端末に保存した指紋、の順に照合する。
   - どちらも無ければ指紋を見せ、本人が Mac の `vp remote status` と見比べて承認した時だけ Keychain に保存して続ける。
   - 不一致なら止まる。自動では繋ぎ直さない。
   - 本接続は読んだ DER に固定する。probe の後に相手が入れ替わっても通らない。
3. `AuthResult.ok` を待ってから業務 channel を開く（未認証でも open 自体は成功に見えるため）。
4. token の期限が過ぎると、daemon は新しい channel の最初の要求を `unauthenticated` で断る。
   token を更新して同じ接続で認証し直し、断られた要求を 1 回だけ送り直す（処理の前に断られるので、二重にはならない）。

例外は Simulator の loopback だけ。daemon が loopback に認証を求めないので、credential を送らず証明書も見ない。
この経路は実機向けの build に入らない。

pair URL は誰でも作れるので、内容を見せて本人が確かめてから保存する。

## 会話

- 購読・submit・interrupt・respond は同じ `gui` channel、`codex:` / `codex-async:` への respond だけ `repo-proxy`（vp-app と同じ）。
- session は毎回明示する。省略すると daemon は Mac 側の注視に合わせるので、別の会話へ送りうる。
- 新しい Chat は `focus: false` で作り、Mac 側で見ている会話を動かさない。
- 切断か生存確認の失敗で、その接続の購読を全部畳んで繋ぎ直す。接続が生きたまま 1 つの購読だけが終わった時は、それだけを張り直す。
  履歴は `replay_start` で作り直されるので、繋ぎ直しても二重にならない。
- 送信が失敗したら、書いた文を入力欄へ戻す。自動では再送しない（二重実行を避ける）。
- 書きかけの文と回答は store に World ごとに置く。繋ぎ直し・lane の切り替え・履歴の再生では消えない（アプリの終了では消える）。
- daemon は再生に未回答の要求を含めないので、カードは再生をまたいで持ち越す。lane の状態がもう返事を待っていなければ閉じる。
- lane を離れる時は `unsubscribe` を送る。送らないと daemon は engine を休ませない。

### 「無い」からは何も決めない

daemon は起動の後、repo と lane を順に立ち上げる（repo が 19 個で約 8 秒）。その間の一覧は途中までしか入っていない。
応答が返らない要求も、届かなかったとは限らない。手元で推測して決めると、書いている文が別の会話へ送られたり、
回答が二重に届いたりするので、次の形にしている。

- 開いている会話は、一覧から見えなくなっても移さない。こちらで選ぶのは、まだ何も開いていない時だけ。
- `#1–#8` に置いた lane は、見当たらなくても枠を残す（`#3 —`）。空けるのは本人。
- 届いたか分からない回答は「確かめています」にして押させない。繋ぎ直し、その後に届いた lane の状態が
  返事を待っていれば開き直し、待っていなければ回答済みにする。
  codex は繋ぎ直すたびに未回答の一覧を送るので、lane の状態は見ず、その一覧だけで決める（非同期質問は lane の状態に現れない）。

## Board

HTML は `WKWebView` で描く。**script は動かさない**。加えて CSP、外の読み込みの遮断（content rule list）、画面遷移の禁止、
保存なしを重ね、遮断の準備に失敗したら開かない。外へのリンクも押せない（`BlueprintSandboxTests`）。

vp-app は CSP の下で script を許すが、iOS では許さない。script があると、CSP でも content rule list でも止まらない
WebRTC の通信と、人が押したように見せる `a.click()` で外へ出られることを、レビュー中に実測したため。
script で描く Blueprint は、script が動く前の姿で見える。

## Demo World

端末の中だけで動く。本物と同じ wire の JSON を同じ reducer に流すので、審査で見る画面は本物と同じ経路を通る。

## App Store への備え

| Guideline | 対応 |
|---|---|
| 2.1 | サインイン無しで全画面に触れる Demo World |
| 2.5.2 | 端末内で code を取得・実行して機能を変えない。Board の script も動かさない |
| 4.2.7 | 画面転送ではない。専用の画面で、本人の Mac に直接つなぐ |
| 3.1.1 | 購入への導線を持たない |

提出前に残る確認: アプリからのアカウント削除（5.1.1(v)）の要否、プライバシーの申告。

## Step 1 の範囲外と、わかっている制約

- `#1–#8` の並びは端末の中だけに持つ。vp-app の pin は daemon の口に出ていないので同期しない。
- **要求ごとの状態は daemon 側の責務で、この実装の範囲外（後続 `mem_1CiLAjhQgvhFvYudg3kMMj`）。** iOS は推測で補わない。
  - (a) `ReplayEnd` の後に未回答の要求を送り直さない。lane を開く前に出た Claude 系の要求はカードにならず、
    iOS は「返事を待っている」ことだけを示して Mac での回答を促す。
  - (b) ある端末で答えても、ほかの端末へ `PermissionCancelled` を送らない。iOS のカードは turn の終わりまで残る。
  - (c) `ClaudeHost::respond_permission` は、知らない・処理済みの `request_id` でも成功を返す。
    (b) の間に答えると、効かなかった回答が「許可しました」と見える。
- Hub の `Discover` は `cert_sha256` を運ばない。届けば自動照合に使うが、今は初回の承認が要る。
- `UnisonClient` の event の受信箱は 256 件で、溢れた分は知らせずに捨てる。受信と描画を切り離して避けているが、
  1 回の受信に 256 件を超えて詰まると欠けうる。根本の対応は SDK 側。
- codex の入力フォーム付き要求、`.drawio`、縮小版の無い画像は Mac で扱う。
- 外出先（Hub の relay）は Step 2。

## 手元で動かす

```bash
cd apps/vp-apple
scripts/prepare-apple-deps.sh      # 隣の checkout を使う。固定 commit だけなら VP_APPLE_DEPS=pinned
xcodegen generate
xcodebuild -project VantagePoint.xcodeproj -scheme VantagePointIOS \
  -destination 'platform=iOS Simulator,name=iPhone 17e' test
```

本物の daemon を読むテストは、`TEST_RUNNER_VP_LIVE_LANE=<lane address>` を付けた時だけ走る（書き込みはしない）。
