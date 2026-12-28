# frozen_string_literal: true
# Memory: mem_1Ci64b55AYkoVgqnfJrdde
# `scripts/chains/steps.rb` の純粋判定（tidy / dev:gc / workspace-sanity / sync）と、
# 一時 git リポジトリ上での隔離実行検査。実機の daemon / target / repo には一切触れない。
require 'minitest/autorun'
require 'tmpdir'
require 'open3'
require 'json'

ENV['MISE_PROJECT_ROOT'] ||= File.expand_path('../../..', __dir__)
STEPS_PATH = File.join(ENV.fetch('MISE_PROJECT_ROOT'), 'scripts/chains/steps.rb')
load STEPS_PATH

class StandardChainsTest < Minitest::Test
  def test_system_ruby_syntax_compatibility
    return unless File.executable?('/usr/bin/ruby')

    out, err, st = Open3.capture3('/usr/bin/ruby', '-c', STEPS_PATH)
    assert st.success?, "macOS system ruby (2.6) でも構文エラーなく読めること: #{out} #{err}"
  end

  def test_tidy_reclaimable_counts_only_items_that_apply_actually_modifies
    clean_report = {
      'apply' => false,
      'warnings' => [],
      'repos' => [{
        'name' => 'vp',
        'root' => '/tmp/vp',
        'vp_dir' => {
          'entries' => [
            { 'name' => 'wing-files.kdl', 'kind' => 'legacy', 'files' => 1, 'bytes' => 10 },
            { 'name' => 'wt', 'kind' => 'protected', 'reason' => 'git', 'files' => 1, 'bytes' => 10 }
          ]
        },
        'prunable_worktrees' => { 'worktrees' => [] },
        'lanes' => {
          'held' => nil,
          'lanes' => [
            { 'name' => 'a', 'verdict' => 'keep', 'reason' => 'unmerged' },
            { 'name' => 'b', 'verdict' => 'ask_human', 'reason' => 'dirty' }
          ]
        },
        'sweep' => { 'status' => 'ok', 'data' => { 'candidates' => [], 'skipped' => [{ 'branch' => 'wip/b' }] } },
        'hygiene' => { 'status' => 'ok', 'data' => { 'summary' => { 'total' => 2 } } }
      }],
      'scratch' => { 'expired_files' => 0, 'expired_dirs' => 0, 'expired_bytes' => 0 }
    }
    assert_equal 0, ChainSteps.tidy_reclaimable_count(clean_report), 'legacy / protected / keep / ask_human / hygiene は回収対象ではない'

    with_clutter = JSON.parse(JSON.generate(clean_report))
    with_clutter['repos'][0]['vp_dir']['entries'] << { 'name' => 'junk.log', 'kind' => 'clutter', 'files' => 1, 'bytes' => 5 }
    assert_equal 1, ChainSteps.tidy_reclaimable_count(with_clutter)

    with_reclaim_lane = JSON.parse(JSON.generate(clean_report))
    with_reclaim_lane['repos'][0]['lanes']['lanes'] << { 'name' => 'merged', 'verdict' => 'reclaim', 'reason' => 'merged' }
    assert_equal 1, ChainSteps.tidy_reclaimable_count(with_reclaim_lane)

    # daemon 不達で保留中は lane と sweep の回収が行われないので 0 件
    held = JSON.parse(JSON.generate(with_reclaim_lane))
    held['repos'][0]['lanes']['held'] = 'daemon offline'
    held['warnings'] = ['daemon に繋がらないため lane の稼働状況が不明 — lane の回収と sweep の実行は保留']
    held['repos'][0]['sweep'] = { 'status' => 'ok', 'data' => { 'candidates' => [{ 'branch' => 'wip/old' }] } }
    assert_equal 0, ChainSteps.tidy_reclaimable_count(held)

    with_scratch = JSON.parse(JSON.generate(clean_report))
    with_scratch['scratch']['expired_files'] = 3
    assert_equal 3, ChainSteps.tidy_reclaimable_count(with_scratch)
  end

  def test_dev_gc_reclaimable_detects_incremental_and_nonzero_cargo_sweep
    refute ChainSteps.dev_gc_reclaimable?("> [i] target/ = 10 MB (DRY)\n> [i] DRY — 実行すると上記が消える\n")
    refute ChainSteps.dev_gc_reclaimable?("[INFO] Would clean: 0 B from \"/tmp/target\"\n")
    refute ChainSteps.dev_gc_reclaimable?("\e[32m[INFO]\e[0m Would clean: 0.00 KiB\n")

    assert ChainSteps.dev_gc_reclaimable?("\e[36m>\e[0m [kill] target/debug/incremental (120 MB)\n")
    assert ChainSteps.dev_gc_reclaimable?("> 💣 target/aarch64-apple-darwin/release/incremental (4 MB)\n")
    assert ChainSteps.dev_gc_reclaimable?("[INFO] Would clean: 12.34 GiB from \"/tmp/target\"\n")
  end

  def test_workspace_metadata_and_submodule_checks
    ok_meta = {
      'workspace_members' => ['p1', 'p2'],
      'packages' => [
        { 'id' => 'p1', 'name' => 'a', 'version' => '0.110.0', 'rust_version' => '1.100.1' },
        { 'id' => 'p2', 'name' => 'b', 'version' => '0.110.0', 'rust_version' => '1.100.1' }
      ]
    }
    assert_nil ChainSteps.validate_workspace_metadata(ok_meta, '1.100.1')

    drifted = JSON.parse(JSON.generate(ok_meta))
    drifted['packages'][1]['version'] = '0.109.0'
    assert_includes ChainSteps.validate_workspace_metadata(drifted, '1.100.1'), 'version'

    rust_drifted = JSON.parse(JSON.generate(ok_meta))
    rust_drifted['packages'][0]['rust_version'] = '1.99.0'
    assert_includes ChainSteps.validate_workspace_metadata(rust_drifted, '1.100.1'), 'rust-version'

    assert_nil ChainSteps.validate_submodule_status(" 726a3e26 vendor/agent-chat (heads/main)\n")
    assert_includes ChainSteps.validate_submodule_status("-726a3e26 vendor/agent-chat\n"), '未初期化'
    assert_includes ChainSteps.validate_submodule_status("+726a3e26 vendor/agent-chat (heads/main)\n"), '差分'
  end

  def test_sync_ff_and_lanes_report_on_isolated_git_repo
    Dir.mktmpdir do |dir|
      origin = File.join(dir, 'origin.git')
      clone = File.join(dir, 'repo')
      git(dir, 'init', '--bare', '-b', 'nightly', origin)
      git(dir, 'clone', origin, clone)
      git(clone, 'config', 'user.email', 'test@example.com')
      git(clone, 'config', 'user.name', 'Test')
      File.write(File.join(clone, '.gitignore'), ".vp/\n")
      File.write(File.join(clone, 'README.md'), "v1\n")
      git(clone, 'add', '.gitignore', 'README.md')
      git(clone, 'commit', '-m', 'init')
      git(clone, 'push', '-u', 'origin', 'nightly')

      # 別 clone から origin/nightly を 1 commit 進める
      pusher = File.join(dir, 'pusher')
      git(dir, 'clone', origin, pusher)
      git(pusher, 'config', 'user.email', 'test@example.com')
      git(pusher, 'config', 'user.name', 'Test')
      File.write(File.join(pusher, 'README.md'), "v2\n")
      git(pusher, 'add', 'README.md')
      git(pusher, 'commit', '-m', 'advance nightly')
      git(pusher, 'push', 'origin', 'nightly')

      git(clone, 'fetch', 'origin', 'nightly')

      # Sub-lane worktree を 1 本追加して独自の 1 commit を積む（ahead 1, behind 1）
      lane_dir = File.join(clone, '.vp/lanes/feat-x')
      git(clone, 'worktree', 'add', '-b', 'wip/feat-x', lane_dir, 'HEAD')
      File.write(File.join(lane_dir, 'feat.txt'), "x\n")
      git(lane_dir, 'add', 'feat.txt')
      git(lane_dir, 'commit', '-m', 'feat')

      # 1) dirty な nightly では ff-only を skip して exit 0
      File.write(File.join(clone, 'dirty.txt'), 'unsaved')
      out_dirty, st_dirty = run_step(clone, 'sync-ff')
      assert st_dirty.success?, out_dirty
      assert_includes out_dirty, 'skip ff-only'
      assert_equal "v1\n", File.read(File.join(clone, 'README.md'))

      # 2) clean な nightly では origin/nightly へ fast-forward
      File.delete(File.join(clone, 'dirty.txt'))
      out_ff, st_ff = run_step(clone, 'sync-ff')
      assert st_ff.success?, out_ff
      assert_equal "v2\n", File.read(File.join(clone, 'README.md'))

      # 3) 別ブランチ（lane worktree）では ff-only を skip して exit 0
      out_branch, st_branch = run_step(lane_dir, 'sync-ff')
      assert st_branch.success?, out_branch
      assert_includes out_branch, 'skip ff-only'

      # 4) lanes-report は各 worktree の ahead / behind を表示する
      out_rep, st_rep = run_step(clone, 'sync-lanes-report')
      assert st_rep.success?, out_rep
      assert_match(/nightly.*\+0\s*\/\s*-0/, out_rep)
      assert_match(/wip\/feat-x.*\+1\s*\/\s*-1/, out_rep)
    end
  end

  def test_missing_binaries_and_missing_audit_config_fail_cleanly_without_tracebacks
    Dir.mktmpdir do |dir|
      out_audit, st_audit = run_step(dir, 'cargo-audit')
      refute st_audit.success?
      assert_includes out_audit, '.cargo/audit.toml'
      refute_includes out_audit, 'Errno::'

      FileUtils.mkdir_p(File.join(dir, '.cargo'))
      File.write(File.join(dir, '.cargo/audit.toml'), "[advisories]\nignore = []\n")
      fake_cargo = File.join(dir, 'cargo')
      File.write(fake_cargo, "#!/bin/sh\nexit 101\n")
      File.chmod(0o755, fake_cargo)
      env = clean_git_env.merge('PATH' => "#{dir}:#{ENV['PATH']}")
      out_no_subcmd, st_no_subcmd = Open3.capture2e(env, RbConfig.ruby, STEPS_PATH, 'cargo-audit', chdir: dir)
      refute st_no_subcmd.success?
      assert_includes out_no_subcmd, 'cargo install cargo-audit --locked'

      out_no_vp, st_no_vp = Open3.capture2e(
        clean_git_env.merge('VP_BIN' => File.join(dir, 'no-such-vp')),
        RbConfig.ruby, STEPS_PATH, 'tidy-scan', chdir: dir
      )
      refute st_no_vp.success?
      refute_includes out_no_vp, 'Errno::ENOENT', "スタックトレースではなく明快なエラーで終わること: #{out_no_vp}"
    end
  end

  def test_session_title_lane_resolution_status_diagnosis_and_candidate_parsing
    assert_equal(
      'vantage-point/lead',
      ChainSteps.resolve_target_lane_address('/repos/vantage-point', 'vantage-point', {})
    )
    assert_equal(
      'vantage-point/lane/bokka-resident-title',
      ChainSteps.resolve_target_lane_address(
        '/repos/vantage-point/.vp/lanes/bokka-resident-title/crates',
        'vantage-point',
        {}
      )
    )
    assert_equal(
      'vp/lane/sub1',
      ChainSteps.resolve_target_lane_address('/any', 'vantage-point', { 'VP_REPO' => 'vp', 'VP_LANE' => 'sub1' })
    )
    assert_equal(
      'vp/lead',
      ChainSteps.resolve_target_lane_address('/any', 'vantage-point', { 'VP_REPO' => 'vp', 'VP_LANE' => 'lead' })
    )

    ok_flag, ok_msg = ChainSteps.diagnose_bokka_status_for_title(
      'probe' => {
        'endpoint' => 'http://127.0.0.1:39281',
        'ok' => true,
        'latency_ms' => 5,
        'models' => ['way-sft-plamo-3-8b-chat']
      }
    )
    assert ok_flag, ok_msg
    assert_includes ok_msg, 'way-sft-plamo-3-8b-chat'

    ng_flag, ng_msg = ChainSteps.diagnose_bokka_status_for_title(
      'probe' => { 'endpoint' => 'http://127.0.0.1:1234', 'ok' => false, 'error' => '接続できません' },
      'diagnosis' => ['vp bokka serve を実行してください']
    )
    refute ng_flag
    assert_includes ng_msg, 'vp bokka serve'

    # Embedding / mmproj のみでチャットモデルが載っていない場合や session-naming OFF は Phase 1 で弾く
    emb_only_ok, emb_only_msg = ChainSteps.diagnose_bokka_status_for_title(
      'probe' => {
        'endpoint' => 'http://127.0.0.1:1234',
        'ok' => true,
        'latency_ms' => 4,
        'models' => ['pfnet/plamo-embedding-1b', 'mmproj-plamo-3-8b']
      },
      'diagnosis' => ['推論先にチャットモデルが載っていません。PLaMo の chat / instruct を読み込んでください']
    )
    refute emb_only_ok, emb_only_msg
    assert_includes emb_only_msg, 'チャットモデル'

    role_off_ok, role_off_msg = ChainSteps.diagnose_bokka_status_for_title(
      'roles' => [{ 'id' => 'session-naming', 'enabled' => false, 'effective' => false }],
      'probe' => {
        'endpoint' => 'http://127.0.0.1:39281',
        'ok' => true,
        'latency_ms' => 3,
        'models' => ['way-sft-plamo-3-8b-chat']
      },
      'diagnosis' => ['「セッションの命名」が解除されています。任せるなら: vp bokka role session-naming on']
    )
    refute role_off_ok, role_off_msg
    assert_includes role_off_msg, 'session-naming'

    # クラウドの頭脳は常駐推論なしで命名できる。ローカルとは表示しない
    cloud_ok, cloud_msg = ChainSteps.diagnose_bokka_status_for_title(
      'roles' => [{ 'id' => 'session-naming', 'effective' => true, 'brain' => 'haiku' }],
      'probe' => { 'ok' => false, 'endpoint' => 'http://127.0.0.1:1234', 'models' => [] }
    )
    assert cloud_ok, cloud_msg
    assert_includes cloud_msg, '外部送信あり'
    assert_includes cloud_msg, 'haiku'
    refute_includes cloud_msg, 'ローカル推論先'
    cloud_off, = ChainSteps.diagnose_bokka_status_for_title(
      'roles' => [{ 'id' => 'session-naming', 'effective' => false, 'brain' => 'haiku' }]
    )
    refute cloud_off

    # `--lane` は VP_SESSION_TITLE_LANE 明示時のみ渡し、通常時は vp 側の Config 解決（vp repos rename 対応）に任せる
    assert_equal [], ChainSteps.session_title_lane_args({})
    assert_equal [], ChainSteps.session_title_lane_args({ 'VP_REPO' => 'custom-name', 'VP_LANE' => 'lead' })
    assert_equal ['--lane', 'custom-name/lane/sub1'], ChainSteps.session_title_lane_args({ 'VP_SESSION_TITLE_LANE' => 'custom-name/lane/sub1' })

    assert_equal(
      '常駐推論の統合',
      ChainSteps.parse_proposed_title_output("[vp lane rename --auto] vp/lead#1 候補: 常駐推論の統合（保存していません）\n")
    )
    assert_equal(
      '母語命名の検証',
      ChainSteps.parse_proposed_title_output("[vp lane rename --auto] vp/lead#1 → 母語命名の検証\n")
    )
    assert_nil ChainSteps.parse_proposed_title_output("no candidate line\n")

    # Phase 2 (infer) で候補行が抽出できなかった場合は exit 0 にせず失敗させる（Phase 3 の二重推論防止）
    Dir.mktmpdir do |dir|
      fake_vp = File.join(dir, 'fake-vp')
      File.write(fake_vp, "#!/bin/sh\necho 'unexpected output without candidate'\nexit 0\n")
      File.chmod(0o755, fake_vp)
      env = clean_git_env.merge(
        'VP_BIN' => fake_vp,
        'VP_CHAIN_STATE_DIR' => dir,
        'VP_CHAIN_RUN_ID' => 'run-test-01'
      )
      out_infer, st_infer = Open3.capture2e(env, RbConfig.ruby, STEPS_PATH, 'session-title-infer', chdir: dir)
      refute st_infer.success?, "候補を抽出できない場合は失敗すべき: #{out_infer}"
    end
  end

  private

  def clean_git_env
    %w[
      GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX
      GIT_CONFIG_PARAMETERS GIT_OBJECT_DIRECTORY GIT_COMMON_DIR
    ].to_h { |k| [k, nil] }
  end

  def git(chdir, *args)
    out, err, st = Open3.capture3(clean_git_env, 'git', *args, chdir: chdir)
    raise "git #{args.join(' ')} failed: #{err}\n#{out}" unless st.success?

    out
  end

  def run_step(chdir, *args)
    Open3.capture2e(clean_git_env, RbConfig.ruby, STEPS_PATH, *args, chdir: chdir)
  end
end
