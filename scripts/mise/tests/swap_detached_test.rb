# task: mem_1Cg5ZMy8oPgcvmM1oq8X5W
require 'minitest/autorun'
require 'tmpdir'
require 'json'
require 'rbconfig'
# Scoped replacements keep every OS mutation inside the test sandbox.
module ScopedStub
  def stub(name, replacement)
    original = method(name)
    singleton_class.define_method(name) { |*args, **kwargs| replacement.respond_to?(:call) ? replacement.call(*args, **kwargs) : replacement }
    yield
  ensure
    singleton_class.define_method(name, original)
  end
end

lib = File.expand_path('../swap_detached.rb', __dir__)
require lib if File.file?(lib)
[SwapDetached, File, FileUtils].each { |target| target.extend(ScopedStub) }

class SwapDetachedTest < Minitest::Test
  def test_submit_is_one_shot_sanitized_and_locked
    assert defined?(SwapDetached), 'detached 受付が必要'
    Dir.mktmpdir do |dir|
      submitted = []
      env = {'HOME'=>Dir.home, 'VP_LANE'=>'swap-detached', 'VP_REPO'=>'vantage-point', 'VP_SESSION_KEY'=>'42', 'VP_SWAP_RESTART_DAEMON'=>'1'}
      job = SwapDetached.submit(root: Dir.pwd, env: env, state: dir, launch: ->(plist) { submitted << File.read(plist); true })
      assert_equal 1, submitted.size
      assert_includes submitted.first, '<key>RunAtLoad</key><true/>'
      assert_includes submitted.first, '<key>KeepAlive</key><false/>'
      assert_includes submitted.first, '<key>AbandonProcessGroup</key><true/>'
      refute_includes submitted.first, 'VP_SESSION_KEY'
      assert_equal 'agent@vantage-point/swap-detached', job.fetch('to')
      assert job.fetch('log').start_with?(dir)
      assert_raises(RuntimeError) { SwapDetached.submit(root: Dir.pwd, env: env, state: dir, launch: ->(_) { flunk '二重登録' }, status: ->(_) { :running }) }
    end
  end

  def test_failed_registration_releases_lock
    assert defined?(SwapDetached), 'detached 受付が必要'
    Dir.mktmpdir do |dir|
      assert_raises(RuntimeError) { SwapDetached.submit(root: Dir.pwd, env: {}, state: dir, launch: ->(_) { false }) }
      refute File.exist?(File.join(dir, 'active.lock'))
    end
  end

  def test_warning_is_sent_to_all_lanes_before_waiting
    assert defined?(SwapDetached), '予告の配信が必要'
    events = []
    job = {'to'=>'agent@vp/a'}
    SwapDetached.announce(job, addresses: ['agent@vp/a', 'agent@other', 'agent@vp/a'], send: ->(to, body) { events << [to, body] }, wait: ->(seconds) { events << seconds })
    assert_equal ['agent@vp/a', 'agent@other'], events[0..1].map(&:first)
    assert_includes events[0][1], '30 秒後'
    assert_equal 30, events.last
  end
end

