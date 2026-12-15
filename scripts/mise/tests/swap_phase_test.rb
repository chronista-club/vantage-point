# frozen_string_literal: true
# `.mise/tasks/app/swap` の 4 段（--phase）と readiness・再起動予告の検査。task の定義だけを読み、何も実行しない
# （`main` は `$PROGRAM_NAME == __FILE__` の時だけ走る）。OS に触る口（VP.run / sh / try、wire、sleep）は全部差し替える。
require 'minitest/autorun'
require 'tmpdir'

ENV['MISE_PROJECT_ROOT'] ||= File.expand_path('../../..', __dir__)
load File.join(ENV.fetch('MISE_PROJECT_ROOT'), '.mise/tasks/app/swap')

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

  def test_announce_failure_stops_the_swap_phase_before_anything_is_stopped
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

  def test_readiness_timeout_fails_only_inside_a_chain_run
    define_singleton_method(:app_log_path) { '/nonexistent/swap-phase-test.log' }
    ENV.delete('VP_CHAIN_RUN_ID')
    with_vp_stub do
      assert_equal false, wait_app_ready(0, timeout: -1)
      ENV['VP_CHAIN_RUN_ID'] = '0000000000001-aaaaaaaa'
      assert_raises(RuntimeError) { wait_app_ready(0, timeout: -1) }
    end
  ensure
    singleton_class.send(:remove_method, :app_log_path)
  end

  def test_wait_app_ready_accepts_gpui_and_legacy_bundle_markers_after_base
    ENV.delete('VP_CHAIN_RUN_ID')
    Dir.mktmpdir do |dir|
      log = File.join(dir, 'app.kdl.log')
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
