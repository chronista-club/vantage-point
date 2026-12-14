-- R-Peek Chains: VP のテスト（mise run test）。check と同じ slot（cargo-build）で 1 本ずつ流す。
return {
  id = "test",
  label = "Test",
  description = "WebView bundle → mise run test",
  slot = "cargo-build",
  phases = {
    { id = "bundle", label = "Bundle", cmd = { "mise", "run", "app:bundle" } },
    { id = "test", label = "Test", cmd = { "mise", "run", "test" } },
  },
}