# task 定義だけを隔離して読む。末尾の OS dispatch は実行しない。
class SwapReadinessTest < Minitest::Test
  def setup
    ENV['MISE_PROJECT_ROOT'] = File.expand_path('../../..', __dir__)
    task = File.read(File.join(ENV['MISE_PROJECT_ROOT'], '.mise/tasks/app/swap'))
    dispatch = "VP.windows? ? swap_windows(RESTART_DAEMON) : swap_macos(RESTART_DAEMON)\n"
    raise 'task の入口が変更されています。安全な loader を更新してください' unless task.end_with?(dispatch)
    definitions = Module.new
    definitions.module_eval(task.delete_suffix(dispatch), 'swap-task-definitions')
    # system 操作は一切許さない。予告が外れた場合も本物を再起動せず検出する。
    vp = Module.new do
      def self.log(*) = nil
      def self.icon(*) = ''
      def self.launch_agent_loaded? = true
      def self.run(*) = raise('restart attempted')
    end
    vp.const_set(:LAUNCH_AGENT_LABEL, 'test-only')
    definitions.const_set(:VP, vp)
    net = Module.new
    http = Class.new do
      def self.start(*) = raise(Errno::ECONNREFUSED)
    end
    net.const_set(:HTTP, http)
    definitions.const_set(:Net, net)
    @swap = Object.new.extend(definitions)
    @previous_job = ENV['VP_SWAP_JOB']
  end

  def teardown
    ENV['VP_SWAP_JOB'] = @previous_job
  end

  def test_detached_readiness_timeout_fails_instead_of_reporting_success
    ENV['VP_SWAP_JOB'] = '/test/job.json'
    @swap.define_singleton_method(:app_log_path) { '/nonexistent/swap-test.log' }
    assert_raises(RuntimeError) { @swap.wait_app_ready(0, timeout: -1) }
  end

  def test_detached_daemon_timeout_fails
    ENV['VP_SWAP_JOB'] = '/test/job.json'
    assert_raises(RuntimeError) { @swap.wait_daemon_ready(timeout: -1) }
  end

  def test_direct_swap_keeps_existing_warning_behavior
    ENV.delete('VP_SWAP_JOB')
    @swap.define_singleton_method(:app_log_path) { '/nonexistent/swap-test.log' }
    assert_equal false, @swap.wait_app_ready(0, timeout: -1)
  end

  def test_wait_app_ready_accepts_gpui_and_legacy_bundle_markers_after_base
    ENV.delete('VP_SWAP_JOB')
    Dir.mktmpdir do |dir|
      log = File.join(dir, 'app.kdl.log')
      @swap.define_singleton_method(:app_log_path) { log }

      File.write(log, "info ts=\"2026-12-11T00:00:00.000Z\" target=\"vp_app::app\" \"[vp-gpui] ready\"\n")
      base = File.size(log)
      assert_equal false, @swap.wait_app_ready(base, timeout: -1), 'base より前の ready 行は無視する'

      File.open(log, 'a') { |f| f.puts('info ts="2026-12-11T00:00:01.000Z" target="vp_app::app" "[vp-gpui] ready"') }
      assert_equal true, @swap.wait_app_ready(base, timeout: 1)

      base2 = File.size(log)
      File.open(log, 'a') { |f| f.puts('info ts="2026-12-11T00:00:02.000Z" target="webview" "[vp-bundle] ready"') }
      assert_equal true, @swap.wait_app_ready(base2, timeout: 1)
    end
  end

  def test_release_mac_info_plist_declares_gpui_principal_class
    release_mac = File.read(File.join(ENV['MISE_PROJECT_ROOT'], '.mise/tasks/release/mac'))
    assert_includes release_mac, '<key>NSPrincipalClass</key><string>GPUIApplication</string>'
  end

  def test_notice_failure_stops_before_any_restart
    ENV['VP_SWAP_JOB'] = '/nonexistent/swap-test.json'
    events = sandbox_swap
    File.stub(:directory?, true) do
      FileUtils.stub(:rm_rf, ->(_) { events << :replace }) do
        assert_raises(Errno::ENOENT) { @swap.swap_macos(true) }
      end
    end
    assert_equal [:build], events
  end
end

