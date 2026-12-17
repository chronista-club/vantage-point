-- R-Peek Chains: GUI（.app）に加えて daemon も新しい build で載せ替える（design 98 / 83）。
--
-- app:swap:detached（scripts/chains/app-swap.luau）の兄弟。各 phase に VP_SWAP_RESTART_DAEMON = "1" を渡し、
-- swap 段の前に稼働中 lane へ 30 秒前の再起動予告を wire で送ってから GUI と daemon を入れ替える。
-- macOS では launchd の job（`vp chain __worker`）として切り離されて進むため、daemon 再起動で道連れにならない。
return function(ctx)
  local function phase(id, label)
    return {
      id = id,
      label = label,
      cmd = { "mise", "run", "app:swap", "--", "--phase", id },
      env = { VP_SWAP_RESTART_DAEMON = "1" },
    }
  end
  return {
    id = "app:swap:full",
    label = "App Swap (Full + Daemon)",
    description = "30 秒前の予告後に /Applications/VantagePoint.app の差し替えと daemon 再起動まで通す（macOS、launchd job）",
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
