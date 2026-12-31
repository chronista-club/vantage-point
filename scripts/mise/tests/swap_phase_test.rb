# frozen_string_literal: true
# `.mise/tasks/app/swap` の 4 段（--phase）と readiness・再起動予告の検査。task の定義だけを読み、何も実行しない
# （`main` は `$PROGRAM_NAME == __FILE__` の時だけ走る）。OS に触る口（VP.run / sh / try、wire、sleep）は全部差し替える。
require 'minitest/autorun'
require 'tmpdir'
require 'English'

ENV['MISE_PROJECT_ROOT'] ||= File.expand_path('../../..', __dir__)
load File.join(ENV.fetch('MISE_PROJECT_ROOT'), '.mise/tasks/app/swap')
# 安全柵: テストで差し替え忘れても本物の /Applications と GUI に触らない（with_stub が一時的に上書きする）
def replace_installed_app(*) = raise('テストから本物の /Applications を差し替えようとした')
def start_installed_app = raise('テストから本物の GUI を起こそうとした')
def restart_daemon_macos = raise('テストから本物の daemon を再起動しようとした')

# 本物の daemon に繋ぎに行かないよう、Net::HTTP.start をテストの間だけ差し替える口。
module Net
  class HTTP
    def self.stub_start(impl)
      original = method(:start)
      define_singleton_method(:start) { |*a, **kw, &b| impl.call(*a, **kw, &b) }
      yield
    ensure
      define_singleton_method(:start, original)
    end
  end
end

