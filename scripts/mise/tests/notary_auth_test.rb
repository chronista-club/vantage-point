# task: mem_1Cho77RYy9AfwkpRopFDfj
# 公証認証の解決順（env プロファイル → Keychain → ASC API Key / asc CLI）の単体テスト。
# 実機の xcrun / asc / ~/.appstoreconnect は一切叩かない（runner・env・home を注入する）。
require "minitest/autorun"
require "tmpdir"
require "json"
require "fileutils"
require_relative "../vp"

class NotaryAuthTest < Minitest::Test
  def setup
    @home = Dir.mktmpdir("vp notary home ")
    @calls = []
    @logs = []
  end

  def teardown
    FileUtils.remove_entry(@home)
  end

  # argv -> [成功か, stdout]。responses は {argv => [ok, out]}。未登録の argv は失敗扱い。
  def runner(responses = {})
    lambda do |argv|
      @calls << argv
      responses.fetch(argv, [false, ""])
    end
  end

  def history_profile(name) = ["xcrun", "notarytool", "history", "--keychain-profile", name]

  def history_key(key, id, issuer) = ["xcrun", "notarytool", "history", "-k", key, "-d", id, "-i", issuer]

  def resolve(env: {}, responses: {}, has_command: ->(_) { false })
    VP.resolve_notary_auth(env: env, home: @home, runner: runner(responses),
                           has_command: has_command, log: ->(m) { @logs << m })
  end

  def dummy_p8(key_id)
    dir = File.join(@home, ".appstoreconnect", "private_keys")
    FileUtils.mkdir_p(dir)
    path = File.join(dir, "AuthKey_#{key_id}.p8")
    File.write(path, "-----BEGIN PRIVATE KEY-----\nSECRET-BODY\n-----END PRIVATE KEY-----\n")
    path
  end

  def test_explicit_profile_env_wins_over_default_profiles
    got = resolve(env: { "VP_NOTARY_PROFILE" => "mine" },
                  responses: { history_profile("mine") => [true, ""], history_profile("vp-notary") => [true, ""] })
    assert_equal ["--keychain-profile", "mine"], got
    assert_equal [history_profile("mine")], @calls
  end

  def test_blank_explicit_profile_is_ignored
    got = resolve(env: { "VP_NOTARY_PROFILE" => "" },
                  responses: { history_profile("vp-notary") => [true, ""] })
    assert_equal ["--keychain-profile", "vp-notary"], got
  end

  def test_failed_explicit_profile_falls_through_to_defaults
    got = resolve(env: { "VP_NOTARY_PROFILE" => "mine" },
                  responses: { history_profile("vp-notary") => [true, ""] })
    assert_equal ["--keychain-profile", "vp-notary"], got
  end

  def test_default_profile_order_prefers_vp_notary_then_lnx
    got = resolve(responses: { history_profile("lnx") => [true, ""], history_profile("ladyland") => [true, ""] })
    assert_equal ["--keychain-profile", "lnx"], got
    assert_equal [history_profile("vp-notary"), history_profile("lnx")], @calls
  end

  def test_env_api_key_fallback_when_keychain_is_closed
    key = dummy_p8("ABC123")
    env = { "ASC_KEY_PATH" => key, "ASC_KEY_ID" => "ABC123", "ASC_ISSUER_ID" => "iss-uuid" }
    got = resolve(env: env, responses: { history_key(key, "ABC123", "iss-uuid") => [true, ""] })
    assert_equal ["-k", key, "-d", "ABC123", "-i", "iss-uuid"], got
    refute_includes @logs.join("\n"), "SECRET-BODY"
    assert_includes @logs.join("\n"), "ABC123"
  end

  def test_env_api_key_with_missing_file_is_rejected
    env = { "ASC_KEY_PATH" => File.join(@home, "nope.p8"), "ASC_KEY_ID" => "ABC123", "ASC_ISSUER_ID" => "iss" }
    assert_nil resolve(env: env, responses: {})
    assert_equal 4, @calls.size, "Keychain の 4 プロファイルだけ試して、鍵ファイル不在なら API Key は叩かない"
  end

  def test_asc_cli_fallback_reads_key_id_issuer_and_default_p8
    key = dummy_p8("DEF456")
    status = JSON.generate("credentials" => [{ "keyId" => "NOTDEFAULT", "isDefault" => false },
                                             { "keyId" => "DEF456", "isDefault" => true }])
    responses = {
      ["asc", "auth", "status", "--output", "json"] => [true, status],
      ["asc", "auth", "issuer-id"] => [true, "  iss-from-asc\n"],
      history_key(key, "DEF456", "iss-from-asc") => [true, ""],
    }
    got = resolve(responses: responses, has_command: ->(n) { n == "asc" })
    assert_equal ["-k", key, "-d", "DEF456", "-i", "iss-from-asc"], got
  end

  def test_asc_cli_keeps_env_issuer_when_given
    key = dummy_p8("DEF456")
    status = JSON.generate("credentials" => [{ "keyId" => "DEF456", "isDefault" => true }])
    responses = {
      ["asc", "auth", "status", "--output", "json"] => [true, status],
      history_key(key, "DEF456", "env-iss") => [true, ""],
    }
    got = resolve(env: { "ASC_ISSUER_ID" => "env-iss" }, responses: responses, has_command: ->(n) { n == "asc" })
    assert_equal ["-k", key, "-d", "DEF456", "-i", "env-iss"], got
    refute_includes @calls, ["asc", "auth", "issuer-id"]
  end

  def test_asc_cli_garbage_json_does_not_raise
    responses = { ["asc", "auth", "status", "--output", "json"] => [true, "not json"] }
    assert_nil resolve(responses: responses, has_command: ->(n) { n == "asc" })
  end

  def test_asc_cli_non_object_json_does_not_raise
    ["[]", "null", "5", '"x"', '{"credentials":null}'].each do |text|
      responses = { ["asc", "auth", "status", "--output", "json"] => [true, text] }
      assert_nil resolve(responses: responses, has_command: ->(n) { n == "asc" }), text
    end
  end

  def test_asc_cli_non_string_key_id_is_ignored
    [123, true, ["a"], { "x" => 1 }].each do |bad|
      status = JSON.generate("credentials" => [{ "keyId" => bad, "isDefault" => true }])
      responses = { ["asc", "auth", "status", "--output", "json"] => [true, status] }
      assert_nil resolve(responses: responses, has_command: ->(n) { n == "asc" }), bad.inspect
    end
  end

  def test_env_key_id_skips_asc_cli
    resolve(env: { "ASC_KEY_ID" => "X" }, has_command: ->(n) { n == "asc" })
    refute(@calls.any? { |c| c.first == "asc" })
  end

  def test_asc_cli_is_skipped_when_command_missing
    assert_nil resolve(responses: {})
    refute(@calls.any? { |c| c.first == "asc" })
  end

  def test_everything_fails_returns_nil
    assert_nil resolve
  end
end
