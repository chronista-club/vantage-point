-- R-Peek Chains: VP の標準チェック（CI と同じ mise run check）。新しい worktree でも通るよう bundle を先に作る。
-- cargo の build は同じ Mac の他の run と枠を分け合うので、test と同じ slot（cargo-build）で 1 本ずつ流す。
return {
  id = "check",
  label = "Check",
  description = "WebView bundle → mise run check",
  slot = "cargo-build",
  phases = {
    { id = "bundle", label = "Bundle", cmd = { "mise", "run", "app:bundle" } },
    { id = "check", label = "Check", cmd = { "mise", "run", "check" } },
  },
}
