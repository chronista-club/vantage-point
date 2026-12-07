# テスト戦略

テストは公開契約・状態遷移・失敗時の振る舞いを守る。検証対象の層と結果を分けて記録する。
CI の正本は [ci.yml](../../.github/workflows/ci.yml)。

## CI

| job | OS | 検証内容 |
|---|---|---|
| Format | Ubuntu | Rust の整形 |
| Clippy + Test | macOS | WebView bundle / test / typecheck、Rust lint / test、共有 agent-chat、生成物の差分 |
| Check (Windows) | Windows | WebView bundle と workspace の全 target の compile check |
| Security Audit | Ubuntu | cargo audit（許容 advisory は [.cargo/audit.toml](../../.cargo/audit.toml)） |

main / nightly 宛 PR で 4 job が動く。Windows の job はテスト実行ではない。
macOS job は通常の workspace テストに加え、fixture を使う Codex Console / Chat の回帰テストを実行する。
共有 chat は workspace 外なので、[vendor/agent-chat](../../vendor/agent-chat/) のテストと型生成を別に実行する。
テスト後に tracked diff / 未追跡ファイルが生じた場合も CI は失敗する。

## ローカル標準コマンド

新規 worktree では submodule と WebView bundle を準備する。

```bash
git submodule update --init --recursive
mise run app:bundle
mise run check
mise run test
mise run claims
```

`check` は mbx check、`test` は build priority の回帰チェックと mbx test。
初回の cache 学習は高速化を保証しない。`claims` は散文の主張を抽出するだけなので、
各項目をコード・設定・実測結果と照合する。exit 0 を「主張がすべて正しい」の意味に使わない。

WebView:

```bash
cd crates/vp-app/webview
bun run test
bun run typecheck
```

Rust の CI 相当チェック（macOS）:

```bash
cargo fmt --all -- --check
taskpolicy -c utility cargo clippy --workspace --all-targets -- -D warnings
taskpolicy -c utility cargo test --workspace
```

他の Unix で taskpolicy が無い場合は `nice -n 10`、Windows では直接実行する。
重い build は lane 間で枠を調整し、開始・終了を wire で知らせる（[AGENTS.md](../../AGENTS.md)）。
文書だけの修正は参照照合・差分・claims など、変更の影響に合う検証を選ぶ。

## テストの置き方

- Rust の単体テストは対象 module の `#[cfg(test)]`、統合テストは各 crate の tests directory。
  実在する一覧は [vantage-point/tests](../../crates/vantage-point/tests/) を参照する。
- WebView の DOM / 状態遷移テストは [webview](../../crates/vp-app/webview/) に置く。
  非同期更新は test helper で反映を待つ。固定 sleep で偶然の成功を作らない。
- 入出力の契約、境界値、空・不正入力、失敗時の状態、再試行・再開を優先する。
  実装をそのまま写す assertion より、利用側から観測できる結果を確かめる。
- fixture / temporary directory / mock を使い、実ユーザーの state、実 engine、機材への書き込みを
  通常テストの前提にしない。

テスト数は固定値を本文に転記しない。実行したコマンドとその出力、対象 commit を記録する。

## 実機の確認

[engine スモーク行列](stand-smoke-matrix.md) は、コード上の対応表と実 engine の動作を分けて扱う。
compile、DOM テスト、bundle の成功だけでは、PTY / WKWebView / 認証 / MIDI の成功を主張しない。
実機操作は許可された lane・session・機材で行い、未実施なら手順と未確認点を報告する。
