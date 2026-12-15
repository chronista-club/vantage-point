-- R-Peek Chains: 普段使いの VP を作業ツリーの build で差し替える（design 98 / 83）。
--
-- detached = true: worker を呼び出し元から切り離す。macOS では vp-chains が自分の vp を退避して launchd の job
-- （`vp chain __worker`）として起こすので、GUI が差し替わっても・daemon が再起動しても worker は道連れにならない。
-- 4 段はそれぞれ `mise run app:swap -- --phase <id>`。どの段で止まったか・完了の通知は Chains の run に残る。
-- GUI が差し替わって再起動しても、新しい vp-app が同じ run を読み直して続きを表示する。
-- daemon は再起動しない（server 側の変更を効かせる時は CLI から VP_SWAP_RESTART_DAEMON=1 で打つ。
-- swap の段の前に全 lane へ 30 秒前の予告を送る）。
return function(ctx)
  local function phase(id, label)
    return { id = id, label = label, cmd = { "mise", "run", "app:swap", "--", "--phase", id } }
  end
  return {
    id = "app:swap:detached",
    label = "App Swap",
    description = "作業ツリーの build で /Applications/VantagePoint.app を差し替えて再起動（macOS、launchd の job で進む）",
    slot = "app-swap",
    detached = true,
    phases = {
      phase("preflight", "Preflight"),
      phase("build", "Build & Sign"),
      phase("swap", "Stop & Swap"),
      phase("launch", "Launch & Ready"),
    },
  }
end
