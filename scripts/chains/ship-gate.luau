-- R-Peek Chains: 出荷前の標準ゲート一式を 1 本の鎖で順に回す（design 98）。
-- check / test / dev:gc / security:preflight と同じ slot（cargo-build）を共有し、並列 lane から同時に投げても 1 本ずつ進む。
return function(ctx)
  local clippy_cmd = {
    "cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings",
  }
  if ctx.os == "macos" then
    clippy_cmd = {
      "taskpolicy", "-c", "utility",
      "cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings",
    }
  end

  return {
    id = "ship:gate",
    label = "Ship Gate",
    description = "fmt → bundle → check → clippy → test → claims → flow classify",
    slot = "cargo-build",
    phases = {
      { id = "fmt", label = "Format", cmd = { "cargo", "fmt", "--all", "--", "--check" } },
      { id = "bundle", label = "Bundle", cmd = { "mise", "run", "app:bundle" } },
      { id = "check", label = "Check", cmd = { "mise", "run", "check" } },
      { id = "clippy", label = "Clippy", cmd = clippy_cmd },
      { id = "test", label = "Test", cmd = { "mise", "run", "test" } },
      { id = "claims", label = "Claims", cmd = { "mise", "run", "claims" } },
      { id = "classify", label = "Classify", cmd = { "ruby", "scripts/chains/steps.rb", "flow-classify" } },
    },
  }
end
