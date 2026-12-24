# 103. Remote World — LAN / Tailscale からの認証付き接続

> **Status**: Draft（実機の iPhone からの接続は未確認）
> **Task**: `mem_1CiL32hoJF1ckzbUGhXYTj`
> **対象**: `crates/vantage-point/src/daemon/remote/`、`crates/vantage-point/src/daemon/server.rs`、`crates/vantage-point/src/repo/server.rs`、`crates/vantage-point/src/commands/remote.rs`

## 何を・なぜ

iPhone などの端末が、LAN / Tailscale 越しに Mac の daemon へ QUIC で直接つなげるようにする。
CLI・vp-app・MCP は credential を持たずに daemon へつなぐので、同じ口を外へ開くと誰でも操作できる。
そこで待ち受けを 2 つに分ける。

| 面 | 待ち受け | 認証 | 使う側 |
|---|---|---|---|
| Local QUIC | `[::1]:<port>` と `127.0.0.1:<port>`（既定 32000 / dev 32100） | なし | CLI、vp-app、MCP、watchdog |
| Local HTTP | `[::]:<port>`、loopback 以外の peer は全 route で 403 | なし | health の確認、`/link`、shutdown |
| Remote QUIC | `[::]:<port + 1>`（既定 32001 / dev 32101、`VP_REMOTE_PORT` で変更） | 必須 | iPhone など |

どちらの QUIC も同じ `DaemonState` と `register_daemon_channels` を使う。Remote が起動できなくても Local は動く。

HTTP だけ bind を絞らずに peer で断るのは、別プロセスが先に loopback の同じ port を取っていても
daemon の起動を止めない、という既存の動作を保つため（`run_daemon` の `detect_loopback_tcp_conflict`）。

## 認証の門

`club-unison` の `enable_auth` は `unison.auth` を登録し、検証に通った接続へ principal を立てるだけで、
**ほかのチャネルを塞がない**。門は VP 側で作る（`gated_server`）。

1. 業務チャネルと `unison.discovery` を、公開しない内側の server に登録する。
2. 内側のチャネルを列挙し、「principal が有効でなければ handler を呼ばない」門で包んで Remote の server に写す。
3. Remote の server で `enable_auth` を呼ぶ。

チャネルが増えても自動で門の内側に入る。写されなかったチャネルは、素通しではなく Remote に存在しない。

principal はチャネルを開くたびに確かめ直す。JWT の期限切れ（同じく 60 秒まで許容）、logout、別アカウントへの login、`vp remote revoke` の後は、
つながったままの接続からも新しいチャネルを開けない。`vp auth logout --for hub` のように片方の token だけを
捨てた時は、残った token の `sub` を本人とするので、ここでの logout には当たらない。

### client から見た動き

- library は handler を呼ぶ前に open の成功を返す。**未認証でも open は成功に見える**。最初の request に
  `{"error":"unauthenticated"}` の Error frame が返り、チャネルが閉じる。
- client は `unison.auth` の `AuthResult.ok == true` を待ってから業務チャネルを開く。
- JWT の期限が切れたら、新しい JWT で `Authenticate` をやり直す。同じ接続のままでよい。

## credential

`Authenticate` の `credential` は UTF-8 文字列（16 KiB まで）。次のどちらかに通った時だけ認証する。

### Creo ID の JWT（主）

この Mac に `vp auth login` した本人だけを通す。未ログインなら常に拒否する。

- header: `alg` は `RS256` のみ、`kid` 必須
- 署名: `https://id.creo-memories.in/.well-known/jwks.json` の RSA 公開鍵で検証
- claims: `iss` = `https://id.creo-memories.in/`、`aud` に `https://hub.chronista.club` を含む、
  `exp` 必須（ずれは 60 秒まで許容）、`nbf` はあれば確認、`sub` が Mac の本人と完全一致

本人の `sub` は Mac の credentials ファイルにある access token から読む（hub 向け、無ければ creo 向け）。自分のファイルなので署名は確かめない。

JWKS は memory に置く。1 時間を過ぎるか、知らない `kid` が来たら取り直す。取り直しは 10 秒に 1 回まで。
取り直しに失敗した時は手元の鍵を使い続ける（internet が切れても LAN 内で使えるように）。

### ペアリングトークン（予備）

Creo ID に届かない現場用。`pair:<secret>`、secret は 256 bit の乱数（hex 64 文字）。
`<state>/remote-pair.json` に置き、SHA-256 同士を定数時間で比べる。

