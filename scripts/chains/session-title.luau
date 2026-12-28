-- R-Peek Chains / `vp chain run session:title`: 歩荷くんによる母語セッション命名（design 98 / 99）。
--
-- 3 Phase:
-- 1. Collect Context: 命名の頭脳の準備（`vp bokka status --json`）と対象セッションの会話文脈を確認する
-- 2. Generate Title (JA): 15 文字以内・体言止めの日本語タイトルを命名の頭脳（既定はローカル SLM）で生成する（英語出力時は 1 回リトライ）
-- 3. Apply Title: 前段で確定した候補タイトルを `TitleOrigin::Auto` として適用する（`Manual` は保護）
return {
  id = "session:title",
  label = "Session Title (母語更新)",
  description = "歩荷くんの頭脳（既定はローカル SLM。クラウド選択時は外部送信あり）で直近の会話から 15 文字以内の日本語タイトルを生成・適用する",
  slot = "session:title",
  phases = {
    {
      id = "collect",
      label = "Collect Context",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-collect" },
    },
    {
      id = "infer",
      label = "Generate Title (JA)",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-infer" },
    },
    {
      id = "apply",
      label = "Apply Title",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-apply" },
    },
  },
}