class SwapPhaseTest < Minitest::Test
  def setup
    @chain_run = ENV['VP_CHAIN_RUN_ID']
  end

  def teardown
    ENV['VP_CHAIN_RUN_ID'] = @chain_run
  end

  def test_phase_argument_is_parsed_strictly
    assert_nil parse_swap_phase([])
    assert_equal 'build', parse_swap_phase(['--phase', 'build'])
    assert_equal 'launch', parse_swap_phase(['--phase=launch'])
    [['--phase'], ['--phase', 'deploy'], ['build'], ['--phase', 'swap', 'extra']].each do |argv|
      assert_raises(ArgumentError, argv.inspect) { parse_swap_phase(argv) }
    end
  end

  def test_chain_phases_match_the_luau_definition
    luau = File.read(File.join(ENV.fetch('MISE_PROJECT_ROOT'), 'scripts/chains/app-swap.luau'))
    ids = luau.scan(/phase\("([a-z]+)",/).flatten
    assert_equal SWAP_PHASES, ids, 'app-swap.luau の phase と --phase の id は同じ並び'

    full_luau = File.read(File.join(ENV.fetch('MISE_PROJECT_ROOT'), 'scripts/chains/app-swap-full.luau'))
    full_ids = full_luau.scan(/phase\("([a-z]+)",/).flatten
    assert_equal SWAP_PHASES, full_ids, 'app-swap-full.luau の phase と --phase の id は同じ並び'
    assert_includes full_luau, 'VP_SWAP_RESTART_DAEMON = "1"'
  end

  def test_no_phase_runs_all_four_in_order_and_a_phase_runs_alone
    seen = []
    with_stub(:run_swap_phase, ->(p, r) { seen << [p, r] }) do
      swap_macos(true)
      swap_macos(false, phase: 'swap')
    end
    assert_equal SWAP_PHASES.map { |p| [p, true] } + [['swap', false]], seen
  end

  def test_restart_announce_reaches_each_lane_once_then_waits_30s
    events = []
    announce_restart(addresses: ['agent@vp/a', 'agent@other', 'agent@vp/a'],
                     send: ->(to, body) { events << [to, body] },
                     wait: ->(sec) { events << sec })
    assert_equal ['agent@vp/a', 'agent@other'], events[0..1].map(&:first)
    assert_includes events[0][1], '30 秒後'
    assert_equal 30, events.last
  end

  # 旧 swap_detached_test.rb の addresses の検査を移した（`vp repos list` の表示を読む）
  def test_lane_addresses_reads_running_repos_and_refuses_unknown_output
    lanes = '{"lanes":[{"address":{"repo":"other","name":"root"}},{"address":{"repo":"other","name":"sub1"}}]}'
    with_stub(:capture, ->(*args, **_) { args[1] == 'repos' ? "○ other [running]  /tmp/other\n" : lanes }) do
      assert_equal ['agent@other', 'agent@other/sub1'], lane_addresses
    end
    with_stub(:capture, ->(*) { "○ other  /tmp/other\n" }) { assert_empty lane_addresses }
    with_stub(:capture, ->(*) { "(登録 repo なし)\n" }) { assert_empty lane_addresses }
    with_stub(:capture, ->(*) { 'unrecognized output' }) { assert_raises(RuntimeError) { lane_addresses } }
    with_stub(:capture, ->(*) { 'broken [running]' }) { assert_raises(RuntimeError) { lane_addresses } }
  end

  def test_announce_failure_stops_the_swap_phase_before_anything_is_stopped
    ENV['VP_CHAIN_RUN_ID'] = '0000000000001-aaaaaaaa'
    Dir.mktmpdir do |dir|
      Dir.chdir(dir) do
        FileUtils.mkdir_p(File.join('target', 'dist', APP_BUNDLE))
        stopped = []
        with_stub(:announce_restart, -> { raise 'wire 不達' }) do
          with_vp_stub(try: ->(*a) { stopped << a }, sh: ->(*a) { stopped << a }) do
            assert_raises(RuntimeError) { swap_phase_swap(true) }
          end
        end
        assert_empty stopped, '予告できなければ GUI も止めない'
      end
    end
  end

  def test_manual_swap_does_not_announce_like_before
    ENV.delete('VP_CHAIN_RUN_ID')
    Dir.mktmpdir do |dir|
      Dir.chdir(dir) do
        FileUtils.mkdir_p(File.join('target', 'dist', APP_BUNDLE))
        announced = false
        with_stub(:announce_restart, -> { announced = true }) do
          with_stub(:restart_daemon_macos, -> {}) do
            with_stub(:replace_installed_app, ->(*) {}) do
              with_vp_stub(sh: ->(*) {}, try: ->(*) { true }) do
                with_stub(:sleep, ->(*) {}) { swap_phase_swap(true) }
              end
            end
          end
        end
        refute announced, '手で打った app:swap は予告しない（Chains の detached swap の中だけ）'
      end
    end
  end

  # swap の GUI 停止（フォールバックの pkill）が同じ bundle 内の daemon を巻き込まない回帰
  # （2026-12-16: VP_SWAP_RESTART_DAEMON=0 でも `pkill -f /Applications/VantagePoint.app` が
  # `Contents/MacOS/vp daemon` まで SIGTERM して launchd 再起動を起こした）。本物の /Applications には触らない。
  def test_swap_gui_stop_pattern_matches_vp_app_but_never_the_bundled_daemon
    cmds = []
    Dir.mktmpdir do |dir|
      Dir.chdir(dir) do
        FileUtils.mkdir_p(File.join('target', 'dist', APP_BUNDLE))
        with_stub(:replace_installed_app, ->(*) {}) do
          with_vp_stub(sh: ->(c) { cmds << c }, try: ->(*) { true }) do
            with_stub(:sleep, ->(*) {}) { swap_phase_swap(false) }
          end
        end
      end
    end
    kill = cmds.grep(/pkill/)
    assert_equal 1, kill.size, 'GUI 停止の pkill は 1 本'
    pattern = Shellwords.split(kill.first.sub(/\s*\|\|\s*true\s*\z/, ''))[2]
    re = Regexp.new(pattern)
    app = "#{INSTALLED_APP}/Contents/MacOS"
    assert_match re, "#{app}/vp-app", 'vp-app は止める対象'
    refute_match re, "#{app}/vp daemon --port 32000", '同じ bundle の daemon は対象にしない'
    refute_match re, "#{app}/vp daemon --port 32100"
    refute_match re, "#{app}/vp app start"
    refute_match re, "#{app}/vp mcp", '同じ bundle の vp は何であれ対象にしない'
  end

  def test_swap_gui_stop_kills_only_dummy_vp_app_in_the_same_bundle
    Dir.mktmpdir do |dir|
      app = File.join(dir, 'Fake.app')
      macos = File.join(app, 'Contents', 'MacOS')
      FileUtils.mkdir_p(macos)
      %w[vp-app vp].each { |n| File.symlink('/bin/sleep', File.join(macos, n)) }
      gui = spawn(File.join(macos, 'vp-app'), '60')
      daemon = spawn(File.join(macos, 'vp'), '60')
      begin
        sleep 0.3
        cmd = gui_stop_command(app)
        system(cmd)
        Process.wait(gui)
        assert_equal Signal.list['TERM'], $CHILD_STATUS.termsig, '偽 vp-app は SIGTERM で止まる'
        assert_nil Process.wait(daemon, Process::WNOHANG), '同じ bundle の偽 daemon は生きている'
      ensure
        [gui, daemon].each do |pid|
          Process.kill('KILL', pid)
          Process.wait(pid)
        rescue Errno::ESRCH, Errno::ECHILD
          nil
        end
      end
    end
  end

  def test_gui_is_brought_back_when_the_swap_fails_after_stopping_it
    Dir.mktmpdir do |dir|
      Dir.chdir(dir) do
        FileUtils.mkdir_p(File.join('target', 'dist', APP_BUNDLE))
        restarted = []
        with_stub(:start_installed_app, -> { restarted << :start }) do
          with_stub(:sleep, ->(*) {}) do
            # GUI を止めた後、差し替え（ditto）で失敗する。本物の /Applications には触らない
            with_stub(:replace_installed_app, ->(*) { raise 'ditto failed' }) do
              with_vp_stub(sh: ->(*) {}, try: ->(*) { true }) do
                assert_raises(RuntimeError) { swap_phase_swap(false) }
              end
            end
          end
        end
        assert_equal [:start], restarted, '止めた後の失敗は GUI を戻してから失敗にする'
      end
    end
  end

  def test_readiness_timeout_fails_only_inside_a_chain_run
    define_singleton_method(:app_log_path) { '/nonexistent/swap-phase-test.log' }
    ENV.delete('VP_CHAIN_RUN_ID')
    refused = ->(*) { raise Errno::ECONNREFUSED }
    with_vp_stub do
      Net::HTTP.stub_start(refused) do
        assert_equal false, wait_app_ready(0, timeout: -1)
        assert_equal false, wait_daemon_ready(timeout: -1)
        ENV['VP_CHAIN_RUN_ID'] = '0000000000001-aaaaaaaa'
        assert_raises(RuntimeError) { wait_app_ready(0, timeout: -1) }
        assert_raises(RuntimeError) { wait_daemon_ready(timeout: -1) }
      end
    end
  ensure
    singleton_class.send(:remove_method, :app_log_path)
  end

  def test_app_log_path_points_to_chronista_log_file
    assert_equal VP.chronista_log_file('vp-app'), app_log_path
    assert_match(%r{vp-app(-[^/]+)?\.kdl\.log\z}, app_log_path)
  end

  def test_wait_app_ready_accepts_gpui_and_legacy_bundle_markers_after_base
    ENV.delete('VP_CHAIN_RUN_ID')
    Dir.mktmpdir do |dir|
      log = File.join(dir, 'vp-app.kdl.log')
      define_singleton_method(:app_log_path) { log }
      with_vp_stub do
        File.write(log, "info \"[vp-gpui] ready\"\n")
        base = File.size(log)
        assert_equal false, wait_app_ready(base, timeout: -1), 'base より前の ready 行は無視する'
        File.open(log, 'a') { |f| f.puts('info "[vp-gpui] ready"') }
        assert_equal true, wait_app_ready(base, timeout: 1)
        base2 = File.size(log)
        File.open(log, 'a') { |f| f.puts('info "[vp-bundle] ready"') }
        assert_equal true, wait_app_ready(base2, timeout: 1)

        # ローテーションで縮小・置換された場合も先頭から ready を検知する
        File.write(log, "info \"[vp-gpui] ready\"\n")
        assert_equal true, wait_app_ready({ size: 10_485_761, ino: File.stat(log).ino }, timeout: 1)
        assert_equal true, wait_app_ready({ size: 0, ino: File.stat(log).ino + 1 }, timeout: 1)

        # 同一 inode で縮小観測した後に再伸長しても、基点が復活せず ready を検知する
        File.write(log, "info \"booting\"\n")
        ino = File.stat(log).ino
        polls = 0
        with_stub(:sleep, lambda do |*|
          polls += 1
          File.open(log, 'a') { |f| f.puts("info \"#{'x' * 120} [vp-gpui] ready\"") } if polls == 1
        end) do
          assert_equal true, wait_app_ready({ size: 100, ino: ino }, timeout: 1)
        end
      end
    ensure
      singleton_class.send(:remove_method, :app_log_path)
    end
  end

  def test_release_mac_info_plist_declares_gpui_principal_class
    release_mac = File.read(File.join(ENV.fetch('MISE_PROJECT_ROOT'), '.mise/tasks/release/mac'))
    assert_includes release_mac, '<key>NSPrincipalClass</key><string>GPUIApplication</string>'
  end

  private

  # top-level（Object の private）に定義された task の関数を、このテストの間だけ差し替える。
  def with_stub(name, replacement)
    original = Object.instance_method(name)
    Object.send(:define_method, name) { |*args, **kw| kw.empty? ? replacement.call(*args) : replacement.call(*args, **kw) }
    yield
  ensure
    Object.send(:define_method, name, original)
  end

  # VP の副作用の口を差し替える（log は黙らせる）。
  def with_vp_stub(**overrides)
    names = %i[log run sh try vp_bin] | overrides.keys
    originals = names.to_h { |n| [n, VP.method(n)] }
    defaults = { log: ->(*) {}, run: ->(*) { raise 'VP.run を呼んだ' }, sh: ->(*) { raise 'VP.sh を呼んだ' },
                 try: ->(*) { false }, vp_bin: -> {} }
    names.each do |n|
      impl = overrides.fetch(n, defaults[n])
      VP.define_singleton_method(n) { |*a, **_kw| impl.call(*a) }
    end
    yield
  ensure
    originals.each { |n, m| VP.define_singleton_method(n, m) }
  end
end