class SwapDetachedTest
  def test_wire_uses_command_for_result_and_event_for_pre_restart_announce
    args = nil
    SwapDetached.stub(:capture, ->(*a) { args = a }) { SwapDetached.send_wire('agent@vp', 'test') }
    assert_equal 'command', args[args.index('--category') + 1]

    announce_calls = []
    SwapDetached.stub(:capture, ->(*a) { announce_calls << a }) do
      SwapDetached.announce(
        {'to' => 'agent@vp'},
        addresses: ['agent@vp', 'agent@creo-memories/sub1', 'agent@vp'],
        wait: ->(_) {}
      )
    end
    # 重複宛先は 1 回だけ送られ、予告はターン強制起床・再起動後の重複再掲示を起こさない event category を使う
    assert_equal 2, announce_calls.size
    announce_calls.each do |call|
      assert_equal 'event', call[call.index('--category') + 1], '再起動予告は event で送る（command だと強制起床 + 再起動後の未ack再掲示になる）'
    end
  end

  def test_plist_and_tmpdir
    Dir.mktmpdir do |dir|
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {'TMPDIR'=>'/tmp/a b'}, launch: ->(_) { true })
      assert system('/usr/bin/plutil', '-lint', job['plist'], out: File::NULL)
      assert_includes File.read(job['plist']), 'TMPDIR=/tmp/a b'
      assert_equal job['label'], JSON.parse(File.read(File.join(job['lock'], 'owner.json')))['label']
    end
  end

  def test_stale_owner_reclaimed_but_running_and_unknown_rejected
    [:absent, :exited, :running, :unknown].each do |state|
      Dir.mktmpdir do |dir|
        old = SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true })
        calls = []
        submit = -> { SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true },
          status: ->(label) { assert_equal old['label'], label; state },
          unload: ->(label) { calls << label; true }) }
        if [:absent, :exited].include?(state)
          refute_equal old['label'], submit.call['label']
          assert_equal(state == :exited ? [old['label']] : [], calls)
        else
          assert_raises(RuntimeError, &submit)
        end
      end
    end
  end

  def test_worker_bootout_even_if_result_write_fails
    Dir.mktmpdir do |dir|
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true }, command: ['false'])
      calls = []
      previous = ENV.to_h
      SwapDetached.stub(:capture, 'test') do
        SwapDetached.stub(:system, ->(*args) { calls << args; false }) do
          File.stub(:write, ->(*) { raise IOError, 'disk full' }) do
            SwapDetached.work(job['config'])
          end
        end
      end
      refute File.exist?(job['lock'])
      assert_equal ['/bin/launchctl', 'bootout', "gui/#{Process.uid}/#{job['label']}"], calls.last
    ensure
      ENV.replace(previous) if previous
    end
  end

  def test_nonselected_running_repo_and_empty_list
    SwapDetached.stub(:capture, ->(*args, **_) { args[1] == 'repos' ? "○ other [running]  /tmp/other\n" : '{"lanes":[{"address":{"repo":"other","name":"root"}}]}' }) do
      assert_equal ['agent@other'], SwapDetached.addresses
    end
    SwapDetached.stub(:capture, "○ other  /tmp/other\n") { assert_empty SwapDetached.addresses }
    SwapDetached.stub(:capture, "(登録 repo なし)\n") { assert_empty SwapDetached.addresses }
    SwapDetached.stub(:capture, 'unrecognized output') { assert_raises(RuntimeError) { SwapDetached.addresses } }
    SwapDetached.stub(:capture, 'broken [running]') { assert_raises(RuntimeError) { SwapDetached.addresses } }
  end
end

