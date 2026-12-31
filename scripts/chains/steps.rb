#!/usr/bin/env ruby
# frozen_string_literal: true

# Memory: mem_1Ci64b55AYkoVgqnfJrdde
# 標準 VP Chains（`scripts/chains/*.luau`）の各 phase が呼ぶ補助ランナー。
#
# - calculations: JSON / 出力の純粋判定（副作用なし、Minitest から直接検査）
# - actions: git / cargo / mise / vp（`VP_CHAIN_BIN` 優先）の起動と Reborn 承認マーカー管理
# - macOS 標準の `/usr/bin/ruby`（2.6 系）でも読める構文に保つ

require 'English'
require 'fileutils'
require 'json'
require 'open3'

module ChainSteps
  REBORN_EXIT = 75
  VALID_RUN_ID = /\A[A-Za-z0-9_-]{1,64}\z/.freeze
  LEAKY_GIT_ENV = %w[
    GIT_DIR
    GIT_WORK_TREE
    GIT_INDEX_FILE
    GIT_PREFIX
    GIT_CONFIG_PARAMETERS
    GIT_OBJECT_DIRECTORY
    GIT_COMMON_DIR
  ].freeze
  CLEAN_GIT_ENV = LEAKY_GIT_ENV.each_with_object({}) { |k, h| h[k] = nil }.freeze

  module_function

  # ── calculations（純粋） ───────────────────────────────────────────────────

  def resolve_vp_bin(env = ENV)
    ['VP_BIN', 'VP_CHAIN_BIN'].each do |key|
      val = env[key].to_s.strip
      return val unless val.empty?
    end
    'vp'
  end

  def resolve_mise_bin(env = ENV)
    val = env['VP_MISE_BIN'].to_s.strip
    val.empty? ? 'mise' : val
  end

  def chain_round(env = ENV)
    raw = env['VP_CHAIN_ROUND'].to_s.strip
    /\A\d+\z/.match?(raw) ? raw.to_i : 1
  end

  def approval_marker_path(kind, env = ENV)
    state_dir = env['VP_CHAIN_STATE_DIR'].to_s.strip
    run_id = env['VP_CHAIN_RUN_ID'].to_s.strip
    return nil if state_dir.empty? || !VALID_RUN_ID.match?(run_id)

    File.join(state_dir, 'approved', "#{kind}-#{run_id}")
  end

  def session_title_candidate_path(env = ENV)
    state_dir = env['VP_CHAIN_STATE_DIR'].to_s.strip
    run_id = env['VP_CHAIN_RUN_ID'].to_s.strip
    return nil if state_dir.empty? || !VALID_RUN_ID.match?(run_id)

    File.join(state_dir, 'approved', "session-title-#{run_id}.txt")
  end

  # 環境変数（`VP_REPO` / `VP_LANE`）または worktree パス（`<repo>/.vp/lanes/<slug>`）から対象 lane address を決める。
  def resolve_target_lane_address(cwd, main_repo_name, env = ENV)
    explicit = env['VP_SESSION_TITLE_LANE'].to_s.strip
    return explicit unless explicit.empty?

    repo = env['VP_REPO'].to_s.strip
    lane = env['VP_LANE'].to_s.strip
    if !repo.empty? && !lane.empty?
      return lane == 'lead' ? "#{repo}/lead" : "#{repo}/lane/#{lane}"
    end

    normalized = cwd.to_s.tr('\\', '/')
    if (m = %r{/\.vp/lanes/([^/]+)}.match(normalized))
      return "#{main_repo_name}/lane/#{m[1]}"
    end

    "#{main_repo_name}/lead"
  end

  def session_title_lane_args(env = ENV)
    explicit = env['VP_SESSION_TITLE_LANE'].to_s.strip
    explicit.empty? ? [] : ['--lane', explicit]
  end

  def non_chat_model_id?(model_id)
    lower = model_id.to_s.strip.downcase
    lower.empty? ||
      lower.include?('mmproj') ||
      lower.include?('embed') ||
      lower.include?('bge-') ||
      lower.include?('e5-') ||
      lower.include?('text-embedding') ||
      lower.include?('rerank')
  end

  # `vp bokka status --json` の結果から命名の準備状態を判定する。
  def diagnose_bokka_status_for_title(report)
    probe = report.is_a?(Hash) ? report['probe'] : nil
    models = probe.is_a?(Hash) ? Array(probe['models']) : []
    chat_models = models.reject { |m| non_chat_model_id?(m) }
    roles = report.is_a?(Hash) ? Array(report['roles']) : []
    naming_role = roles.find { |r| r.is_a?(Hash) && r['id'] == 'session-naming' }
    naming_disabled = naming_role && naming_role['effective'] == false
    # クラウドの頭脳は常駐推論を使わないので、probe を条件にしない。
    brain = naming_role && naming_role['brain']
    if !naming_disabled && %w[haiku hydrogen].include?(brain)
      return [true, "✓ 命名の頭脳: #{brain}（クラウド・外部送信あり: 会話の断片を送ります）"]
    end
    diagnosis = report.is_a?(Hash) ? Array(report['diagnosis']).map(&:to_s) : []
    no_chat_diag = diagnosis.any? { |d| d.include?('チャットモデルが載っていません') }

    if !naming_disabled && !no_chat_diag && probe.is_a?(Hash) && probe['ok'] == true && !chat_models.empty?
      lat = probe['latency_ms'] ? "#{probe['latency_ms']}ms" : 'n/a'
      return [true, "✓ ローカル推論先: #{probe['endpoint']} (#{lat}, models: #{chat_models.join(', ')})"]
    end

    reason = if naming_disabled
               '「セッションの命名」役割が OFF のためスキップできません'
             elsif probe.is_a?(Hash) && probe['ok'] == true
               "推論先 #{probe['endpoint']} にチャットモデルがロードされていません"
             elsif probe.is_a?(Hash)
               "推論先 #{probe['endpoint']} が応答しません (#{probe['error'] || 'unreachable'})"
             else
               'ローカル推論先の状態を取得できません'
             end
    lines = ["✗ #{reason}"]
    diagnosis.each { |d| lines << "  → #{d}" }
    lines << '  → 確認: vp bokka status' if diagnosis.empty?
    [false, lines.join("\n")]
  end

  # `vp lane rename --auto` の出力行から候補タイトル文字列を抽出する。
  def parse_proposed_title_output(output)
    output.to_s.each_line do |raw|
      line = raw.strip
      if (m = /\A\[vp lane rename --auto\]\s+\S+\s+候補:\s+(.+?)（保存していません）\z/.match(line))
        title = m[1].strip
        return title unless title.empty?
      end
      if (m = /\A\[vp lane rename --auto\]\s+\S+\s+→\s+(.+)\z/.match(line))
        title = m[1].strip
        return title unless title.empty?
      end
    end
    nil
  end

  # `vp tidy --json` の結果から、`--apply` が実際に回収・退避・prune する件数を数える。
  def tidy_reclaimable_count(report)
    warnings = Array(report['warnings'])
    liveness_unknown = warnings.any? { |w| w.to_s.include?('lane の稼働状況が不明') }

    repo_total = Array(report['repos']).sum do |repo|
      clutter = Array(repo.dig('vp_dir', 'entries')).count { |e| e['kind'] == 'clutter' }
      prunable = Array(repo.dig('prunable_worktrees', 'worktrees')).size
      lanes_held = !repo.dig('lanes', 'held').nil? || liveness_unknown
      reclaim_lanes = if lanes_held
                        0
                      else
                        Array(repo.dig('lanes', 'lanes')).count { |l| l['verdict'] == 'reclaim' }
                      end
      sweep_candidates = if !lanes_held && repo.dig('sweep', 'status') == 'ok'
                           Array(repo.dig('sweep', 'data', 'candidates')).size
                         else
                           0
                         end
      clutter + prunable + reclaim_lanes + sweep_candidates
    end

    scratch = report['scratch'] || {}
    scratch_expired = scratch['expired_files'].to_i + scratch['expired_dirs'].to_i
    repo_total + scratch_expired
  end

  def format_tidy_summary(report)
    lines = ['vp tidy — dry-run（読むだけ）']
    Array(report['warnings']).each { |w| lines << "⚠ #{w}" }
    Array(report['repos']).each do |repo|
      lines << "■ #{repo['name']} (#{repo['root']})"
      Array(repo.dig('vp_dir', 'entries')).each do |e|
        lines << "  .vp/#{e['name']} [#{e['kind']}] (#{e['files']} files, #{e['bytes']} B)"
      end
      Array(repo.dig('prunable_worktrees', 'worktrees')).each do |wt|
        lines << "  孤児 worktree: #{wt}"
      end
      held = repo.dig('lanes', 'held')
      lines << "  lanes: 保留（#{held}）" if held
      Array(repo.dig('lanes', 'lanes')).each do |l|
        lines << "  lane #{l['name']}: #{l['verdict']} — #{l['reason']}"
      end
      if repo.dig('sweep', 'status') == 'ok'
        Array(repo.dig('sweep', 'data', 'candidates')).each do |c|
          lines << "  sweep 候補: #{c['branch']} (#{c['reason']})"
        end
      end
    end
    sc = report['scratch'] || {}
    lines << "■ scratch (TTL #{sc['ttl_days']} 日): 期限切れ #{sc['expired_files'].to_i} files / #{sc['expired_dirs'].to_i} dirs / #{sc['expired_bytes'].to_i} B"
    lines.join("\n")
  end

  # `VP_GC_DRY=1 mise run dev:gc` の出力から削除対象の有無を判定する。
  def dev_gc_reclaimable?(output)
    clean = output.to_s.gsub(/\e\[[0-9;]*m/, '')
    return true if clean.match?(%r{\btarget/(?:[^/\s]+/){1,2}incremental\s+\(})

    clean.scan(/Would clean:\s*([0-9]+(?:\.[0-9]+)?)\b/i).any? { |(num)| num.to_f > 0.0 }
  end

  def parse_worktrees_porcelain(porcelain)
    porcelain.to_s.split("\n\n").map do |block|
      lines = block.lines.map(&:strip).reject(&:empty?)
      wt_line = lines.find { |l| l.start_with?('worktree ') }
      next nil unless wt_line

      path = wt_line.sub(/\Aworktree /, '')
      head_line = lines.find { |l| l.start_with?('HEAD ') }
      branch_line = lines.find { |l| l.start_with?('branch ') }
      {
        path: path,
        head: head_line ? head_line.sub(/\AHEAD /, '') : nil,
        branch: branch_line ? branch_line.sub(%r{\Abranch refs/heads/}, '') : '(detached)',
        prunable: lines.any? { |l| l.start_with?('prunable') },
        bare: lines.include?('bare')
      }
    end.compact
  end

  def validate_workspace_metadata(metadata, expected_rust_version = nil)
    members = Array(metadata['workspace_members'])
    return 'workspace_members が空です' if members.empty?

    by_id = Array(metadata['packages']).each_with_object({}) { |pkg, h| h[pkg['id']] = pkg }
    pkgs = members.map { |id| by_id[id] }.compact
    return 'workspace member の package 解決に失敗しました' if pkgs.size != members.size

    versions = pkgs.map { |p| p['version'] }.uniq
    if versions.size != 1 || versions.first.to_s.strip.empty?
      detail = pkgs.map { |p| "#{p['name']}=#{p['version']}" }.join(', ')
      return "workspace crate 間で version が不整合です: #{detail}"
    end

    if expected_rust_version && !expected_rust_version.empty?
      mismatched = pkgs.select do |p|
        rv = p['rust_version'].to_s.strip
        !rv.empty? && rv != expected_rust_version
      end
      unless mismatched.empty?
        detail = mismatched.map { |p| "#{p['name']}=#{p['rust_version']}" }.join(', ')
        return "rust-toolchain.toml (#{expected_rust_version}) と rust-version が不整合です: #{detail}"
      end
    end

    nil
  end

  def validate_submodule_status(status_text)
    status_text.to_s.each_line do |raw|
      next if raw.strip.empty?

      case raw[0]
      when '-'
        return "submodule が未初期化です: #{raw.strip}"
      when '+'
        return "submodule に index との差分があります: #{raw.strip}"
      when 'U'
        return "submodule が競合しています: #{raw.strip}"
      end
    end
    nil
  end

  # ── actions（副作用） ──────────────────────────────────────────────────────

  def capture3_safe(*args, **opts)
    Open3.capture3(*args, **opts)
  rescue SystemCallError => e
    ['', e.message, nil]
  end

  def capture2e_safe(*args, **opts)
    Open3.capture2e(*args, **opts)
  rescue SystemCallError => e
    ["#{e.message}\n", nil]
  end

  def run_system(*args)
    ok = system(*args)
    return 0 if ok

    if ok.nil?
      cmd_label = args.first.is_a?(Hash) ? args[1] : args[0]
      warn "✗ コマンドを起動できません: #{cmd_label}"
      return 1
    end
    $CHILD_STATUS ? $CHILD_STATUS.exitstatus || 1 : 1
  end

  def resolve_main_repo_name(cwd = Dir.pwd)
    out, _err, st = capture3_safe(
      CLEAN_GIT_ENV, 'git', 'rev-parse', '--git-common-dir',
      chdir: cwd
    )
    if st && st.success?
      common = File.expand_path(out.strip, cwd)
      return File.basename(File.dirname(common)) if File.basename(common) == '.git'
    end
    File.basename(File.expand_path(cwd))
  end

  def run_reborn_scan(kind, empty_msg, env: ENV)
    $stdout.sync = true
    marker = approval_marker_path(kind, env)
    round = chain_round(env)
    if round >= 2
      if marker
        FileUtils.mkdir_p(File.dirname(marker))
        File.write(marker, "approved\n")
      end
      puts "✓ Resume 承認済み (round=#{round}) — 実行フェーズへ進みます"
      return 0
    end

    FileUtils.rm_f(marker) if marker
    reclaimable, err_code = yield
    return err_code if err_code && err_code != 0

    if reclaimable
      puts '↻ 回収対象があります — ログを確認し、R-Peek の Resume（または vp chain resume）で実行へ進みます'
      REBORN_EXIT
    else
      puts "✓ #{empty_msg}"
      0
    end
  end

  def consume_reborn_approval(kind, env: ENV)
    $stdout.sync = true
    return :approved if env['VP_CHAIN_RUN_ID'].to_s.strip.empty?

    marker = approval_marker_path(kind, env)
    unless marker
      warn '✗ VP_CHAIN_STATE_DIR または VP_CHAIN_RUN_ID が不正なため実行を拒否します'
      return :denied
    end
    unless File.file?(marker)
      puts '✓ 前段で対象なしと確認済み — スキップします'
      return :skip
    end

    FileUtils.rm_f(marker)
    begin
      Dir.rmdir(File.dirname(marker))
    rescue SystemCallError
      nil
    end
    :approved
  end

  def cmd_flow_classify
    run_system(resolve_vp_bin, 'flow', 'classify')
  end

  def cmd_tidy_scan
    run_reborn_scan('tidy', '整理対象なし') do
      vp = resolve_vp_bin
      repo = resolve_main_repo_name
      out, err, st = capture3_safe(vp, 'tidy', '--repo', repo, '--json')
      unless st && st.success?
        warn "✗ vp tidy の実行に失敗しました: #{err.strip}" unless err.strip.empty?
        next [false, st ? st.exitstatus || 1 : 1]
      end
      begin
        report = JSON.parse(out)
      rescue JSON::ParserError => e
        warn "✗ vp tidy の JSON 解析に失敗しました: #{e.message}"
        next [false, 1]
      end
      puts format_tidy_summary(report)
      count = tidy_reclaimable_count(report)
      puts "検出された回収対象: #{count} 件" if count > 0
      [count > 0, 0]
    end
  end

  def cmd_tidy_apply
    case consume_reborn_approval('tidy')
    when :denied then return 1
    when :skip then return 0
    end
    vp = resolve_vp_bin
    repo = resolve_main_repo_name
    run_system(vp, 'tidy', '--repo', repo, '--apply')
  end

  def cmd_dev_gc_dry
    run_reborn_scan('dev-gc', '回収対象なし') do
      unless Dir.exist?(File.join(Dir.pwd, 'target'))
        puts 'target/ が未作成です'
        next [false, 0]
      end
      mise = resolve_mise_bin
      out, st = capture2e_safe({ 'VP_GC_DRY' => '1' }, mise, 'run', 'dev:gc')
      print out
      next [false, st ? st.exitstatus || 1 : 1] unless st && st.success?

      [dev_gc_reclaimable?(out), 0]
    end
  end

  def cmd_dev_gc_collect
    case consume_reborn_approval('dev-gc')
    when :denied then return 1
    when :skip then return 0
    end
    mise = resolve_mise_bin
    run_system({ 'VP_GC_DRY' => nil }, mise, 'run', 'dev:gc')
  end

  def cmd_sync_ff
    $stdout.sync = true
    b_out, _b_err, b_st = capture3_safe(CLEAN_GIT_ENV, 'git', 'symbolic-ref', '--quiet', '--short', 'HEAD')
    branch = b_st && b_st.success? ? b_out.strip : '(detached)'
    s_out, s_err, s_st = capture3_safe(CLEAN_GIT_ENV, 'git', 'status', '--porcelain')
    unless s_st && s_st.success?
      warn s_err
      return s_st ? s_st.exitstatus || 1 : 1
    end
    clean = s_out.strip.empty?

    if branch == 'nightly' && clean
      rc = run_system(CLEAN_GIT_ENV, 'git', 'merge', '--ff-only', 'origin/nightly')
      return rc unless rc == 0
    else
      reasons = []
      reasons << "branch=#{branch}" unless branch == 'nightly'
      reasons << 'dirty' unless clean
      puts "skip ff-only (#{reasons.join(', ')})"
    end

    if clean && File.file?('.gitmodules')
      rc = run_system(CLEAN_GIT_ENV, 'git', 'submodule', 'update', '--init', '--recursive')
      return rc unless rc == 0
    elsif !clean && File.file?('.gitmodules')
      puts 'skip submodule update (dirty working tree)'
    end
    0
  end

  def cmd_sync_lanes_report
    $stdout.sync = true
    wt_out, wt_err, wt_st = capture3_safe(CLEAN_GIT_ENV, 'git', 'worktree', 'list', '--porcelain')
    unless wt_st && wt_st.success?
      warn wt_err
      return wt_st ? wt_st.exitstatus || 1 : 1
    end
    worktrees = parse_worktrees_porcelain(wt_out).reject { |w| w[:bare] }
    _v_out, _v_err, has_base = capture3_safe(CLEAN_GIT_ENV, 'git', 'rev-parse', '--verify', '--quiet', 'origin/nightly')

    puts 'Worktrees vs origin/nightly:'
    worktrees.each do |wt|
      if wt[:prunable]
        puts format('  %-32s %13s  %s', wt[:branch], '(prunable)', wt[:path])
        next
      end
      if !(has_base && has_base.success?) || wt[:head].nil? || /\A0+\z/.match?(wt[:head])
        puts format('  %-32s %13s  %s', wt[:branch], 'n/a', wt[:path])
        next
      end
      cnt_out, _cnt_err, cnt_st = capture3_safe(
        CLEAN_GIT_ENV, 'git', 'rev-list', '--left-right', '--count', "origin/nightly...#{wt[:head]}"
      )
      if cnt_st && cnt_st.success?
        behind, ahead = cnt_out.split.map(&:to_i)
        puts format('  %-32s +%d / -%-6d  %s', wt[:branch], ahead, behind, wt[:path])
      else
        puts format('  %-32s %13s  %s', wt[:branch], 'n/a', wt[:path])
      end
    end
    0
  end

  def cmd_cargo_audit
    $stdout.sync = true
    unless File.file?('.cargo/audit.toml')
      warn '✗ .cargo/audit.toml が見つかりません'
      return 1
    end
    _out, _err, st = capture3_safe('cargo', 'audit', '--version')
    unless st && st.success?
      warn '✗ cargo-audit が未導入です（CI と同じ導入手順: cargo install cargo-audit --locked）'
      return 1
    end
    run_system('cargo', 'audit')
  end

  def cmd_workspace_sanity
    $stdout.sync = true
    unless File.file?('.cargo/audit.toml')
      warn '✗ .cargo/audit.toml が見つかりません'
      return 1
    end
    expected_rust = if File.file?('rust-toolchain.toml')
                      File.read('rust-toolchain.toml')[/^\s*channel\s*=\s*"([^"]+)"/, 1]
                    end

    meta_out, meta_err, meta_st = capture3_safe('cargo', 'metadata', '--no-deps', '--format-version', '1', '--locked')
    unless meta_st && meta_st.success?
      warn meta_err
      return meta_st ? meta_st.exitstatus || 1 : 1
    end
    begin
      metadata = JSON.parse(meta_out)
    rescue JSON::ParserError => e
      warn "✗ cargo metadata の JSON 解析に失敗しました: #{e.message}"
      return 1
    end
    if (err = validate_workspace_metadata(metadata, expected_rust))
      warn "✗ #{err}"
      return 1
    end
    member_count = Array(metadata['workspace_members']).size
    version = Array(metadata['packages']).find { |p| p['id'] == metadata['workspace_members'].first }['version']
    puts "✓ workspace crates (#{member_count}) version=#{version}#{expected_rust ? " rust-version=#{expected_rust}" : ''}"

    sub_out, sub_err, sub_st = capture3_safe(CLEAN_GIT_ENV, 'git', 'submodule', 'status', '--recursive')
    unless sub_st && sub_st.success?
      warn sub_err
      return sub_st ? sub_st.exitstatus || 1 : 1
    end
    if (sub_problem = validate_submodule_status(sub_out))
      warn "✗ #{sub_problem}"
      return 1
    end
    puts "✓ submodules (#{sub_out.lines.reject { |l| l.strip.empty? }.size}) synced"

    vp = resolve_vp_bin
    rc = run_system(vp, 'chain', 'check')
    return rc unless rc == 0

    puts '✓ vp chain check passed'
    0
  end

  def session_title_force_args(env = ENV)
    val = env['VP_SESSION_TITLE_FORCE'].to_s.strip.downcase
    %w[1 true yes on].include?(val) ? ['--force'] : []
  end

  def cmd_session_title_collect
    $stdout.sync = true
    vp = resolve_vp_bin
    st_out, st_err, st_rc = capture3_safe(vp, 'bokka', 'status', '--json')
    unless st_rc && st_rc.success?
      warn "✗ vp bokka status の実行に失敗しました: #{st_err.strip}"
      return st_rc ? st_rc.exitstatus || 1 : 1
    end
    begin
      report = JSON.parse(st_out)
    rescue JSON::ParserError => e
      warn "✗ vp bokka status の JSON 解析に失敗しました: #{e.message}"
      return 1
    end
    ok, summary = diagnose_bokka_status_for_title(report)
    if ok
      puts summary
    else
      warn summary
      return 1
    end

    args = [vp, 'lane', 'rename', '--auto', '--stage', 'collect'] + session_title_lane_args
    run_system(*args)
  end

  def cmd_session_title_infer
    $stdout.sync = true
    vp = resolve_vp_bin
    args = [vp, 'lane', 'rename', '--auto', '--stage', 'infer'] + session_title_lane_args + session_title_force_args
    out, err, st = capture3_safe(*args)
    print out unless out.empty?
    warn err unless err.strip.empty?
    return (st ? st.exitstatus || 1 : 1) unless st && st.success?

    candidate = parse_proposed_title_output(out)
    unless candidate
      warn '✗ 候補タイトルを抽出できませんでした'
      return 1
    end
    if (path = session_title_candidate_path)
      FileUtils.mkdir_p(File.dirname(path))
      File.write(path, "#{candidate}\n")
    end
    0
  end

  def cmd_session_title_apply
    $stdout.sync = true
    vp = resolve_vp_bin
    path = session_title_candidate_path
    candidate = if path && File.file?(path)
                  val = File.read(path).strip
                  FileUtils.rm_f(path)
                  val.empty? ? nil : val
                end
    args = [vp, 'lane', 'rename', '--auto', '--stage', 'apply'] + session_title_lane_args + session_title_force_args
    args += ['--proposed', candidate] if candidate
    run_system(*args)
  end

  # ── plugins:update（Chronista プラグインの Claude / Antigravity / Codex 横断更新） ──

  PLUGINS_MARKETPLACE = 'chronista-plugins'
  # argv にそのまま渡すので、フラグ（`-` 始まり）やパス区切りになり得る名前は捨てる。
  PLUGINS_VALID_NAME = /\A[a-z0-9][a-z0-9_-]*\z/.freeze
  PLUGINS_FALLBACK = %w[chronista-style vantage-point creo-memories team-bucciarati].freeze

  # marketplace.json の `plugins[].name`。読めない・空なら固定 4 件に倒す（calculation）。
  def plugins_target_names(marketplace_json_text)
    data = JSON.parse(marketplace_json_text.to_s)
    names = Array(data.is_a?(Hash) ? data['plugins'] : nil).map { |p| p.is_a?(Hash) ? p['name'] : nil }.compact.select { |n| PLUGINS_VALID_NAME.match?(n) }
    names.empty? ? PLUGINS_FALLBACK.dup : names
  rescue JSON::ParserError
    PLUGINS_FALLBACK.dup
  end

  # worktree の `local` scope だけが更新される罠を避けるため `--scope user` を明示する。
  # user scope に入っていない plugin は `update` が失敗するので、marketplace 一覧との共通部分だけを更新する。
  def plugins_claude_targets(names, installed_versions)
    names.select { |n| installed_versions.key?(n) }
  end

  def plugins_claude_update_commands(names)
    [['claude', 'plugin', 'marketplace', 'update', PLUGINS_MARKETPLACE]] +
      names.map { |n| ['claude', 'plugin', 'update', '--scope', 'user', "#{n}@#{PLUGINS_MARKETPLACE}"] }
  end

  def plugins_codex_commands(names)
    [['codex', 'plugin', 'marketplace', 'upgrade', PLUGINS_MARKETPLACE]] +
      names.map { |n| ['codex', 'plugin', 'add', "#{n}@#{PLUGINS_MARKETPLACE}"] }
  end

  def plugins_grok_commands
    [['grok', 'plugin', 'marketplace', 'upgrade', PLUGINS_MARKETPLACE]]
  end

  # installed_plugins.json から `@chronista-plugins` の user scope 版数だけを拾う。
  def plugins_claude_versions(installed)
    plugins = installed.is_a?(Hash) ? installed['plugins'] : nil
    return {} unless plugins.is_a?(Hash)

    suffix = "@#{PLUGINS_MARKETPLACE}"
    plugins.each_with_object({}) do |(key, entries), acc|
      next unless key.end_with?(suffix)

      user = Array(entries).find { |e| e.is_a?(Hash) && e['scope'] == 'user' }
      acc[key.delete_suffix(suffix)] = user['version'].to_s if user && user['version']
    end
  end

  def plugins_version_key(version)
    version.to_s.split('.').map { |part| part.to_i }
  end

  def plugins_latest_version(versions)
    versions.max_by { |v| plugins_version_key(v) }
  end

  def format_plugins_report(names, claude, agy, codex)
    rows = [['Plugin', 'Claude(user)', 'Antigravity', 'Codex']]
    names.each { |n| rows << [n, claude[n] || '-', agy[n] || '-', codex[n] || '-'] }
    widths = (0..3).map { |i| rows.map { |r| r[i].length }.max }
    lines = rows.map { |r| r.each_with_index.map { |c, i| c.ljust(widths[i]) }.join('  ').rstrip }
    lines << '更新を反映するには、各 agent の新しいセッションを再起動してください。'
    lines.join("\n") + "\n"
  end

  def command_available?(name, env = ENV)
    env['PATH'].to_s.split(File::PATH_SEPARATOR).any? do |dir|
      path = File.join(dir, name)
      File.file?(path) && File.executable?(path)
    end
  end

  def plugins_marketplace_json_path(home = ENV['HOME'])
    File.join(home.to_s, '.claude/plugins/marketplaces', PLUGINS_MARKETPLACE, '.claude-plugin/marketplace.json')
  end

  def plugins_read_targets(home = ENV['HOME'])
    path = plugins_marketplace_json_path(home)
    plugins_target_names(File.file?(path) ? File.read(path) : nil)
  end

  def read_json_file(path)
    File.file?(path) ? JSON.parse(File.read(path)) : nil
  rescue JSON::ParserError, SystemCallError
    nil
  end

  def plugins_agy_versions(names, home = ENV['HOME'])
    names.each_with_object({}) do |n, acc|
      base = File.join(home.to_s, '.gemini/config/plugins', n)
      manifest = read_json_file(File.join(base, '.claude-plugin/plugin.json')) || read_json_file(File.join(base, 'plugin.json'))
      acc[n] = manifest['version'].to_s if manifest.is_a?(Hash) && manifest['version']
    end
  end

  def plugins_codex_versions(names, home = ENV['HOME'])
    names.each_with_object({}) do |n, acc|
      dir = File.join(home.to_s, '.codex/plugins/cache', PLUGINS_MARKETPLACE, n)
      next unless File.directory?(dir)

      latest = plugins_latest_version(Dir.children(dir).select { |c| File.directory?(File.join(dir, c)) })
      acc[n] = latest if latest
    end
  end

  # 全コマンドを順に試し、失敗があっても残りを続け、失敗件数を返す（action）。
  def plugins_run_all(cmds)
    $stdout.sync = true
    failed = 0
    cmds.each do |cmd|
      puts "$ #{cmd.join(' ')}"
      rc = run_system(*cmd)
      next if rc == 0

      warn "✗ 失敗 (exit #{rc}): #{cmd.join(' ')}"
      failed += 1
    end
    failed
  end

  def plugins_step(cli, cmds)
    unless command_available?(cli)
      puts "skip: #{cli} CLI が PATH に無い"
      return 0
    end
    plugins_run_all(cmds).zero? ? 0 : 1
  end

  def cmd_plugins_claude
    all = plugins_read_targets
    installed = plugins_claude_versions(read_json_file(File.join(ENV['HOME'].to_s, '.claude/plugins/installed_plugins.json')))
    targets = plugins_claude_targets(all, installed)
    (all - targets).each { |n| puts "skip: #{n} は user scope に未インストール" }
    plugins_step('claude', plugins_claude_update_commands(targets))
  end

  def cmd_plugins_agy
    plugins_step('agy', [['agy', 'plugin', 'import', 'claude', '--force']])
  end

  def cmd_plugins_codex
    rc = plugins_step('codex', plugins_codex_commands(plugins_read_targets))
    if command_available?('grok')
      # grok の subcommand は実機未確認の best-effort。失敗は警告に留め、Phase を落とさない。
      warn '! grok の更新に失敗（best-effort のため続行）' unless plugins_run_all(plugins_grok_commands).zero?
    else
      puts 'skip: grok CLI が PATH に無い'
    end
    rc
  end

  def cmd_plugins_report
    names = plugins_read_targets
    claude = plugins_claude_versions(read_json_file(File.join(ENV['HOME'].to_s, '.claude/plugins/installed_plugins.json')))
    puts format_plugins_report(names, claude, plugins_agy_versions(names), plugins_codex_versions(names))
    0
  end

  def main(argv)
    case argv.first
    when 'flow-classify' then exit(cmd_flow_classify)
    when 'tidy-scan' then exit(cmd_tidy_scan)
    when 'tidy-apply' then exit(cmd_tidy_apply)
    when 'dev-gc-dry' then exit(cmd_dev_gc_dry)
    when 'dev-gc-collect' then exit(cmd_dev_gc_collect)
    when 'sync-ff' then exit(cmd_sync_ff)
    when 'sync-lanes-report' then exit(cmd_sync_lanes_report)
    when 'cargo-audit' then exit(cmd_cargo_audit)
    when 'workspace-sanity' then exit(cmd_workspace_sanity)
    when 'session-title-collect' then exit(cmd_session_title_collect)
    when 'session-title-infer' then exit(cmd_session_title_infer)
    when 'session-title-apply' then exit(cmd_session_title_apply)
    when 'plugins-claude' then exit(cmd_plugins_claude)
    when 'plugins-agy' then exit(cmd_plugins_agy)
    when 'plugins-codex' then exit(cmd_plugins_codex)
    when 'plugins-report' then exit(cmd_plugins_report)
    else
      warn '使い方: ruby scripts/chains/steps.rb <flow-classify|tidy-scan|tidy-apply|dev-gc-dry|dev-gc-collect|sync-ff|sync-lanes-report|cargo-audit|workspace-sanity|session-title-collect|session-title-infer|session-title-apply|plugins-claude|plugins-agy|plugins-codex|plugins-report>'
      exit(2)
    end
  end
end

ChainSteps.main(ARGV) if $PROGRAM_NAME == __FILE__
