# frozen_string_literal: true
#
# VP — file-based mise task の共有 helper (標準 Ruby runtime)。
#
# Gold Experience (埋め込み Ruby VM / Vp.connect DSL) とは別系統。 こちらは
# dev-machine orchestration (build / install / process spawn) を素の Ruby で書くための薄い土台。
#
# 使い方 (各 task file 冒頭):
#   require File.join(ENV.fetch("MISE_PROJECT_ROOT"), "scripts/mise/vp.rb")
#   VP.sh "cargo build"
#
# MISE_PROJECT_ROOT は mise が file task に必ず注入する env (= config_root)。 これで
# task の nesting 深さ (.mise/tasks/a/b/c) に依らず helper を絶対 path で解決でき、
# helper を tasks dir の外 (scripts/mise/) に置けるので mise の task 検出と衝突しない。
#
# 設計方針 (CLAUDE.md): data / calculations / actions を分離。
#   - calculations = 純粋関数 (path 計算のみ、 副作用なし)
#   - actions      = sh / exec / die / log (副作用あり)
require "pathname"
require "rbconfig"

module VP
  # ── コンソール annotation の semantic icon registry ──────────────────────────
  #
  # 「意味 → glyph」を 1 箇所に集約し、 task は `VP.icon(:build)` / helper は `Icon[:ok]` の
  # ように **意味名** で呼ぶ (= console 表示の icon 選択肢を「名前」で広げる)。 glyph は Nerd Font
  # (Material Design Icons 主軸 = Phosphor に近い line-icon) の PUA codepoint で、 install 済の
  # Nerd Font (creo-tokens.css の `--typography-family-mono` primary、 例 FiraCode NF) で実描画される。
  # 全 codepoint は FiraCode Nerd Font で実在確認済 (2026-05-30)。
  #
  # Nerd Font 不在環境 (一部 CI 等) は `VP_ICONS=ascii` で ASCII に degrade。 将来 Phosphor-exact
  # 化は Phosphor を cell-fit patch して各値を Phosphor PUA に差し替えるだけ (呼び出し側は不変)。
  module Icon
    # name => [Nerd Font glyph, ASCII fallback]
    SET = {
      ok:     ["\u{F05E0}", "[ok]"],    # md-check-circle
      err:    ["\u{F0159}", "[x]"],     # md-close-circle
      warn:   ["\u{F0026}", "[!]"],     # md-alert
      info:   ["\u{F02FC}", "[i]"],     # md-information
      arrow:  ["\u{F0142}", ">"],       # md-chevron-right (progress bullet)
      build:  ["\u{F08E4}", "[build]"], # md-hammer
      rocket: ["\u{F0AB6}", "[spawn]"], # md-rocket
      bomb:   ["\u{F0691}", "[kill]"],  # md-bomb
      stop:   ["\u{F0666}", "[stop]"],  # md-stop-circle
      sync:   ["\u{F04E6}", "[~]"],     # md-sync
      note:   ["\u{F09A8}", "-"],       # md-note-text
      folder: ["\u{F07B}",  "[d]"],     # fa-folder
      test:   ["\u{F0668}", "[test]"],  # md-test-tube
    }.freeze

    # Nerd Font 不在環境向け ASCII degrade (VP_ICONS=ascii)。
    GLYPH = SET.transform_values { |(nf, asc)| ENV["VP_ICONS"] == "ascii" ? asc : nf }.freeze

    # 意味名 → glyph。 未知名は "?" に degrade (壊さない)。
    def self.[](name) = GLYPH.fetch(name, "?")
  end

  module_function

  # ── calculations (純粋) ───────────────────────────────────

  # mise 注入の project root。 nesting 深さに依らず絶対解決の基点。
  def root = ENV.fetch("MISE_PROJECT_ROOT")

  # 実行中ホストが Windows か (path / binary 拡張子の分岐に使う)。
  def windows? = Gem.win_platform?

  # ~/.cargo/bin/<name> の絶対 path。 Windows の実体 (= `vp daemon install` が Task Scheduler に
  # 焼く path) と、 cargo install だけで使う外部開発者の `vp`。 Windows では cargo install が
  # `<name>.exe` を置くので拡張子を補う (= `vp app` 側の binary_candidates と同じ Windows 対応)。
  #
  # ⚠️ mac の dev binary はここに**置かない** (`dev_bin` を使う)。 `~/.cargo/bin` は PATH で
  # `/opt/homebrew/bin` より先に来る上、 mise の rust tool が中身を丸ごと shim 化するため、
  # `vp` を置いた瞬間に素の `vp` (= brew release) が dev binary に化ける (2026-09-02)。
  def cargo_bin(name)
    exe = windows? ? "#{name}.exe" : name
    File.join(Dir.home, ".cargo", "bin", exe)
  end

  # dev binary の install root (mac)。 PATH の**外**に置くことで素の `vp` と構造的に分離する
  # (VP_PROFILE が state を vp-dev に分けたのと同じ手を binary にも適用)。 VP_DEV_ROOT で上書き可
  # (nexus の `vpd` alias が同じ env を見る = 1 つの knob)。
  def dev_root = ENV["VP_DEV_ROOT"] || File.join(Dir.home, ".local", "opt", "vp-dev")

  # dev binary の絶対 path。 mac = `<dev_root>/bin/<name>`、 Windows = `~/.cargo/bin/<name>.exe`
  # (Windows は brew が無く cargo binary が実体そのもの)。 `vp-app` を `vp` の隣に置くので
  # `vp app start` は「自分の隣」(find_vp_app_binary 第 3 段) で見つける。
  def dev_bin(name)
    windows? ? cargo_bin(name) : File.join(dev_root, "bin", name)
  end

  # cargo の build artifact dir。 lane (worktree) が main の target/ を借りる運用 (CARGO_TARGET_DIR) を尊重。
  def target_dir = ENV["CARGO_TARGET_DIR"] || File.join(root, "target")

  # `cargo install` の引数列 (daemon:build / app:build の single source、 鏡像を保つ)。
  #   --locked     : Cargo.lock を無視した最新解決で未検証 release を踏まない (CLAUDE.md)
  #   --target-dir : cargo install の既定は毎回 temp dir で **full rebuild** になる。 workspace の
  #                  target/ を使って incremental にする
  #   --root       : mac は dev_root (PATH 外)。 Windows は既定 (~/.cargo/bin = 実体)
  def cargo_install_args(crate)
    args = ["--path", File.join(root, "crates", crate), "--locked", "--target-dir", target_dir]
    args += ["--root", dev_root] unless windows?
    args
  end

  # profile 別の app dir 名 (vp-paths の `app_dir_name()` と同形)。 未設定 / 空 = brew = "vp"。
  def app_dir_name
    profile = ENV["VP_PROFILE"]
    profile.nil? || profile.empty? ? "vp" : "vp-#{profile}"
  end

  # macOS LaunchAgent の Label（daemon/process.rs の `LAUNCH_AGENT_LABEL` と同形）。
  LAUNCH_AGENT_LABEL = "club.chronista.vantage-point.daemon"

  # 「普段使いの vp CLI」の絶対 path（実在する物を選ぶ）。 無ければ nil。
  #
  # mac の実体は **.app 同梱 CLI**（brew cask が /opt/homebrew/bin/vp から symlink する）。
  # `~/.cargo/bin/vp` は cargo install した開発者にしか無い。
  #
  # 2026-07-14 dogfood 事故: app:swap が `cargo_bin("vp")` 決め打ちで `vp app stop` /
  # `vp daemon stop` を呼んでいたため、 brew 運用の機では binary 不在 → `|| true` で
  # **サイレント失敗** → **daemon が一度も再起動されず server 変更が反映されない**、を長時間踏んだ。
  # 「実行できる物を選ぶ」を single source にして再発を防ぐ。
  def vp_bin
    candidates =
      if windows?
        [cargo_bin("vp")]
      else
        ["/Applications/VantagePoint.app/Contents/MacOS/vp", "/opt/homebrew/bin/vp", cargo_bin("vp")]
      end
    candidates.find { |p| File.executable?(p) }
  end

  # LaunchAgent が launchd に load 済みか（= `vp daemon install` 実施済み）。
  def launch_agent_loaded?
    return false if windows?

    try("launchctl", "list", LAUNCH_AGENT_LABEL, out: File::NULL, err: File::NULL)
  end

  # 走っている SP の PID 一覧。
  #
  # doc 44 P1 (fold-in): `sp_pids` / `ancestor_sp_pid` は撤去した。
  # repo が daemon プロセス内の Arc<RepoState> になり、独立した SP プロセスが
  # 存在しなくなったため、`pgrep -f 'vp sp start'` は永久に 0 件マッチだった
  # (= 呼び手が「SP は居ない」と誤認する silent no-op)。
  # 「自分が VP の lane の中にいるか」を知りたい場合は ENV["VP_LANE"] を見ること。

  # VP の log 出力先 (daemon:start が書き、 logs が tail する共通 dir)。
  # XDG_STATE_HOME → ~/.local/state を基底に <app_dir_name>/log = daemon 自身が書く state zone と
  # 同じ profile 分離 (brew の LaunchAgent daemon と dev daemon が同じ file に書き込まないため)。
  # VP_LOG_DIR で上書き可。
  def log_dir = ENV["VP_LOG_DIR"] || File.join(ENV["XDG_STATE_HOME"] || File.join(Dir.home, ".local", "state"), app_dir_name, "log")

  # Chronista 共通 1 行 KDL v2 ログ dir (vp_paths::kdl_log::chronista_log_dir と同形)。
  # CHRONISTA_LOG_DIR (絶対パス) → XDG_STATE_HOME/chronista/log
  # → (Windows) LOCALAPPDATA/chronista/log → ~/.local/state/chronista/log
  def chronista_log_dir
    override = ENV["CHRONISTA_LOG_DIR"]&.strip
    return override if override && !override.empty? && Pathname.new(override).absolute?

    xdg = ENV["XDG_STATE_HOME"]&.strip
    if xdg && !xdg.empty? && Pathname.new(xdg).absolute?
      return File.join(xdg, "chronista", "log")
    end

    if windows?
      local_data = ENV["LOCALAPPDATA"]&.strip
      if local_data && !local_data.empty? && Pathname.new(local_data).absolute?
        return File.join(local_data, "chronista", "log")
      end
    end

    File.join(Dir.home, ".local", "state", "chronista", "log")
  end

  # サービスごとの .kdl.log パス (VP_PROFILE が非空なら <service>-<profile>.kdl.log で分離)。
  def chronista_log_file(service)
    profile = ENV["VP_PROFILE"]&.strip
    name = profile && !profile.empty? ? "#{service}-#{profile}.kdl.log" : "#{service}.kdl.log"
    File.join(chronista_log_dir, name)
  end

  # ── actions (副作用) ──────────────────────────────────────

  # semantic icon glyph を返す (task 側: `VP.log "#{VP.icon(:build)} Building…"`)。
  def icon(name) = Icon[name]

  # build の優先度を選ぶ。macOS は utility、他の Unix / taskpolicy 不在時は nice。
  # 2026-10-20 の各条件 1 回の測定差は誤差範囲で、load 30 は未再現。
  # 「速くなる」とは主張しない。条件・留保は docs/design/85-build-priority.md。
  def build_prefix(host_os: RbConfig::CONFIG.fetch("host_os"), priority: ENV["VP_BUILD_PRIORITY"],
                   path: ENV.fetch("PATH", ""))
    return [] if priority == "normal" || host_os.match?(/mswin|mingw|cygwin/i)

    find = lambda do |name|
      path.split(File::PATH_SEPARATOR).map { |dir| File.expand_path(File.join(dir, name)) }
          .find { |file| File.file?(file) && File.executable?(file) }
    end
    if host_os.include?("darwin") && (policy = find.call("taskpolicy"))
      [policy, "-c", "utility"]
    elsif (nice = find.call("nice"))
      [nice, "-n", "10"]
    else
      [] # tool の無い環境でも build 自体は継続できる。
    end
  end

  # argv のまま実行し、chdir 等の spawn option と失敗時の終了コードを run に委ねる。
  def build_run(*argv, **opts)
    run(*build_prefix, *argv, **opts)
  end

  # mac の daemon:* / app:* task は dev root の binary を **dev profile 専用**で走らせる
  # (dev binary を brew namespace :32000 = LaunchAgent の daemon が居る側で起こす経路を残さない)。
  # ENV を書き換えるので、 以降の log_dir 計算と spawn / exec する子に伝播する。
  # Windows は cargo binary が実体そのものなので profile は呼び手の env に従う (app:swap の win_task_name と同じ)。
  def dev_profile!
    return if windows?

    ENV["VP_PROFILE"] = "dev"
  end

  # 進捗ログ (cyan chevron)。 task の stdout を汚さないよう stderr へ。
  def log(msg) = warn("\e[36m#{Icon[:arrow]}\e[0m #{msg}")

  # error を stderr に出して非ゼロ終了 (bash の `echo … >&2; exit 1` 相当)。
  def die(msg, code: 1)
    warn("\e[31m#{Icon[:err]}\e[0m #{msg}")
    exit(code)
  end

  # shell command を実行し、 失敗したら die (bash の `set -e` 相当)。
  # 実行内容の透明性のため「$ cmd」を dim グレーで先に見せる。
  def sh(cmd)
    warn("\e[2m$ #{cmd}\e[0m")
    return if system(cmd)

    status = $?.exitstatus
    die("command failed (exit #{status}): #{cmd}", code: status.zero? ? 1 : status)
  end

  # 現プロセスを command で置き換える (bash の `exec` 相当)。 thin wrapper task 用
  # (例: app:stop = `exec vp app stop`)。 env で追加環境変数を渡せる。
  def exec(*cmd, env: {})
    Kernel.exec(env.transform_keys(&:to_s), *cmd)
  end

  # VP.sh の shell 非経由版 (引数配列をそのまま exec)。 失敗したら die。
  # Windows の system(string) は cmd.exe を噛ませるため、 `/` 区切り path・single quote・
  # `|| true` といった POSIX shell idiom が崩れる。 path や引用符を含む command は
  # 全 OS でこちらを使う (Unix でも system(*argv) は shell を介さず同挙動)。
  def run(*argv, **opts)
    warn("\e[2m$ #{argv.join(' ')}\e[0m")
    return if system(*argv, **opts)

    status = $?&.exitstatus
    die("command failed (exit #{status}): #{argv.join(' ')}", code: status.to_i.zero? ? 1 : status)
  end

  # run の「失敗を許す」版 (bash の `cmd || true` 相当)。 成否を bool で返す。
  # command 不在時に system が返す nil も false に畳む。
  def try(*argv, **opts) = system(*argv, **opts) ? true : false

  # binary が実行可能か確認、 無ければ hint 付きで die (bash の `[ -x ] || { … exit 1; }` 相当)。
  def need_exec(path, hint:)
    File.executable?(path) or die("not found: #{path} — #{hint}")
  end
end

# 公証認証の解決（release:mac の公証）。副作用を注入できる単体テスト対象なので別ファイル。
require_relative "notary_auth"
