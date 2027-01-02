# 104. iOS Couch Cockpit（`apps/vp-apple`）— ソファーから会話・決定・Board を回す

> Status: Step 1（LAN / Tailscale 直結）実装。Memory: `mem_1CiL32hoJF1ckzbUGhXYTj` / `mem_1CiLc2hjus5MwMU6ueYgUZ`

## 目的

iPhone の片手操作で、Mac の `vp daemon` にいる agent と **話す・選ぶ・眺める** を進める。
編集と端末操作は Mac の仕事として残し、PTY も、端末内での script 実行も持たない。

## 構成

| 場所 | 責務 |
|---|---|
| `Wire/` | daemon と交わす JSON。送る形は vp-app の写し |
| `Conversation/` | `ConversationEvent` を表示状態へ畳む（I/O なし） |
| `Worlds/` | 接続先の発見・pair URL・指紋の計算（I/O なし） |
| `Auth/` | Creo ID の PKCE とアカウントの切り替え・削除、loopback の受け口、Keychain |
| `Session/` | `WorldSession`（本物 = `LiveWorldSession`、`DemoWorldSession`） |
| `Store/` | 画面の状態と操作の入口（`CockpitStore`）、端末に残すユーザー設定（`UserSettings`） |
| `Voice/` | マイクと音声認識、話した言葉を下書きへ書く規則 |
| `Board/` `Views/` | 描画 |

Rust は使わない。transport は `UnisonClient`、見た目は `CreoUI`。プロジェクトは XcodeGen が作る。

## 接続と信頼

1. Creo ID でサインインし、Hub の `nodes` / `Discover` から World を引く（OS の証明書検証を必ず通す）。
   Discover は他人の公開 node も返す。Hub は自分の node にだけ `audience` を付けるので、**無いものは候補に出さない**。
   Hub の既定は `hub.chronista.club:12879`（Mac の `config.kdl` の `hub-addr` と同じ番号）。設定で替えられる。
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

### 同じ LAN にいる時の `.local`

Mac は LAN の IPv4 と Tailscale の住所を Hub に載せない。載るのが IPv6 だけだと、IPv6 の経路が無い Wi-Fi からは届かない。
そこで handle が `….local`（mDNS の名前）なら、`<handle>:<最初に載っている住所の port、無ければ 32001>` を候補の**最後**に足す。

- 載っている住所を先に試すので、同じ LAN でも、そちらが届かない間は 1 件につき最長 5 秒待つ。
- 住所が 1 つも載っていない World も、`.local` があれば一覧に出す。
- 名前は同じ LAN の誰でも名乗れる。上の証明書の照合を同じように通すので、credential は照合の前に出ない。
- mDNS が届かない所（外出先、端末どうしの通信を禁じた Wi-Fi）では役に立たない。それは Step 2 の relay で扱う。

### 照合の例外

例外は Simulator の loopback だけ。daemon が loopback に認証を求めないので、credential を送らず証明書も見ない。
この経路は実機向けの build に入らない。

pair URL は誰でも作れるので、内容を見せて本人が確かめてから保存する。

## 設定

テーマ・Demo の表示・Hub の住所は、キー名・既定値・検証・保存のすべてを `UserSettings` だけが持つ。
画面は `SettingsView` の 1 つで、一覧と会話のどちらの ⚙️ からも開く。会話から開いても接続は切らない。
シートは `RootView` に付ける。設定からの切り替えや削除で World を離れても、結果の表示ごと閉じてしまわないため。

## 複数の Creo ID

使い分ける人だけが設定で触れればよいので、一覧の画面には今のメールを小さく出すだけにする。

- token は人ごとに Keychain の `creo-id.tokens.<sub>` へ、並びと選択は `creo-id.accounts` へ置く。
  切り替えは保存済みの token を選び直すだけで、ブラウザを開かない。
- 人を足す時は `prompt=login` と、Safari の Cookie を使わない認証画面で開く。前の人のまま通り抜けないため。
- 誰かは id_token の中身で見分け、メールが無ければ `/userinfo` に聞く。id_token の署名は確かめない。
  token endpoint から TLS で直接受け取ったものを、画面と保存先の区別にだけ使う。権限は daemon と Hub が access token で決める。
- 1 人分しか持てなかった頃の `creo-id.tokens` は、`sub` が分かるまでその場所のまま使い、分かったら移す。
  確かめられない間もサインインは続く。

### 前の人の token を、後の人の所へ混ぜない

- 接続は、始めた時の Creo ID に結び付ける。その人が選ばれていない間は token を渡さない。
  切り替えると Creo ID での接続は畳む。ペアリングの接続は人に付かないので残す。
