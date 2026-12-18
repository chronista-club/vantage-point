-- R-Peek Chains / `vp chain run session:title`: ローカル SLM（歩荷くん）による母語セッション命名（design 98 / 99）。
--
-- 3 Phase:
-- 1. Collect Context: ローカル推論先（`vp bokka status --json`）と対象セッションの会話文脈を確認する
-- 2. Local SLM (JA): 15 文字以内・体言止めの日本語タイトルをローカル SLM で生成する（英語出力時は 1 回リトライ）
-- 3. Apply Title: 前段で確定した候補タイトルを `TitleOrigin::Auto` として適用する（`Manual` は保護）
return {
  id = "session:title",
  label = "Session Title (母語更新)",
  description = "ローカル SLM（PLaMo 優先）で直近の会話から 15 文字以内の日本語タイトルを生成・適用する",
  slot = "session:title",
  phases = {
    {
      id = "collect",
      label = "Collect Context",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-collect" },
    },
    {
      id = "infer",
      label = "Local SLM (JA)",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-infer" },
    },
    {
      id = "apply",
      label = "Apply Title",
      cmd = { "ruby", "scripts/chains/steps.rb", "session-title-apply" },
    },
  },
}