class SwapReadinessTest
  def sandbox_swap
    events = []
    vp = @swap.method(:swap_macos).owner.const_get(:VP)
    vp.define_singleton_method(:sh) { |cmd| events << (cmd.include?('release:mac') ? :build : :shell) }
    vp.define_singleton_method(:vp_bin) { '/fake/vp' }
    vp.define_singleton_method(:try) { |*_| events << :stop }
    vp.define_singleton_method(:run) { |*_| events << :start }
    @swap.define_singleton_method(:sleep) { |_| }
    @swap.define_singleton_method(:app_log_pos) { 0 }
    @swap.define_singleton_method(:wait_app_ready) { |_| }
    @swap.define_singleton_method(:swap_epilogue) { |_| }
    @swap.define_singleton_method(:brew_restore_hint) { |_| }
    # File/OS mutations must be stubbed by the calling test.
    events
  end

  def test_notice_then_stop_and_failure_restores_app
    assert_recovery_after_failure(RuntimeError.new('readiness failed'))
  end

  def test_command_exit_restores_app
    assert_recovery_after_failure(SystemExit.new(7, 'command failed'))
  end

  def assert_recovery_after_failure(failure)
    events = sandbox_swap
    @swap.define_singleton_method(:restart_daemon_macos) { events << :restart; raise failure }
    File.stub(:directory?, true) do
      File.stub(:executable?, true) do
        FileUtils.stub(:rm_rf, ->(_) { events << :replace }) do
          SwapDetached.stub(:before_restart, -> { events << :notice }) do
            error = assert_raises(failure.class) { @swap.swap_macos(true) }
            assert_same failure, error
          end
        end
      end
    end
    assert_operator events.index(:build), :<, events.index(:notice)
    assert_operator events.index(:notice), :<, events.index(:stop)
    assert_equal :start, events.last
  end
end

class SwapDetachedTest
  def test_launchd_state_classification
    cases = [
      ["state = not running\nlast exit code = 7\n", '', 0, :exited],
      ["state = not running\nlast terminating signal = Killed: 9\n", '', 0, :exited],
      ["state = running\npid = 123\n", '', 0, :running],
      ["state = spawn scheduled\n", '', 0, :unknown],
      ['', 'Could not find service "test" in domain for user gui: 501', 113, :absent],
      ['', 'permission denied', 1, :unknown]
    ]
    Open3.extend(ScopedStub)
    cases.each do |out, err, code, expected|
      status = Struct.new(:exitstatus) { def success? = exitstatus == 0 }.new(code)
      Open3.stub(:capture3, [out, err, status]) { assert_equal expected, SwapDetached.job_status('test') }
    end
  end

  def test_worker_success_and_failure_results_and_cleanup
    [true, false].each do |ok|
      Dir.mktmpdir do |dir|
        job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true }, command: ['dummy'])
        calls = []
        previous = ENV.to_h
        SwapDetached.stub(:capture, 'test') do
          SwapDetached.stub(:system, ->(*args) { calls << args; ok }) { SwapDetached.work(job['config']) }
        end
        assert_equal ok, JSON.parse(File.read("#{job['config']}.result"))['success']
        refute File.exist?(job['lock'])
        assert_equal 'bootout', calls.last[1]
      ensure
        ENV.replace(previous) if previous
      end
    end
  end
end