- 走っている token の更新は、切り替えても止めない。待っている側には渡さず、元の人の枠にだけ保存する。
  rotation が有効だと、捨てた時にサーバー側だけが進み、戻った時にサインインし直しになるため。
  サインアウトとサインインし直しの後に届いた分は捨てる。
- 更新した token を Keychain に保存できなくても使い続け、次に使う時に保存し直す。その前にアプリが終わると、
  認証側では古い refresh token が使用済みになっていることがあり、サインインし直しになる。端末側では防げない。
- 使っている人をサインアウトすると、残りの先頭へ移る。
  token が失効した時は移らない（本人が選んでいないため）。
- 誰か分かっている人をサインアウトすると、誰か分からないままの枠も一緒に消す。消した本人の古いサインインが、後で戻ってこないため。
  別の人だった時は、その人のサインインし直しが要る（`/userinfo` に確かめられない間だけ起こる）。
- 誰か分からない枠と、同じ人と分かっている枠を統合する時は、分かっている方を新しいとみなして残す。
  サインインし直した時に id_token が返らず、`/userinfo` にも確かめられないと、この前提が外れて新しい方を捨て、古い token に戻る。
  scope に `openid` があり id_token は通常返るので、既知の制約として残した。別の人の token が混ざることは無い。
- サインアウトは端末から消すだけで、発行済みの token を認証側で失効させない。

### アカウントの削除（Guideline 5.1.1(v)）

設定から Creo ID の削除を申請できる。Creo ID は Creo Memories と共通で、受け付けるのも Creo Memories のサーバー
（`POST https://app.creo-memories.in/api/account/deletion`、creo-ios と同じ契約）。

- ふだんの token は Hub 向けで、この API には使えない。`audience: https://id.anycreative.tech` でその場でサインインし直し、
  得た token は 1 回だけ使って捨てる。保存済みのサインインには触れない。
- **認証した人の `sub` が、選択中の人の `sub` と一致しなければ API を呼ばない。** 誰か確かめられない時も呼ばない。
  不一致の後の再試行は `prompt=login` で開く。Safari に残った別の人のサインインで、何度も同じ不一致になるため。
- 選択中の人がまだ誰か分からない時は、比べる相手が無い。必ずサインインし直させ、そこで認証した人を削除の対象にする。画面にもそう出す。
- VP だけを使ってきた人は Creo Memories に登録が無く、削除の API が 401 を返す。登録を兼ねる
  `GET /api/app-settings/creo/sidebar` を 1 回呼び、200 の時だけ 1 回申請し直す。
- 削除が始まるのは申請の 30 日後。取り消しは Creo Memories アプリで行う（サインインし直すだけでは取り消されない）。
- `renewal: "failed"` は、申請は通ったが定期購入の自動更新を止められなかった、の意味。サインアウトせず、もう一度押してもらう。

## 会話

- 購読・submit・interrupt・respond は同じ `gui` channel、`codex:` / `codex-async:` への respond だけ `repo-proxy`（vp-app と同じ）。
- session は毎回明示する。省略すると daemon は Mac 側の注視に合わせるので、別の会話へ送りうる。
- 新しい Chat は `focus: false` で作り、Mac 側で見ている会話を動かさない。
- 切断か生存確認の失敗で、その接続の購読を全部畳んで繋ぎ直す。接続が生きたまま 1 つの購読だけが終わった時は、それだけを張り直す。
  履歴は `replay_start` から作り直すので、繋ぎ直しても二重にならない（下の「裏での再生」）。
- 送信が失敗したら、書いた文を入力欄へ戻す。自動では再送しない（二重実行を避ける）。
- 書きかけの文と回答は store に World ごとに置く。繋ぎ直し・lane の切り替え・履歴の再生では消えない（アプリの終了では消える）。
- daemon は再生に未回答の要求を含めないので、カードは再生をまたいで持ち越す。lane の状態がもう返事を待っていなければ閉じる。
- 会話を開いている間は、2 本目の `gui` channel で `repo/conversation/view/{lane}/active` を購読する（1 channel に購読は 1 つ）。
  daemon はこの購読を「表示中」と数え、ある間は engine を寝かせない。event の購読（`data/{lane}/event`）は数えない。
  - event の購読が済んでから張る。event は溜め置かれないので、逆にすると最初の再生を取りこぼす。
  - 「表示中」で daemon が起こすのは Mac 側で見ている session だけなので、開いた session は `conversation_demand_start` で別に頼む。
  - この購読だけが切れたら、0.5 秒おいてこれだけを張り直す。
