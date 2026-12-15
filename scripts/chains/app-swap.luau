-- R-Peek Chains: 普段使いの VP を作業ツリーの build で差し替える（design 98）。
--
-- worker の phase は「launchd に swap を預ける」1 本だけ。受付た swap（scripts/mise/swap_detached.rb）が
-- 同じ run に 4 phase（Preflight → Build & Sign → Stop & Swap → Launch & Ready）を書き、以後の進行を持つ。
-- GUI が差し替わって再起動しても、新しい vp-app が同じ run を読み直して続きを表示する。
-- daemon は再起動しない（server 側の変更を効かせる時は CLI から VP_SWAP_RESTART_DAEMON=1 で打つ）。
return function(ctx)
  return {
    id = "app:swap:detached",
    label = "App Swap",
    description = "作業ツリーの build で /Applications/VantagePoint.app を差し替えて再起動（macOS、launchd に預ける）",
    slot = "app-swap",
    detached = true,
    phases = {
      { id = "submit", label = "Submit", cmd = { "mise", "run", "app:swap:detached" } },
    },
  }
end