| コマンド | 動き |
|---|---|
| `vp remote status` | 待ち受け状態、接続先、`cert_sha256`、login とトークンの有無（トークン自体は出さない） |
| `vp remote pair` | トークンを発行し、接続先ごとに `vp://pair` URL を出す。発行済みなら同じものを出す |
| `vp remote revoke` | トークンを消す |

```text
vp://pair?host=<ip:port>&cert_sha256=<hex64>&token=pair:<secret>&name=<hostname>
```

IPv6 の host は `[addr]:port`。値は percent-encode し、空白は `%20` にする（`+` は使わない）。

## 証明書と `cert_sha256`

自己署名証明書（ECDSA P-256）を初回に作り、`<state>/remote-tls.crt.pem` と `remote-tls.key.pem` に残す。

**`cert_sha256` = server の leaf 証明書 DER の SHA-256、小文字 hex 64 文字。** client はこの値で pin する。

- 表示する場所: `vp remote status`、`vp remote pair`、`vp daemon status`、health の `remote.cert_sha256`
- client は指紋を確かめるまで JWT もトークンも送らない
- daemon は読み込んで検証した証明書の実体をそのまま listener に渡す。表示と提示がずれない
- どちらかのファイルが無ければ対で作り直す（指紋が変わるので、端末側の pin もやり直し）。壊れている時や
  対になっていない時は作り直さず、Remote を起動しない

## Hub への広告

`nodes.Register` の endpoints は、これまでどおり IPv6 のグローバルアドレスだけ。port は Remote の port にする。
LAN / Tailscale の IPv4 は公開せず、`vp remote status` / `pair` で手元に出す。
Remote が起動していなければ endpoints は空にする。

Hub の応答は `cert_sha256` を運べない。Hub で見つけた Mac への初回接続は、利用者が Mac の表示と見比べて承認する。

### federation への影響

別の daemon への `wire_send_direct` は、loopback 以外では公開 CA の証明書を要求する。相手は以前も今も
自己署名なので TLS で失敗し、送信前の失敗として relay に回る。この動作は変わらない。
daemon 同士の direct 接続を使うには、pin と credential の対応が別に要る。

## 脅威モデル

| 相手 | 防ぎ方 |
|---|---|
| 同じ Wi-Fi の第三者 | Local QUIC は loopback のみ、HTTP は peer で拒否、Remote は認証必須 |
| ほかの Creo ID 利用者 | `sub` の一致 |
| 偽造・改ざん・`alg` のすり替え | RS256 固定と署名検証 |
| 偽の Mac（中間者） | client の `cert_sha256` pin |
| でたらめな `kid` の連打 | JWKS の取り直し間隔 |
| 同じ Mac の別ユーザー | 秘密鍵とトークンは Unix で 0600 |

残るもの:

- 接続直後の `__identity` は未認証の相手にも届き、server 名・version・チャネル名の一覧が見える（library の仕様）。
- 未認証の接続は、相手が切るまで残る。接続数の上限は無い。
- JWT の期限切れ、revoke、logout の時点で開いているチャネルは、端末が切断するか daemon を再起動するまで残る。
- 認証を通った端末は Local と同じ操作ができる。チャネルごとの権限は分けていない。
- Local は同じ Mac の process を区別しない（以前と同じ）。
- Windows では秘密鍵とトークンの権限を state directory の ACL に任せる。

## Non-goals

- Hub Relay 経由の接続（Step 2）
- チャネル・操作ごとの権限分け、端末ごとのトークン
- daemon 同士の認証付き direct federation
- 接続数の制限など DoS への対策
- 証明書の自動更新

## 検証

- 単体: JWT（本人 / 別人 / `exp` / `aud` / `iss` / `nbf` / 欠けた claim / 改ざん / 別の鍵 / `none` / HS256）、
  JWKS の取り直し、トークンの一致・不一致・失効、証明書の再利用・破損・権限、URL、port
- 実 QUIC: 未認証で全チャネルが拒否、本人の JWT で `lanes/list` が成功、認証失敗後も施錠のまま、
  失効後に新しいチャネルを拒否、同じ接続での認証のやり直し、提示した証明書と指紋の一致、Local は両方の loopback で credential なしで成功
- HTTP: loopback 以外の peer は health も shutdown も 403

実機で未確認: 実物の Creo ID トークン、iPhone からの LAN / Tailscale 接続、macOS のファイアウォール、Windows の IPv4。
