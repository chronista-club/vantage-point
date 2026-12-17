#!/usr/bin/env ruby
# frozen_string_literal: true

# `vp chain init` が生成した tidy chain の補助ランナー（VP の scripts/chains/steps.rb の tidy 部分だけ）。
#
# - tidy-scan : `vp tidy --json`（dry-run）で回収対象を数え、1 件以上あれば exit 75（nostos の Reborn）で
#               「↻ Resume 待ち」に一時停止する。0 件なら止まらずに完了する
# - tidy-apply: Resume 承認（2 周目の scan が置く印）を確かめてから `vp tidy --apply` を実行する
#
# macOS 標準の /usr/bin/ruby でも読める構文に保つ。

require 'English'
require 'fileutils'
require 'json'
require 'open3'

module TidySteps
  REBORN_EXIT = 75
  VALID_RUN_ID = /\A[A-Za-z0-9_-]{1,64}\z/.freeze
  CLEAN_GIT_ENV = %w[
    GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX GIT_CONFIG_PARAMETERS
    GIT_OBJECT_DIRECTORY GIT_COMMON_DIR
  ].each_with_object({}) { |k, h| h[k] = nil }.freeze

  module_function

  # ── calculations ─────────────────────────────────────────────────────────

  def resolve_vp_bin(env = ENV)
    %w[VP_BIN VP_CHAIN_BIN].each do |key|
      val = env[key].to_s.strip
      return val unless val.empty?
    end
    'vp'
  end

  def chain_round(env = ENV)
    raw = env['VP_CHAIN_ROUND'].to_s.strip
    /\A\d+\z/.match?(raw) ? raw.to_i : 1
  end

  def approval_marker_path(env = ENV)
    state_dir = env['VP_CHAIN_STATE_DIR'].to_s.strip
    run_id = env['VP_CHAIN_RUN_ID'].to_s.strip
    return nil if state_dir.empty? || !VALID_RUN_ID.match?(run_id)

    File.join(state_dir, 'approved', "tidy-#{run_id}")
  end

  # `vp tidy --json` の結果から、`--apply` が実際に回収・退避・prune する件数を数える。
  def tidy_reclaimable_count(report)
    warnings = Array(report['warnings'])
    liveness_unknown = warnings.any? { |w| w.to_s.include?('lane の稼働状況が不明') }

    repo_total = Array(report['repos']).sum do |repo|
      clutter = Array(repo.dig('vp_dir', 'entries')).count { |e| e['kind'] == 'clutter' }
      prunable = Array(repo.dig('prunable_worktrees', 'worktrees')).size
      lanes_held = !repo.dig('lanes', 'held').nil? || liveness_unknown
      reclaim_lanes = lanes_held ? 0 : Array(repo.dig('lanes', 'lanes')).count { |l| l['verdict'] == 'reclaim' }
      sweep = if !lanes_held && repo.dig('sweep', 'status') == 'ok'
                Array(repo.dig('sweep', 'data', 'candidates')).size
              else
                0
              end
      clutter + prunable + reclaim_lanes + sweep
    end

    scratch = report['scratch'] || {}
    repo_total + scratch['expired_files'].to_i + scratch['expired_dirs'].to_i
  end

  # ── actions ──────────────────────────────────────────────────────────────

  def capture3_safe(*args, **opts)
    Open3.capture3(*args, **opts)
  rescue SystemCallError => e
    ['', e.message, nil]
  end

  def resolve_main_repo_name(cwd = Dir.pwd)
    out, _err, st = capture3_safe(CLEAN_GIT_ENV, 'git', 'rev-parse', '--git-common-dir', chdir: cwd)
    if st && st.success?
      common = File.expand_path(out.strip, cwd)
      return File.basename(File.dirname(common)) if File.basename(common) == '.git'
    end
    File.basename(File.expand_path(cwd))
  end

  def cmd_tidy_scan
    $stdout.sync = true
    marker = approval_marker_path
    round = chain_round
    if round >= 2
      if marker
        FileUtils.mkdir_p(File.dirname(marker))
        File.write(marker, "approved\n")
      end
      puts "✓ Resume 承認済み (round=#{round}) — 実行フェーズへ進みます"
      return 0
    end

    FileUtils.rm_f(marker) if marker
    out, err, st = capture3_safe(resolve_vp_bin, 'tidy', '--repo', resolve_main_repo_name, '--json')
    unless st && st.success?
      warn "✗ vp tidy の実行に失敗しました: #{err.strip}" unless err.strip.empty?
      return st ? st.exitstatus || 1 : 1
    end
    begin
      report = JSON.parse(out)
    rescue JSON::ParserError => e
      warn "✗ vp tidy の JSON 解析に失敗しました: #{e.message}"
      return 1
    end
    puts out
    count = tidy_reclaimable_count(report)
    if count.positive?
      puts "検出された回収対象: #{count} 件"
      puts '↻ ログを確認し、R-Peek の Resume（または vp chain resume）で実行へ進みます'
      REBORN_EXIT
    else
      puts '✓ 整理対象なし'
      0
    end
  end

  def cmd_tidy_apply
    $stdout.sync = true
    unless ENV['VP_CHAIN_RUN_ID'].to_s.strip.empty?
      marker = approval_marker_path
      unless marker
        warn '✗ VP_CHAIN_STATE_DIR または VP_CHAIN_RUN_ID が不正なため実行を拒否します'
        return 1
      end
      unless File.file?(marker)
        puts '✓ 前段で対象なしと確認済み — スキップします'
        return 0
      end
      FileUtils.rm_f(marker)
      begin
        Dir.rmdir(File.dirname(marker))
      rescue SystemCallError
        nil
      end
    end
    ok = system(resolve_vp_bin, 'tidy', '--repo', resolve_main_repo_name, '--apply')
    return 0 if ok

    ok.nil? ? 1 : ($CHILD_STATUS ? $CHILD_STATUS.exitstatus || 1 : 1)
  end

  def main(argv)
    case argv.first
    when 'tidy-scan' then exit(cmd_tidy_scan)
    when 'tidy-apply' then exit(cmd_tidy_apply)
    else
      warn '使い方: ruby tidy-steps.rb <tidy-scan|tidy-apply>'
      exit(2)
    end
  end
end

TidySteps.main(ARGV) if $PROGRAM_NAME == __FILE__
