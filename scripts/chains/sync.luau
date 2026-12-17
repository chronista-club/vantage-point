-- R-Peek Chains: origin/nightly の取得・安全な fast-forward・全 worktree の ahead/behind 一覧（design 98）。
--
-- fast-forward は現在のブランチが nightly かつ作業ツリーが clean な時だけ進め、別ブランチや未コミット作業がある時は
-- 何も壊さず skip する。最後に全 worktree と origin/nightly の距離を一覧表示する。
return {
  id = "sync",
  label = "Nightly Sync",
  description = "origin/nightly を fetch し、clean な nightly なら ff-only 更新と submodule 同期 → 全 worktree の距離一覧",
  slot = "git-sync",
  phases = {
    { id = "fetch", label = "Fetch", cmd = { "git", "fetch", "origin", "nightly", "--prune" } },
    { id = "fast-forward", label = "Fast-Forward", cmd = { "ruby", "scripts/chains/steps.rb", "sync-ff" } },
    { id = "lanes-report", label = "Lanes Report", cmd = { "ruby", "scripts/chains/steps.rb", "sync-lanes-report" } },
  },
}