class SwapDetachedTest
  %w[cli open recovery_cli recovery_open].each do |route|
    define_method("test_long_lived_gui_does_not_block_next_submit_#{route}") do
      Dir.mktmpdir do |dir|
        # 実 worker と swap task を使い、破壊的な OS 操作だけを置き換える。
        # GUI 相当の子は `vp app start` 同様に fork し、job 終了後も生存する。
        probe = File.join(dir, 'swap_probe.rb')
        pid_path = File.join(dir, 'gui.pid')
        File.write(probe, <<~'RUBY')
          require 'rbconfig'
          root, route, pid_path = ARGV
          ENV['MISE_PROJECT_ROOT'] = root
          task = File.read(File.join(root, '.mise/tasks/app/swap'))
          dispatch = "VP.windows? ? swap_windows(RESTART_DAEMON) : swap_macos(RESTART_DAEMON)\n"
          raise 'unsafe task loader' unless task.end_with?(dispatch)
          definitions = Module.new
          definitions.module_eval(task.delete_suffix(dispatch), 'swap-task-definitions')
          swap = Object.new.extend(definitions)
          gui = 'pid = fork { sleep 60 }; File.write(ARGV.fetch(0), pid)'
          run = VP.method(:run)
          vp = Module.new
          vp.define_singleton_method(:run) do |*args, **opts|
            raise "unexpected command: #{args}" unless args == ['/Applications/VantagePoint.app/Contents/MacOS/vp', 'app', 'start'] || args == ['open', '/Applications/VantagePoint.app']
            run.call(RbConfig.ruby, '-e', gui, pid_path, **opts)
          end
          vp.define_singleton_method(:sh) do |cmd|
            if cmd.start_with?('open ')
              run.call(RbConfig.ruby, '-e', gui, pid_path)
            elsif cmd.start_with?('codesign ') && route.start_with?('recovery_')
              raise 'simulated post-stop failure'
            elsif !['VP_RELEASE_DRY=1 ', 'pkill ', 'ditto ', 'codesign '].any? { |prefix| cmd.start_with?(prefix) }
              raise "unexpected shell command: #{cmd}"
            end
          end
          vp.define_singleton_method(:vp_bin) { nil }
          vp.define_singleton_method(:log) { |*_| }
          vp.define_singleton_method(:icon) { |_| '' }
          definitions.const_set(:VP, vp)
          File.define_singleton_method(:directory?) { |_| true }
          File.define_singleton_method(:executable?) { |_| route.end_with?('cli') }
          FileUtils.define_singleton_method(:rm_rf) { |_| }
          swap.define_singleton_method(:sleep) { |_| }
          swap.define_singleton_method(:app_log_pos) { 0 }
          swap.define_singleton_method(:wait_app_ready) { |_| }
          swap.define_singleton_method(:brew_restore_hint) { |_| }
          swap.swap_macos(false)
        RUBY
        job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true },
          command: [RbConfig.ruby, probe, Dir.pwd, route, pid_path])
        worker = fork do
          SwapDetached.stub(:bootout, true) { SwapDetached.work(job['config']) }
          exit! 0
        end
        Process.wait(worker)
        assert_predicate $?, :success?
        assert_equal !route.start_with?('recovery_'), JSON.parse(File.read("#{job['config']}.result"))['success']
        gui_pid = Integer(File.read(pid_path))
        Process.kill(0, gui_pid)
        begin
          next_job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true })
        rescue RuntimeError => e
          flunk "GUI still holds worker.lock after #{route}: #{e.message}"
        end
        refute_equal job['label'], next_job['label']
      ensure
        if File.file?(pid_path)
          begin
            Process.kill('KILL', Integer(File.read(pid_path)))
          rescue Errno::ESRCH
            # 先に終了した模擬 GUI は回収不要。
          end
        end
      end
    end
  end

  def test_orphan_command_lease_prevents_reclaim
    Dir.mktmpdir do |dir|
      SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, launch: ->(_) { true })
      File.open(File.join(dir, 'worker.lock'), File::RDWR | File::CREAT, 0o600) do |lease|
        lease.flock(File::LOCK_EX)
        assert_raises(RuntimeError) do
          SwapDetached.submit(root: Dir.pwd, state: dir, env: {}, status: ->(_) { :exited },
            unload: ->(_) { true }, launch: ->(_) { true })
        end
      end
    end
  end
end

class SwapDetachedTest
  def test_notification_and_lock_cleanup_failure_still_bootout
    Dir.mktmpdir do |dir|
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {'VP_REPO'=>'test'}, launch: ->(_) { true }, command: ['dummy'])
      previous = ENV.to_h
      calls = []
      SwapDetached.stub(:capture, 'test') do
        SwapDetached.stub(:system, ->(*args) { calls << args; true }) do
          SwapDetached.stub(:send_wire, ->(*) { raise 'notification failed' }) do
            FileUtils.stub(:remove_entry, ->(*) { raise 'cleanup failed' }) { SwapDetached.work(job['config']) }
          end
        end
      end
      assert JSON.parse(File.read("#{job['config']}.result"))['success']
      assert_equal 'bootout', calls.last[1]
      assert File.exist?(job['lock']), 'failed cleanup must remain reclaimable'
    ensure
      ENV.replace(previous) if previous
    end
  end
end

