-- R-Peek Chains: セキュリティ監査とリリース前の健全性点検（`.github/workflows/ci.yml` / `.cargo/audit.toml`、design 98）。
--
-- cargo audit（既知脆弱性の検査）に続き、workspace 全 crate の version / rust-version 整合・
-- submodule の同期状態・`vp chain check` による全 chain 定義の検証を通す。
return {
  id = "security:preflight",
  label = "Security & Release Preflight",
  description = "cargo audit → workspace version / submodule / vp chain check の整合点検",
  slot = "cargo-build",
  phases = {
    { id = "cargo-audit", label = "Cargo Audit", cmd = { "ruby", "scripts/chains/steps.rb", "cargo-audit" } },
    { id = "workspace-sanity", label = "Workspace Sanity", cmd = { "ruby", "scripts/chains/steps.rb", "workspace-sanity" } },
  },
}