- lane を離れる時は、どちらの購読も `unsubscribe` を送り、返事を待ってから閉じる。
  World を離れる時（`stop`）は、「表示中」を降りた返事を 2 秒まで待ってから接続を切る。
- 2 件以上続いた思考と tool は、1 行のグループにたたむ（`ActivityGrouping.swift`、vp-app の `segment_timeline` にならう）。
  行には状態・件数・1 行の中身を出し、押すと 1 件ずつ見える。発言・質問と承認のカード・お知らせ・エラーは束ねず、そこでグループを切る。
  グループの id は先頭の item から作るので、応答の途中で tool が増えても開閉は変わらない。

### 応答中のまま戻らない時

turn の終わりの event は届かないことがある（溢れた event は知らせずに捨てられる）。すると `■` のまま送れなくなり、
engine がもう次を待っていれば、`■` を押しても終わりの event は来ない。そこで lane の `phase` と突き合わせて閉じる。

- 今の接続で届いた `phase` が `working` 以外で、かつ会話の event が 7 秒途絶えていたら閉じる。
  daemon は `phase` の変化を 5 秒ごとにしか配らないので、それより長く待つ。短いと、始まったばかりの長い tool を終わったことにしてしまう。
- 閉じるのは、今の応答の出力（文・思考・tool）を受け取った後だけ。daemon は最初の出力が出るまで `working` にしないので、
  それまでの `waiting` は、終わったのか黙って考えているのか分からない（codex は送った直後に `in_flight: true` の履歴だけを流す）。
  一覧の `working` は、前の応答のものが遅れて残っていることがあるので、証拠にしない。受け取っていない応答は、本人が `■` を押せば戻れる。
- 一覧は変わった時しか届かないので、まだ静かでなければ、静かになる頃にもう一度見る。
- 一覧に無い lane と、`phase` を知らせたことのない古い daemon では、自動では閉じない。送信の結果を待つ間も閉じない。
- 本人が `■` を押した後は、2 秒途絶えて `phase` が `working` でなければ閉じる。停止の要求が失敗しても同じ。
- 完成した codex の文（`codex_message` の `append: false`）だけでは応答中にしない。turn の終わりの後に届くと、応答中のまま戻らないため。
  途中の文（`append: true`）は応答中にする。vp-app も同じ扱い（#1512）。

### 音声入力

入力欄の横のマイクで録音する。`AVAudioEngine` の音を `SFSpeechRecognizer` に渡し、途中経過を下書きに映す（creo-ios から移した）。

- 端末内の認識が使える言語では、必ず端末内で処理する（`requiresOnDeviceRecognition`）。使えない言語や端末では
  Apple のサーバーで認識されうるので、許可を求める文言でも、端末内で処理する場合と、音声が Apple のサーバーへ送信されうる場合の両方を伝える。
- 認識は 1 回およそ 1 分で打ち切られるので、45 秒を過ぎたら区切って続ける。
- `✓` は聞き取れた所までを残し、`✕` は録音の前の下書きに戻す。録音中に送信を押すと、確定してから送る。
- 話した言葉は、録音を始めた会話の下書きにだけ書く。会話か World を替えたら録音を止める。映し終えた分は元の会話に残る。
- 録音の間は、キーボードを閉じて手の入力を受けない。背景に回った時は確定し、電話などで中断された時は止める。
- 許可が無い時は案内と「設定を開く」を出す。文字の入力はそのまま使える。

### 裏での再生

lane を開くたびに、daemon は履歴を頭から流し直す。届くたびに描くと、会話が一度消えて上から流れて見える。
そこで `replay_start` から `replay_end` までは画面の裏で畳み、終わった時に 1 回だけ差し替える（`codex_history` も同じ）。

- 再生の間は、前に見えていた会話をそのまま出しておく（要求の取り消しだけは、押せないカードを残さないようすぐに映す）。描画の合図（`revision`）も、差し替えた時に 1 だけ進める。
- item の id は再生のたびに 0 から振る。同じ履歴なら同じ id になる。
- 終わりの印が 10 秒届かなければ、届いた所までで差し替える。daemon の配送も SDK の受信箱も、溢れた event を知らせずに捨てるため、
  待ち続けると、その後の応答まで裏に溜まって画面が止まる。
- 履歴に無い手元のもの（未回答・送信中のカード、送信中の発言）は、差し替える時に末尾へ移す。
- 途中で `error` か `engine_exited` が来たら、裏の分を捨てて今の画面で続ける。daemon の履歴の控えはどちらも含まないので、
  再生の途中に来るのは、いま起きたことだけ。