# Chains（design 98）への書き出し。受付時の VP_CHAIN_* は job の JSON に畳まれ、work が VP_* を消した後も
# 同じ run に 4 phase と結末を書けることを保証する。ruby は run の状態ファイルを触らず、`vp chain swap-*` を呼ぶだけ —
# ここでは呼び出し（引数・置き場・順番・失敗しても止まらないこと）を stub の vp で検証する。状態ファイルの中身・
# 冪等性・二重通知の防止は vp-chains（handoff / run_kdl）と vantage-point（commands::chain）の cargo test が持つ。
# 実物の vp で通しを見たい時は `VP_CHAIN_TEST_BIN=<vp の path> ruby scripts/mise/tests/swap_detached_test.rb`。
module ChainStub
  # 呼ばれた引数と VP_CHAIN_STATE_DIR を calls.jsonl に 1 行ずつ足す vp。隣に fail があれば非 0 で終わる。
  def self.create(dir)
    FileUtils.mkdir_p(dir)
    path = File.join(dir, 'vp')
    File.write(path, <<~STUB)
      #!#{RbConfig.ruby}
      require 'json'
      File.open(File.join(__dir__, 'calls.jsonl'), 'a') { |f| f.puts(JSON.generate('argv'=>ARGV, 'dir'=>ENV['VP_CHAIN_STATE_DIR'])) }
      exit(File.exist?(File.join(__dir__, 'fail')) ? 1 : 0)
    STUB
    File.chmod(0o755, path)
    path
  end

  def self.calls(bin)
    log = File.join(File.dirname(bin), 'calls.jsonl')
    File.file?(log) ? File.readlines(log).map { |l| JSON.parse(l) } : []
  end
end

# VP_CHAIN_BIN を渡さないテストも、本物の vp（/Applications 等）を呼ばないように既定を stub にする。
DEFAULT_CHAIN_STUB = ChainStub.create(Dir.mktmpdir('swap-chain-stub'))
SwapDetached.singleton_class.prepend(Module.new do
  def chain_bin(env, root) = env['VP_CHAIN_BIN'] || DEFAULT_CHAIN_STUB
end)

