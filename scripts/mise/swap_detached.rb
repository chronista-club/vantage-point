# frozen_string_literal: true
require 'json'
require 'fileutils'
require 'open3'
require 'cgi'
require 'securerandom'
require 'shellwords'

# launchd が所有する一回きりの swap。受付時の lane 環境は JSON の宛先にだけ畳む。
#
# Chains（design 98）への進み具合の書き出し: 受付時に launchd の label 付きで run を引き渡し（R-Peek の Chains から
# 起こした時は `VP_CHAIN_RUN_ID` の run を引き継ぐ。CLI から打った時は `swap-<job id>` を新しく作る）、job が
# 4 phase（Preflight → Build & Sign → Stop & Swap → Launch & Ready）と結末を書く。
# run の状態ファイル（`<chains>/runs/<run_id>.kdl`）は ruby からは触らない — 読み書き・lock・終状態の wire 通知は
# すべて `vp chain swap-handoff / swap-phase / swap-finish`（vp-chains の handoff）に任せる。
# どれも best-effort — 書けなくても swap は止めない。work は VP_* を全部消すので、
# 書き先（置き場・run id・使う vp）は受付時に job の JSON（`chain`）へ畳んでおく。
module SwapDetached
  module_function

  CHAIN_RUN_ID = /\A[A-Za-z0-9_-]{1,64}\z/
  # `vp chain swap-*` に使う vp の候補（VP_CHAIN_BIN の次）。Chains の worker から起こした時は
  # worker が自分の vp を VP_CHAIN_BIN で渡す。
  CHAIN_BIN_CANDIDATES = ['/Applications/VantagePoint.app/Contents/MacOS/vp', 'target/release/vp', 'target/debug/vp'].freeze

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
             'chain'=>chain_target(env, id, chains, root)}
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
  def chain_target(env, id, dir, root)
    adopted = env['VP_CHAIN_RUN_ID'].to_s
    run_id = adopted.match?(CHAIN_RUN_ID) ? adopted : "swap-#{id}"
    {'dir'=>dir, 'run_id'=>run_id, 'adopted'=>run_id == adopted, 'bin'=>chain_bin(env, root)}
  end

  # `vp chain swap-*` に使う vp。VP_CHAIN_BIN → 候補（相対は repo root から）→ PATH の vp。
  def chain_bin(env, root) = resolve_chain_bin(env['VP_CHAIN_BIN'], CHAIN_BIN_CANDIDATES.map { |c| File.expand_path(c, root) })

  # 実行できて、かつ `swap-*` を持つ最初の候補。受付時に 1 回だけ決める（work は VP_* を消すので job に畳む）。
  # 置いてあるだけでは選ばない — swap-* を持たない旧版（例: 差し替え前の /Applications の v0.109.0）を選ぶと、
  # 受付の引き渡しから全部失敗して、その swap が Chains に残らない。
  def resolve_chain_bin(explicit, candidates)
    [explicit, *candidates].find do |c|
      c.to_s.start_with?('/') && File.file?(c) && File.executable?(c) && chain_bin_supports_swap?(c)
    end || 'vp'
  end

  # hidden の subcommand も --help には 0 で答える。無ければ clap の usage error（2）。
  def chain_bin_supports_swap?(bin)
    system(bin, 'chain', 'swap-phase', '--help', out: File::NULL, err: File::NULL) == true
  rescue StandardError
    false
  end

  # `vp chain <sub> --run-id <id> ...` を同期で呼ぶ。`:wrote` / `:skip` / `:error` を返し、例外は外へ出さない。
  # stdout（結果の JSON）は捨て、stderr は job のログに残す。
  def chain_cli(job, sub, *args)
    chain = job['chain']
    return :skip unless chain.is_a?(Hash) && chain['run_id'].to_s.match?(CHAIN_RUN_ID) && chain['dir'].to_s.start_with?('/')
    bin = chain['bin'].to_s.empty? ? 'vp' : chain['bin']
    ok = system({ 'VP_CHAIN_STATE_DIR' => chain['dir'] }, bin, 'chain', sub, '--run-id', chain['run_id'], *args.map(&:to_s),
                out: File::NULL)
    return :wrote if ok
    warn "chain 状態の書き出し失敗（swap は続行）: vp chain #{sub} が失敗"
    :error
  rescue StandardError => e
    warn "chain 状態の書き出し失敗（swap は続行）: #{e.message}"
    :error
  end

  # 受付直後: launchd の label・4 phase・ログを書き、所有を job に移す（以後 Chains の worker は触らない）。
  # 同じ label の引き渡しが済んでいれば vp 側で何もしない。
  def chain_handoff(job)
    chain_cli(job, 'swap-handoff', '--repo-root', job.fetch('root'), '--launchd-label', job['label'], '--log-path', job['log'])
  end

  # phase を進める（終わった run は vp 側で巻き戻さない）。worker_pid は job の ruby（launchd の子）。
  def chain_phase(job, index, pid: nil)
    args = ['--index', index]
    args += ['--worker-pid', pid] if pid
    chain_cli(job, 'swap-phase', *args)
  end

  # swap task（.mise/tasks/app/swap）から呼ぶ入口。detached の job の中でだけ書く。
  def chain_progress(index)
    config = ENV['VP_SWAP_JOB']
    return unless config && File.file?(config)
    chain_phase(JSON.parse(File.read(config)), index)
    nil
  rescue StandardError => e
    warn "chain 状態の書き出し失敗（swap は続行）: #{e.message}"
  end

  # 結末。終状態に初めて入った時だけ、vp 側が notify 先へ 1 回 wire を送る（run の lock の外で）。
  def chain_finish(job, success, error)
    if success
      chain_cli(job, 'swap-finish', '--succeeded')
    else
      chain_cli(job, 'swap-finish', '--error', error)
    end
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