### 読んでいた位置

会話ごとに「最新に付いているか」と「一番上に見えていた行と、その上端からの距離」を store に覚える。World を離れるかアプリを終えると忘れる。

- 初めて開く会話と、最新に付いていた会話は、動きを付けずに一番下から見せる。離れている間に届いた分も含む。
  画面より短い会話は上から詰める（iOS 18 以降）。下端に寄せると、iOS 27 で会話が画面の外へ押し出される。
- 上へ戻って読んでいた会話は、その行へ戻し、下端に `↓ 最新へ` を出す。押すか、自分で一番下まで送ると、また最新に付いていく。
- 行の高さは、離れている間に応答が伸びたり、開いていたグループが閉じたりして変わる。戻した後に実際の位置を見て、
  違っていたら今の高さを測って合わせ直す。縮んでいたら、その行の終わりに合わせる。
- 履歴で差し替えた時は、前後の会話を中身で突き合わせて、同じ行へ戻す。id は並び順の番号なので、履歴に載らない回答済みのカードや、
  長い会話で切り落とされた先頭の分だけずれる。行が無くなっていたら、次に残っている行へ戻す。
- 末尾に着いたかは、末尾の印の位置で決める。`LazyVStack` は見える前の行も作るので、`onAppear` では決められない。

### 「無い」からは何も決めない

daemon は起動の後、repo と lane を順に立ち上げる（repo が 19 個で約 8 秒）。その間の一覧は途中までしか入っていない。
応答が返らない要求も、届かなかったとは限らない。手元で推測して決めると、書いている文が別の会話へ送られたり、
回答が二重に届いたりするので、次の形にしている。

- 開いている会話は、一覧から見えなくなっても移さない。こちらで選ぶのは、まだ何も開いていない時だけ。
- `#1–#8` に置いた lane は、見当たらなくても枠を残す（`#3 —`）。空けるのは本人。
- 届いたか分からない回答は「確かめています」にして押させない。繋ぎ直し、その後に届いた lane の状態が
  返事を待っていれば開き直し、待っていなければ回答済みにする。
  codex は繋ぎ直すたびに未回答の一覧を送るので、lane の状態は見ず、その一覧だけで決める（非同期質問は lane の状態に現れない）。

## Focus 8（`#1–#8`）

正本は Mac の `~/.local/state/vp/midi-pins.json`。`daemon-control` の `pins/get` と `pins/set` で読み書きし、Mac の画面と同じ並びを見せる。

- つないだ直後と 10 秒ごとに読む。空いた枠を、こちらで勝手に埋めない。
- 並べ替えはすぐ画面に出し、`pins/set` の返事で daemon が保存した形に合わせる。続けて変えた分は順番に送る。
  結果を待つ間に読んだ並びは、書き込む前のものかもしれないので使わない。失敗したら、最後に Mac から届いた並びへ戻す。
- **`pins/set` は 8 枠と色を丸ごと書き換える。** 今の接続で `pins/get` を読めるまでは編集を受けない。
  読む前に送ると、手元の古い控えや空の並びで Mac の pin を消してしまうため。
- 読んでから書くまでの間に Mac でも変えていたら、後から書いた方が残る（最長で 10 秒ほどの隙間）。版の照合は契約に無い。
- 別の枠に居る lane を置くと、行き先に居た lane と入れ替わる（vp-app の `assign_pin_slot` と同じ）。
- 空の枠はレールに出さない。置く操作は、lane の名前のメニューの「#1–#8 に置く」から行う。
- 次につなぐ時に Mac から届くまで見せるため、最後の並びを World ごとに端末へ控える（`focus-slots.v2.<World の id>`）。
  版を付けたのは、1.0 (2) までの控えが lane の届いた順だったから。
- `pins/get` を知らない古い daemon では、`#1–#8` は端末の控えのまま（無ければ空）で、編集もできない。lane は「+ Repo」から選べる。

## Board

HTML は `WKWebView` で描く。**script は動かさない**。加えて CSP、外の読み込みの遮断（content rule list）、画面遷移の禁止、
保存なしを重ね、遮断の準備に失敗したら開かない。外へのリンクも押せない（`BlueprintSandboxTests`）。

vp-app は CSP の下で script を許すが、iOS では許さない。script があると、CSP でも content rule list でも止まらない
WebRTC の通信と、人が押したように見せる `a.click()` で外へ出られることを、レビュー中に実測したため。
script で描く Blueprint は、script が動く前の姿で見える。

## Demo