class SwapChainProgressTest < Minitest::Test
  def subs(bin) = ChainStub.calls(bin).map { |c| c['argv'][1] }

  def test_adopts_chain_run_id_and_survives_vp_env_scrub
    Dir.mktmpdir do |dir|
      chains = File.join(dir, 'chains')
      bin = ChainStub.create(File.join(dir, 'bin'))
      env = {'VP_CHAIN_RUN_ID'=>'0001-abc', 'VP_CHAIN_STATE_DIR'=>chains, 'VP_LANE'=>'x', 'VP_CHAIN_BIN'=>bin}
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: env, launch: ->(_) { true })
      assert_equal({'dir'=>chains, 'run_id'=>'0001-abc', 'adopted'=>true, 'bin'=>bin}, job['chain'])
      assert_equal job['chain'], JSON.parse(File.read(job['config']))['chain'], 'work が読む config に畳む'

      handoff = ChainStub.calls(bin).fetch(0)
      assert_equal chains, handoff['dir']
      assert_equal ['chain', 'swap-handoff', '--run-id', '0001-abc', '--repo-root', Dir.pwd,
                    '--launchd-label', job['label'], '--log-path', job['log']], handoff['argv']

      # work と同じく VP_* を全部消しても、VP_SWAP_JOB の config から同じ run・同じ vp に書ける
      previous = ENV.to_h
      begin
        ENV.keys.grep(/\AVP_/).each { |key| ENV.delete(key) }
        ENV['VP_SWAP_JOB'] = job['config']
        refute ENV.key?('VP_CHAIN_RUN_ID')
        assert_nil SwapDetached.chain_progress(2)
        SwapDetached.chain_finish(job, false, 'readiness timeout')
        SwapDetached.chain_finish(job, true, nil)
      ensure
        ENV.replace(previous)
      end
      calls = ChainStub.calls(bin)
      assert_equal ['chain', 'swap-phase', '--run-id', '0001-abc', '--index', '2'], calls[1]['argv']
      assert_equal ['chain', 'swap-finish', '--run-id', '0001-abc', '--error', 'readiness timeout'], calls[2]['argv']
      assert_equal ['chain', 'swap-finish', '--run-id', '0001-abc', '--succeeded'], calls[3]['argv']
      assert calls.all? { |c| c['dir'] == chains }, '置き場は毎回 VP_CHAIN_STATE_DIR で渡す'
      refute Dir.exist?(File.join(chains, 'runs')), 'ruby は状態ファイルを書かない'
    end
  end

  def test_cli_submit_creates_swap_run_and_invalid_run_id_falls_back
    Dir.mktmpdir do |dir|
      bin = ChainStub.create(File.join(dir, 'bin'))
      ['', '../escape'].each do |given|
        env = {'VP_CHAIN_BIN'=>bin}
        env['VP_CHAIN_RUN_ID'] = given unless given.empty?
        job = SwapDetached.submit(root: Dir.pwd, state: File.join(dir, given.empty? ? 'a' : 'b'), env: env, launch: ->(_) { true })
        id = job.dig('chain', 'run_id')
        assert_match(/\Aswap-\d{8}-\d{6}-\h{8}\z/, id)
        refute job.dig('chain', 'adopted')
        assert_equal File.join(dir, given.empty? ? 'a' : 'b', 'chains'), job.dig('chain', 'dir'), 'sandbox の state の中に置く'
        last = ChainStub.calls(bin).last['argv']
        assert_equal ['swap-handoff', '--run-id', id], last[1, 3]
        refute_includes last, '--worker-pid', 'job の ruby が起きるまで pid は無い（Chains は launchd を見て待つ）'
      end
    end
  end

  def test_progress_is_noop_without_detached_job_and_failure_does_not_raise
    previous = ENV['VP_SWAP_JOB']
    ENV.delete('VP_SWAP_JOB')
    assert_nil SwapDetached.chain_progress(1)
    ENV['VP_SWAP_JOB'] = '/nonexistent/job.json'
    assert_nil SwapDetached.chain_progress(1)
    Dir.mktmpdir do |dir|
      bin = ChainStub.create(dir)
      File.write(File.join(dir, 'fail'), '')
      job = {'root'=>'/r', 'label'=>'l', 'log'=>'/l', 'chain'=>{'dir'=>dir, 'run_id'=>'x', 'bin'=>bin}}
      # vp が失敗しても、vp が無くても、例外を外へ出さない
      assert_equal :error, SwapDetached.chain_phase(job, 1)
      assert_equal :error, SwapDetached.chain_finish(job, true, nil)
      assert_equal :error, SwapDetached.chain_phase(job.merge('chain'=>job['chain'].merge('bin'=>File.join(dir, 'missing'))), 1)
      # 置き場・run id が不正なら呼ばない
      assert_equal :skip, SwapDetached.chain_phase(job.merge('chain'=>{'dir'=>'rel', 'run_id'=>'x', 'bin'=>bin}), 1)
      assert_equal :skip, SwapDetached.chain_phase(job.merge('chain'=>{'dir'=>dir, 'run_id'=>'../x', 'bin'=>bin}), 1)
      assert_equal 2, ChainStub.calls(bin).size, '存在しない vp と不正な置き場・run id では stub は呼ばれない'
    end
  ensure
    ENV['VP_SWAP_JOB'] = previous
  end

  def test_worker_writes_preflight_with_pid_and_success
    Dir.mktmpdir do |dir|
      bin = ChainStub.create(File.join(dir, 'bin'))
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {'VP_CHAIN_BIN'=>bin}, launch: ->(_) { true }, command: [RbConfig.ruby, '-e', 'exit 0'])
      previous = ENV.to_h
      SwapDetached.stub(:capture, 'test') do
        SwapDetached.stub(:bootout, true) { SwapDetached.work(job['config']) }
      end
      assert_equal %w[swap-handoff swap-phase swap-finish], subs(bin)
      calls = ChainStub.calls(bin)
      assert_equal ['--index', '0', '--worker-pid', Process.pid.to_s], calls[1]['argv'].last(4)
      assert_equal '--succeeded', calls[2]['argv'].last
    ensure
      ENV.replace(previous) if previous
    end
  end

  def test_chain_bin_resolution_order
    Dir.mktmpdir do |dir|
      # swap-* を持つ vp（--help が 0）と、持たない古い vp（clap の usage error = 2）
      exe = ->(name, code) { File.join(dir, name).tap { |p| File.write(p, "#!/bin/sh\nexit #{code}\n"); File.chmod(0o755, p) } }
      a = exe.call('a', 0)
      b = exe.call('b', 0)
      old = exe.call('old', 2)
      plain = File.join(dir, 'plain').tap { |p| File.write(p, '') }
      assert_equal a, SwapDetached.resolve_chain_bin(a, [b])
      assert_equal b, SwapDetached.resolve_chain_bin(nil, [plain, File.join(dir, 'missing'), b])
      assert_equal b, SwapDetached.resolve_chain_bin('relative/vp', [b]), '相対の VP_CHAIN_BIN は使わない'
      assert_equal b, SwapDetached.resolve_chain_bin(old, [old, b]), 'swap-* を持たない古い vp（/Applications の旧版など）は飛ばす'
      assert_equal 'vp', SwapDetached.resolve_chain_bin('', [plain, old]), '見つからなければ PATH の vp'
    end
    assert_equal '/Applications/VantagePoint.app/Contents/MacOS/vp', SwapDetached::CHAIN_BIN_CANDIDATES.first
  end

  # 実物の vp で、受付 → phase → 結末 → 二度目の結末を通し、状態ファイルが .kdl だけになることを見る。
  def test_real_vp_round_trip_when_binary_is_given
    real = ENV['VP_CHAIN_TEST_BIN'].to_s
    skip 'VP_CHAIN_TEST_BIN（vp の絶対 path）を渡した時だけ走る' unless real.start_with?('/') && File.executable?(real)
    Dir.mktmpdir do |dir|
      chains = File.join(dir, 'chains')
      job = SwapDetached.submit(root: Dir.pwd, state: dir, env: {'VP_CHAIN_BIN'=>real}, launch: ->(_) { true })
      id = job.dig('chain', 'run_id')
      status = lambda do
        out, st = Open3.capture2({'VP_CHAIN_STATE_DIR'=>chains}, real, 'chain', 'status', id, '--json')
        assert st.success?
        JSON.parse(out)
      end
      assert_equal '1/4 Preflight', status.call['progress']
      assert_equal :wrote, SwapDetached.chain_phase(job, 0, pid: Process.pid)
      assert_equal :wrote, SwapDetached.chain_phase(job, 2)
      assert_equal '3/4 Stop & Swap', status.call['progress']
      assert_equal Process.pid, status.call['worker_pid']
      assert_equal :wrote, SwapDetached.chain_finish(job, false, "readiness \"timeout\"\nline2")
      assert_equal :wrote, SwapDetached.chain_finish(job, true, nil), '二度目は vp 側で何もしない（成功で返る）'
      assert_equal :wrote, SwapDetached.chain_phase(job, 1)
      final = status.call
      assert_equal({'kind'=>'failed', 'phase_index'=>2, 'exit_code'=>nil, 'error'=>"readiness \"timeout\"\nline2"}, final['state'])
      assert_equal job['label'], final['launchd_label']
      assert_equal ["#{id}.kdl"], Dir.children(File.join(chains, 'runs'))
      text = File.read(File.join(chains, 'runs', "#{id}.kdl"))
      assert_match(/^run \(run-id\)"?#{Regexp.escape(id)}"? /, text, "引用符を付けるかは club-kdl が決める")
      assert_includes text, '(failed)state'
    end
  end
end
