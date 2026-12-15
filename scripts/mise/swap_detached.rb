# frozen_string_literal: true
require 'json'
require 'fileutils'
require 'open3'
require 'cgi'
require 'securerandom'
require 'shellwords'

# launchd が所有する一回きりの swap。受付時の lane 環境は JSON の宛先にだけ畳む。
#
# Chains（design 98）への進み具合の書き出し: 受付時に `<chains>/runs/<run_id>.json` を launchd の label 付きで
# 書き（R-Peek の Chains から起こした時は `VP_CHAIN_RUN_ID` の run を引き継ぐ。CLI から打った時は
# `swap-<job id>` を新しく作る）、job が 4 phase（Preflight → Build & Sign → Stop & Swap → Launch & Ready）と
# 結末を書く。どれも best-effort — 書けなくても swap は止めない。work は VP_* を全部消すので、
# 書き先は受付時に job の JSON（`chain`）へ畳んでおく。
module SwapDetached
  module_function

  CHAIN_PHASES = [%w[preflight Preflight], ['build', 'Build & Sign'], ['swap', 'Stop & Swap'],
                  ['launch', 'Launch & Ready']].freeze
  CHAIN_ID = 'app:swap:detached'
  CHAIN_SLOT = 'app-swap'
  CHAIN_RUN_ID = /\A[A-Za-z0-9_-]{1,64}\z/

  def submit(root:, env: ENV, state: nil, launch: nil, command: nil, status: method(:job_status), unload: method(:bootout), chains: nil)
    profile = env.fetch('VP_PROFILE', '')
    raise 'invalid VP_PROFILE' unless profile.match?(/\A[a-zA-Z0-9_-]*\z/)
    # state を差し替えた（テストの sandbox）時は chains もその中に置き、本物の置き場を汚さない
    chains ||= if env['VP_CHAIN_STATE_DIR'].to_s.start_with?('/') then env['VP_CHAIN_STATE_DIR']
               elsif state then File.join(state, 'chains')
               else chain_state_dir(env)
               end
    state ||= File.join(env.fetch('XDG_STATE_HOME', File.join(Dir.home, '.local/state')), 'vp', 'swap')
    FileUtils.mkdir_p(state, mode: 0o700)
    # Serialize stale-owner inspection and bootstrap; never unlink this flock file.
    admission = File.open(File.join(state, 'admission.lock'), File::RDWR | File::CREAT, 0o600)
    raise 'swap の受付処理中です' unless admission.flock(File::LOCK_EX | File::LOCK_NB)
    lease = File.open(File.join(state, 'worker.lock'), File::RDWR | File::CREAT, 0o600)
    raise 'swap の子コマンドが実行中です' unless lease.flock(File::LOCK_EX | File::LOCK_NB)
    lock = File.join(state, 'active.lock')
    if File.directory?(lock)
      owner = JSON.parse(File.read(File.join(lock, 'owner.json')))
      previous = owner.fetch('label')
      live = status.call(previous)
      raise "swap は受付済み、または状態不明です: #{lock}" unless [:absent, :exited].include?(live)
      raise '終了済み job の解除失敗' if live == :exited && !unload.call(previous)
      FileUtils.remove_entry(lock)
    end
    id = "#{Time.now.strftime('%Y%m%d-%H%M%S')}-#{SecureRandom.hex(4)}"
    label = "club.chronista.vantage-point.swap.#{id}"
    # Publish owner and directory together, including a crash before worker startup.
    staging = File.join(state, ".owner-#{id}")
    Dir.mkdir(staging, 0o700)
    File.write(File.join(staging, 'owner.json'), JSON.generate(label: label), perm: 0o600)
    File.rename(staging, lock)
    begin
      lane = env['VP_LANE']
      repo = env['VP_REPO']
      to = repo && "agent@#{repo}#{lane && !%w[lead root main conductor].include?(lane) ? "/#{lane}" : ''}"
      job = {'root'=>root, 'label'=>label, 'lock'=>lock, 'log'=>File.join(state, "#{id}.log"),
             'to'=>to, 'profile'=>profile, 'restart'=>env['VP_SWAP_RESTART_DAEMON'] == '1',
             'probe'=>!command.nil?, 'command'=>command || ['mise', 'run', 'app:swap'],
             'chain'=>chain_target(env, id, chains)}
      config = File.join(state, "#{id}.json")
      job['config'] = config
      job['plist'] = File.join(state, "#{id}.plist")
      File.write(config, JSON.pretty_generate(job), mode: 'w', perm: 0o600)
      # launchd 自身に付いた VP_* も除去し、login shell で通常の開発 PATH を構成する。
      script = File.expand_path(__FILE__)
      args = ['/usr/bin/env', '-i', "HOME=#{Dir.home}", "USER=#{ENV.fetch('USER')}",
              'PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin',
              '/bin/zsh', '-lc', "exec ruby #{Shellwords.escape(script)} #{Shellwords.escape(config)}"]
      args.insert(5, "TMPDIR=#{env['TMPDIR']}") if env['TMPDIR']
      strings = args.map { |arg| "<string>#{CGI.escapeHTML(arg)}</string>" }.join
      xml = <<~XML
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0"><dict>
        <key>Label</key><string>#{label}</string>
        <key>ProgramArguments</key><array>#{strings}</array>
        <key>WorkingDirectory</key><string>#{CGI.escapeHTML(root)}</string>
        <key>RunAtLoad</key><true/><key>KeepAlive</key><false/>
        <key>AbandonProcessGroup</key><true/>
        <key>StandardOutPath</key><string>#{CGI.escapeHTML(job['log'])}</string>
        <key>StandardErrorPath</key><string>#{CGI.escapeHTML(job['log'])}</string>
        </dict></plist>
      XML
      File.write(job['plist'], xml, mode: 'w', perm: 0o600)
      launch ||= ->(plist) { system('/bin/launchctl', 'bootstrap', "gui/#{Process.uid}", plist) }
      raise 'launchd 登録失敗' unless launch.call(job['plist'])
      chain_handoff(job)
      job
    rescue Exception
      FileUtils.remove_entry(lock) if File.directory?(lock)
      raise
    end
  ensure
    lease&.close
    admission&.close
  end

  # vp_paths::vp_state_dir() と同じ解決（XDG_STATE_HOME が絶対 path ならそれ、profile があれば vp-<profile>）。
  def chain_state_dir(env)
    base = env['XDG_STATE_HOME'].to_s
    base = File.join(Dir.home, '.local/state') unless base.start_with?('/')
    profile = env.fetch('VP_PROFILE', '')
    File.join(base, profile.empty? ? 'vp' : "vp-#{profile}", 'chains')
  end

  # 書き先の run。VP_CHAIN_RUN_ID（Chains の worker が渡す）があれば引き継ぎ、無ければ swap-<job id>。
  def chain_target(env, id, dir)
    adopted = env['VP_CHAIN_RUN_ID'].to_s
    run_id = adopted.match?(CHAIN_RUN_ID) ? adopted : "swap-#{id}"
    {'dir'=>dir, 'run_id'=>run_id, 'adopted'=>run_id == adopted}
  end

  def now_ms = (Time.now.to_f * 1000).to_i

  # run の JSON を lock の中で読み・書き換え・rename で差し替える（vp-chains の ChainStore::update と同じ lock）。
  # `:wrote` / `:skip` / `:error` を返す。lock は返る前に閉じる（通知はこの外で行う）。
  def chain_update(job)
    chain = job['chain']
    return :skip unless chain.is_a?(Hash) && chain['run_id'].to_s.match?(CHAIN_RUN_ID) && chain['dir'].to_s.start_with?('/')
    dir = chain['dir']
    id = chain['run_id']
    %w[runs locks].each { |d| FileUtils.mkdir_p(File.join(dir, d), mode: 0o700) }
    File.open(File.join(dir, 'locks', "#{id}.lock"), File::RDWR | File::CREAT, 0o600) do |lock|
      lock.flock(File::LOCK_EX)
      path = File.join(dir, 'runs', "#{id}.json")
      run = File.file?(path) ? JSON.parse(File.read(path)) : nil
      run ||= {'version'=>1, 'run_id'=>id, 'chain_id'=>CHAIN_ID, 'label'=>CHAIN_ID, 'repo_root'=>job.fetch('root'),
               'slot'=>CHAIN_SLOT, 'detached'=>true, 'phases'=>[], 'state'=>{'kind'=>'queued'},
               'created_at_ms'=>now_ms}
      return :skip if yield(run) == :skip
      tmp = File.join(dir, 'runs', ".#{id}.json.tmp-#{Process.pid}")
      File.open(tmp, 'w', 0o600) { |f| f.write(JSON.pretty_generate(run)) }
      File.rename(tmp, path)
    end
    :wrote
  rescue StandardError => e
    warn "chain 状態の書き出し失敗（swap は続行）: #{e.message}"
    :error
  end

  # 受付直後: launchd の label・4 phase・ログを書き、所有を job に移す（以後 Chains の worker は触らない）。
  def chain_handoff(job)
    chain_update(job) do |run|
      next :skip if run['launchd_label'] == job['label']
      run['phases'] = CHAIN_PHASES.map { |pid, label| {'id'=>pid, 'label'=>label} }
      run['launchd_label'] = job['label']
      run['log_path'] = job['log']
      run['state'] = {'kind'=>'running', 'phase_index'=>0}
      run['started_at_ms'] ||= now_ms
      run['phase_started_at_ms'] = now_ms
    end
  end

  # phase を進める（終わった run は巻き戻さない）。worker_pid は job の ruby（launchd の子）。
  def chain_phase(job, index, pid: nil)
    chain_update(job) do |run|
      next :skip unless %w[queued running].include?(run.dig('state', 'kind'))
      run['state'] = {'kind'=>'running', 'phase_index'=>index}
      run['phase_started_at_ms'] = now_ms
      run['worker_pid'] = pid if pid
    end
  end

  # swap task（.mise/tasks/app/swap）から呼ぶ入口。detached の job の中でだけ書く。
  def chain_progress(index)
    config = ENV['VP_SWAP_JOB']
    return unless config && File.file?(config)
    chain_phase(JSON.parse(File.read(config)), index)
  rescue StandardError => e
    warn "chain 状態の書き出し失敗（swap は続行）: #{e.message}"
  end

  def chain_finish(job, success, error)
    wrote = chain_update(job) do |run|
      next :skip unless %w[queued running].include?(run.dig('state', 'kind'))
      run['state'] = if success
                       {'kind'=>'succeeded'}
                     else
                       {'kind'=>'failed', 'phase_index'=>run.dig('state', 'phase_index'), 'exit_code'=>nil, 'error'=>error}
                     end
      run['finished_at_ms'] = now_ms
    end
    # 通知は flock の外。worker は引き渡し後に終状態を書かないので、ここで 1 回だけ起こす。
    # 2 回目の finish は :skip で、同じ run を二度知らせない。
    chain_notify(job) if wrote == :wrote && chain_notify_to(job)
  end

  def chain_notify_to(job)
    id = job.dig('chain', 'run_id').to_s
    dir = job.dig('chain', 'dir').to_s
    return nil unless id.match?(CHAIN_RUN_ID) && dir.start_with?('/')
    run = JSON.parse(File.read(File.join(dir, 'runs', "#{id}.json")))
    to = run['notify_to'].to_s
    return nil if to.empty? || %w[queued running].include?(run.dig('state', 'kind'))
    to
  rescue StandardError
    nil
  end

  # `vp chain notify` は daemon へ wire を送るだけ（run の lock は取らない）。
  def chain_notify(job)
    id = job.dig('chain', 'run_id').to_s
    dir = job.dig('chain', 'dir').to_s
    return unless id.match?(CHAIN_RUN_ID) && dir.start_with?('/')
    system({ 'VP_CHAIN_STATE_DIR' => dir }, 'vp', 'chain', 'notify', '--run-id', id,
           out: File::NULL, err: File::NULL)
  rescue StandardError => e
    warn "chain 通知失敗（swap は続行）: #{e.message}"
  end

  def job_status(label)
    out, err, result = Open3.capture3('/bin/launchctl', 'print', "gui/#{Process.uid}/#{label}")
    return :absent if result.exitstatus == 113 && err.include?('Could not find service')
    return :unknown unless result.success?
    return :running if out.match?(/^\s*pid = \d+/)
    return :exited if out.match?(/^\s*state = (?:not running|exited)\s*$/) && out.match?(/^\s*last (?:exit (?:code|status)|terminating signal) =/)
    :unknown
  end

  def bootout(label)
    system('/bin/launchctl', 'bootout', "gui/#{Process.uid}/#{label}")
  end

  def capture(*args, **opts)
    out, err, status = Open3.capture3(*args, **opts)
    raise "#{args.first}: #{err}" unless status.success?
    out
  end

  def send_wire(to, text, category: 'command')
    capture('vp', 'wire', 'send', '--to', to, '--category', category, '--from', 'app:swap:detached', '--body', text)
  end

  # CLI の repo list は name / path を表示する。未知の形式は再起動せず失敗させる。
  def addresses
    lines = capture('vp', 'repos', 'list').lines.map(&:strip).reject(&:empty?)
    return [] if lines == ['(登録 repo なし)']
    raise 'repo 一覧が空です' if lines.empty?
    paths = lines.filter_map do |line|
      match = line.match(/\A[●○] .+?( \[running\])?  (.+)\z/)
      raise "repo 一覧の形式が不明: #{line}" unless match
      match[2] if match[1]
    end
    paths.flat_map do |path|
      JSON.parse(capture('vp', 'lane', 'ls', '--detail', chdir: path)).fetch('lanes').map do |lane|
        addr = lane.fetch('address')
        name = addr.fetch('name')
        "agent@#{addr.fetch('repo')}#{%w[lead root main conductor].include?(name) ? '' : "/#{name}"}"
      end
    end.uniq
  end

  def announce(job, addresses: self.addresses, send: ->(to, body) { send_wire(to, body, category: 'event') }, wait: method(:sleep))
    text = "30 秒後に daemon を再起動します（app:swap、打ったのは #{job['to'] || '外部 terminal'}）"
    addresses.uniq.each { |address| send.call(address, text) }
    wait.call(30)
  end

  def before_restart
    config = ENV['VP_SWAP_JOB']
    announce(JSON.parse(File.read(config))) if config
  end

  def work(config)
    job = JSON.parse(File.read(config))
    $stdout.sync = $stderr.sync = true
    success = false
    version = commit = 'unknown'
    begin
      lease = File.open(File.join(File.dirname(config), 'worker.lock'), File::RDWR | File::CREAT, 0o600)
      lease.flock(File::LOCK_EX)
      # login startup で再導入された lane identity も子へ渡さない。
      ENV.keys.grep(/\AVP_/).each { |key| ENV.delete(key) }
      ENV['VP_PROFILE'] = job.fetch('profile') unless job.fetch('profile').empty?
      ENV['VP_SWAP_RESTART_DAEMON'] = job.fetch('restart') ? '1' : '0'
      ENV['VP_SWAP_JOB'] = config
      chain_phase(job, 0, pid: Process.pid)
      Dir.chdir(job.fetch('root'))
      commit = capture('git', 'rev-parse', 'HEAD').strip
      version = File.read('Cargo.toml')[/^version\s*=\s*"([^"]+)"/, 1] || 'unknown'
      puts "swap start version=#{version} commit=#{commit}"
      success = system(*job.fetch('command'), lease.fileno => lease.fileno)
      raise 'swap command failed' unless success
    rescue StandardError => e
      success = false
      failure = e.message
      warn "swap failed: #{e.message}"
    ensure
      chain_finish(job, success, failure || 'swap failed')
      result = "#{job['probe'] ? '[検証・swap 未実行]' : 'app:swap'} #{success ? '成功' : '失敗'} / #{success && !job['probe'] ? '反映' : '対象'} version=#{version} commit=#{commit} / log=#{job['log']}"
      puts result
      begin
        send_wire(job['to'], result) if job['to']
      rescue StandardError => e
        warn "完了通知失敗: #{e.message}"
      end
      begin
        File.write("#{config}.result", JSON.generate(success: !!success, version: version, commit: commit))
      rescue StandardError => e
        warn "結果保存失敗: #{e.message}"
      ensure
        begin
          FileUtils.remove_entry(job.fetch('lock'))
        rescue StandardError => e
          warn "lock 解放失敗: #{e.message}"
        ensure
          # Even a full disk or failed lock cleanup must not retain the launchd job.
          lease&.close
          bootout(job.fetch('label'))
        end
      end
    end
  end
end

SwapDetached.work(ARGV.fetch(0)) if $PROGRAM_NAME == __FILE__
