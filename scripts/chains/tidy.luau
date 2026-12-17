-- R-Peek Chains: リポジトリの整理整頓（design 96 / 98）。
--
-- Phase 1（scan）は dry-run を走らせ、回収対象が 1 件以上あれば exit 75（nostos の Reborn）で
-- 「↻ Resume 待ち」に一時停止する。人間がログを確認して Resume を押すと 2 周目で承認を通過し、
-- Phase 2（apply）が `vp tidy --repo <repo> --apply` を実行する。対象 0 件なら停止せずそのまま完了する。
return {
  id = "tidy",
  label = "Repo Tidy",
  description = "vp tidy の dry-run で対象を確認し、Resume 承認後に --apply で回収する",
  slot = "repo-tidy",
  phases = {
    {
      id = "scan",
      label = "Scan",
      cmd = { "ruby", "scripts/chains/steps.rb", "tidy-scan" },
      max_rounds = 1,
      reborn_exit = 75,
    },
    {
      id = "apply",
      label = "Apply",
      cmd = { "ruby", "scripts/chains/steps.rb", "tidy-apply" },
    },
  },
}