UI 表記は `Machine` / `Demo` に統一（Decision `mem_1CiNFuBxzWdqt95HPmEXhi`）、内部識別子・永続化キーは互換維持。

端末の中だけで動く。本物と同じ wire の JSON を同じ reducer に流すので、審査で見る画面は本物と同じ経路を通る。

設定の「Demo を表示」で一覧から隠せる。既定は表示で、初めて開いた人と審査員には必ず見える。
Demo の中で隠すと一覧へ戻る。ほかの World の接続には触れない。

## App Store への備え

| Guideline | 対応 |
|---|---|
| 2.1 | サインイン無しで全画面に触れる Demo |
| 2.5.2 | 端末内で code を取得・実行して機能を変えない。Board の script も動かさない |
| 4.2.7 | 画面転送ではない。専用の画面で、本人の Mac に直接つなぐ |
| 3.1.1 | 購入への導線を持たない |
| 5.1.1(i) | 設定に、プライバシーポリシー（`https://vantage-point.app/privacy`）とサポート（`https://vantage-point.app/support`）へのリンク |
| 5.1.1(v) | 設定から Creo ID の削除を申請できる（上の「アカウントの削除」） |

### スクリーンショット

```bash
apps/vp-apple/scripts/capture-appstore-screenshots.sh   # build/screenshots/{iphone,ipad}/01-worlds.png 〜 04-board.png
```

専用の Simulator を作り、Demo を操作して 4 枚ずつ撮り、`asc screenshots validate` で寸法と透過を確かめる。アップロードはしない。

## Step 1 の範囲外と、わかっている制約

- 要求ごとの状態は daemon が正本（#1492）。未回答の要求は `ReplayEnd` の後に送り直され、回答を受け付けると
  全端末へ `PermissionCancelled` が流れ、待っていない要求への回答は断られる。
  取り消しは、答えた端末への返答より先に届くことがある。その時も、返答が成功なら「回答済み」として見せる。
  古い daemon には送り直しが無いので、カードの無い待ちには Mac での回答を促す表示を残している。
- Hub の `Discover` は `cert_sha256` を運ばない。届けば自動照合に使うが、今は初回の承認が要る。
- `UnisonClient` の event の受信箱は 256 件で、溢れた分は知らせずに捨てる。受信と描画を切り離して避けているが、
  1 回の受信に 256 件を超えて詰まると欠けうる。根本の対応は SDK 側。
- codex の入力フォーム付き要求、`.drawio`、縮小版の無い画像は Mac で扱う。
- 外出先（Hub の relay）は Step 2。

## レビューの経緯（複数の Creo ID、2026-12-24）

独立した 2 者のレビューを上限の 5 巡まで行い、最後の巡は片方が PASS、もう片方が上の統合の制約 1 件で FAIL。lead が制約として受け入れた。
途中の指摘が「誰か分からない枠が残る」状態に集まったので、例外を足す代わりに次の 2 つの形へ替えた。

- サインアウトで、誰か分からない枠も一緒に消す（消した id を覚えておく方法は、再起動をまたげなかった）。
- 前の人の接続を畳むかどうかは、操作の前に予想せず、済んだ後の状態で決める（予想は、仮の id が `sub` に替わる間に外れた）。

## 手元で動かす

```bash
cd apps/vp-apple
scripts/prepare-apple-deps.sh      # 隣の checkout を使う。固定 commit だけなら VP_APPLE_DEPS=pinned
xcodegen generate
xcodebuild -project VantagePoint.xcodeproj -scheme VantagePointIOS \
  -destination 'platform=iOS Simulator,name=iPhone 17e' test
```

本物の daemon を読むテストは、`TEST_RUNNER_VP_LIVE_LANE=<lane address>` を付けた時だけ走る（書き込みはしない）。

## TestFlight に配る

| 項目 | 値 |
|---|---|
| App Store Connect | Vantage Point for iOS（App ID `6851803501`） |
| Bundle ID | `tech.anycreative.vp.ios`（Mac 版の `tech.anycreative.vp` とは別） |
| 対応端末 | iPhone + iPad |
| version | `1.0`（`MARKETING_VERSION`） |

```bash
apps/vp-apple/scripts/upload-testflight.sh --archive-only   # build/VantagePoint.xcarchive を作るだけ。アップロードしない
VP_APPLE_DEPS=pinned apps/vp-apple/scripts/upload-testflight.sh   # archive → IPA → TestFlight の「mako Internal」へ配る
```

build 番号は、App Store Connect にある最大の整数 + 1（`BUILD_NUMBER` で指定もできる）。
`ASC_GROUP=""` を渡すと、グループに配らずアップロードだけする。
