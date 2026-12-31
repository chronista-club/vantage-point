-- R-Peek Chains: Chronista プラグイン（chronista-plugins の 4 本）を Claude / Antigravity / Codex へ横断更新する（design 98）。
--
-- 各 CLI が PATH に無ければその Phase は skip（exit 0）。Claude は `--scope user` を明示して更新し、
-- Antigravity は Claude の最新版を import で同期し、最後に 3 箇所の版数を横並びで出す。
return {
  id = "plugins:update",
  label = "Plugins Update",
  description = "chronista-plugins を Claude(user) → Antigravity → Codex の順に更新し、版数を横並びで報告",
  slot = "plugins-update",
  phases = {
    { id = "claude", label = "Claude", cmd = { "ruby", "scripts/chains/steps.rb", "plugins-claude" } },
    { id = "agy", label = "Antigravity", cmd = { "ruby", "scripts/chains/steps.rb", "plugins-agy" } },
    { id = "codex", label = "Codex", cmd = { "ruby", "scripts/chains/steps.rb", "plugins-codex" } },
    { id = "report", label = "Report", cmd = { "ruby", "scripts/chains/steps.rb", "plugins-report" } },
  },
}
