-- R-Peek Chains: target/ の古い build artifact を回収する（`.mise/tasks/dev/gc`、design 98）。
--
-- Phase 1（dry-run）で `VP_GC_DRY=1 mise run dev:gc` を実行し、削除対象があれば exit 75（Reborn）で
-- 「↻ Resume 待ち」に一時停止する。Resume 承認後に Phase 2（collect）で本回収する。
-- 走行中の cargo と衝突しないよう cargo-build slot を共有する。
return {
  id = "dev:gc",
  label = "Build Cache GC",
  description = "target/ の dry-run で削除対象を確認し、Resume 承認後に incremental と古い deps を回収する",
  slot = "cargo-build",
  phases = {
    {
      id = "dry-run",
      label = "Dry Run",
      cmd = { "ruby", "scripts/chains/steps.rb", "dev-gc-dry" },
      max_rounds = 1,
      reborn_exit = 75,
    },
    {
      id = "collect",
      label = "Collect",
      cmd = { "ruby", "scripts/chains/steps.rb", "dev-gc-collect" },
    },
  },
}
