# frozen_string_literal: true
#
# VP — notarytool の認証引数解決（release:mac の公証が使う）。
#
# Keychain（Data Protection Keychain）は PC 再起動直後・画面ロック中・LaunchAgent 経由では閉じていて、
# `--keychain-profile` が通らないことがある。そのとき App Store Connect API Key（`asc` CLI の既定鍵）へ
# 落とす。lnx の `scripts/build-mac-dist.sh` の `resolve_notary_auth` と解決順は同じ。違いは、jq を使わず
# JSON.parse で読むこと、env 名を VP_NOTARY_PROFILE にしたこと、`vp-notary` を先頭に足したこと、
# ASC_KEY_PATH も実在ファイルかを確かめること。
#
# 設計方針: data / calculations / actions を分離。外界（コマンド実行・env・home・PATH）は全て引数で
# 注入できるので、テストは実機の xcrun / asc / ~/.appstoreconnect に触れない。
require "json"

module VP
  # 既定の Keychain プロファイル。先頭が最優先（`vp-notary` = release.md が案内する名前）。
  NOTARY_PROFILES = %w[vp-notary lnx midistage ladyland].freeze

  module_function

  # ── actions（既定の外界。テストでは差し替える） ─────────────

  # argv を shell 非経由で実行し、[成功か, stdout] を返す。stderr は捨てる
  # （鍵の中身や認証エラーの詳細をログへ流さない）。コマンド不在は失敗に畳む。
  def notary_capture(argv)
    out = IO.popen(argv, err: File::NULL, &:read)
    [$?.success?, out]
  rescue SystemCallError
    [false, ""]
  end

  # PATH 上に実行可能な name があるか。
  def command_on_path?(name, path: ENV.fetch("PATH", ""))
    path.split(File::PATH_SEPARATOR).any? do |dir|
      file = File.join(dir, name)
      File.file?(file) && File.executable?(file)
    end
  end

  # ── calculations ─────────────────────────────────────────

  # `asc auth status --output json` の出力から、既定（isDefault == true）の先頭の keyId を返す。
  # 壊れた JSON・想定外の形は nil（例外にしない）。
  def asc_default_key_id(json_text)
    data = JSON.parse(json_text)
    creds = data.is_a?(Hash) ? data["credentials"] : nil
    return nil unless creds.is_a?(Array)

    # keyId は String だけ受け付ける（数値・配列などが来ても後段の empty? や argv で落とさない）。
    creds.find { |c| c.is_a?(Hash) && c["isDefault"] == true && c["keyId"].is_a?(String) && !c["keyId"].empty? }
         &.fetch("keyId")
  rescue JSON::ParserError
    nil
  end

  # 公証に使う引数列（`xcrun notarytool submit` にそのまま足せる形）を解決する。無ければ nil。
  # 優先順: ① VP_NOTARY_PROFILE → ② Keychain プロファイル順 → ③ ASC API Key（env / asc CLI）。
  # runner: argv → [成功か, stdout]。has_command: 名前 → 実行可能か。
  def resolve_notary_auth(env: ENV, home: Dir.home, runner: method(:notary_capture),
                          has_command: method(:command_on_path?), log: method(:log))
    history = ["xcrun", "notarytool", "history"]
    profile_ok = ->(name) { runner.call(history + ["--keychain-profile", name]).first }

    explicit = env["VP_NOTARY_PROFILE"].to_s
    if !explicit.empty? && profile_ok.call(explicit)
      log.call("公証プロファイル: #{explicit}")
      return ["--keychain-profile", explicit]
    end

    NOTARY_PROFILES.each do |name|
      next unless profile_ok.call(name)

      log.call("公証プロファイル: #{name}")
      return ["--keychain-profile", name]
    end

    # Keychain が閉じている場合の App Store Connect API Key フォールバック。
    key_path  = env["ASC_KEY_PATH"].to_s
    key_id    = env["ASC_KEY_ID"].to_s
    issuer_id = env["ASC_ISSUER_ID"].to_s

    if key_id.empty? && has_command.call("asc")
      ok, out = runner.call(["asc", "auth", "status", "--output", "json"])
      key_id = (ok && asc_default_key_id(out)) || ""
      if issuer_id.empty?
        ok, out = runner.call(["asc", "auth", "issuer-id"])
        issuer_id = ok ? out.strip : ""
      end
    end

    if key_path.empty? && !key_id.empty?
      guess = File.join(home, ".appstoreconnect", "private_keys", "AuthKey_#{key_id}.p8")
      key_path = guess if File.file?(guess)
    end

    if File.file?(key_path) && !key_id.empty? && !issuer_id.empty? &&
       runner.call(history + ["-k", key_path, "-d", key_id, "-i", issuer_id]).first
      # ログに出すのは key_id だけ（鍵ファイルの中身・issuer は出さない）。
      log.call("公証認証: App Store Connect API Key (#{key_id})")
      return ["-k", key_path, "-d", key_id, "-i", issuer_id]
    end

    nil
  end
end
