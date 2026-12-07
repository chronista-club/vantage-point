//! sidebar / 設定画面の Creo ID・Hub 行の Login / Logout / Cancel フロー。
//!
//! `auth:login` / `auth:logout` / `auth:cancel` IPC を受けた event loop が blocking pool
//! （`tokio::task::spawn_blocking`）で呼ぶ。実行体は既存 CLI（`vp auth login|logout`）の
//! spawn — OAuth（browser + localhost callback + token 交換）の実装を GUI に複製しない。
//! 成功後の hub への反映は caller が `daemon-control.hub/reconnect` で行う
//! （表示の SSOT は daemon の**接続の auth 状態**であって file ではない）。
//!
//! ## ログイン待ちは「席」1 つ（[`LoginRegistry`]）
//!
//! `vp auth login` は固定 port（既定 `127.0.0.1:32800`、env `VP_OIDC_CALLBACK_PORT` で上書き可）を
//! bind して browser の callback を待つ。
//! browser のタブを閉じられると、子プロセスは [`LOGIN_TIMEOUT`] まで port を握ったまま残る。
//! 旧実装はプロセス全体の `AtomicBool` 1 個で二重起動を弾いていたため、その間の click は
//! 全部黙って捨てられ、ボタンが 5 分間無反応に見えた（2026-12-07 mako 報告）。
//!
//! 今は席を 1 つ持ち、次の規則で扱う:
//! - **連打**: 同じ宛先への [`DEBOUNCE`] 未満の再 click だけを誤ダブルクリックとして捨てる
//! - **張り替え**: それ以外の login 要求は、旧子プロセスを kill → wait（= port 解放）**してから**
//!   新しい子を spawn する。kill から spawn までを registry の lock 内で行うので、
//!   **GUI が起動した** 2 本の `vp auth login` が同時に port を取り合うことは無い
//!   （端末から手で打った `vp auth login` は席の外 — それと当たれば CLI 側が bind 失敗を出す）
//! - **キャンセル**: 席の子を kill → wait して空ける。戻った時点で port は空いている
//! - **世代**: 席には単調増加の `generation` が付く。監視ループは自分の世代の席が残っている
//!   時だけ後始末する。UI 側も世代付きの phase event を [`apply_auth_phase`] で当てるので、
//!   古い試行の終了が新しい試行の「待機中」表示を消さない
//!
//! ## 実行スレッド
//! rfd の同期ダイアログと `Command` は blocking なので async context から直接呼ばない
//! （`update_flow.rs` と同じ理由）。rfd の macOS 同期ダイアログは別スレッドから呼んでも
//! 内部で main queue に marshal されるため、main の event loop が回っていれば動く。

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::daemon::launcher::locate_vp_binary;

// ───────────────────────────── data ─────────────────────────────

/// `vp auth login` の完了待ち上限。browser の OAuth をユーザーが放置した場合に
/// 席が永久に塞がらないよう、超過で子プロセスを kill する。
/// （放置中でも [`LoginRegistry::cancel`] / 張り替えで即座に空けられる。）
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// 同じ宛先への再 click を「誤ダブルクリック」とみなす幅。これより後の再 click は
/// 「もう一度やり直したい」意思として張り替える。
const DEBOUNCE: Duration = Duration::from_millis(800);

/// 監視ループの poll 間隔。port の解放は cancel / 張り替え側が自分で wait するので、
/// ここは「正常終了を拾う速さ」だけを決める。
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 席に座っている 1 回分のログイン試行。
struct ActiveLogin {
    generation: u64,
    target: String,
    started_at: Instant,
    child: Child,
}

#[derive(Default)]
struct RegistryInner {
    /// 最後に払い出した世代（0 = まだ無い。最初の試行は 1）。
    last_generation: u64,
    active: Option<ActiveLogin>,
}

/// ログイン待ちの席。本番は [`LOGIN`] の 1 個だけ、テストは個別に作る。
#[derive(Default)]
pub struct LoginRegistry {
    inner: Mutex<RegistryInner>,
}

/// [`LoginRegistry::start`] の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    /// 新しい試行を起動した。`replaced` = 張り替えで kill した旧試行の世代。
    Started {
        generation: u64,
        replaced: Option<u64>,
    },
    /// 同じ宛先への [`DEBOUNCE`] 未満の再 click。何もしない。
    Debounced,
    /// logout の確認ダイアログ表示中。login は始めない。
    Busy,
    /// 子プロセスの spawn に失敗した（旧試行は既に片付いている）。
    SpawnFailed { replaced: Option<u64> },
}

/// [`LoginRegistry::wait`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginEnd {
    /// 子が exit した（`true` = 成功 = credentials 保存済み）。
    Exited(bool),
    /// [`LOGIN_TIMEOUT`] 超過で kill した。
    TimedOut,
    /// cancel / 張り替えで席を外された（kill と回収は外した側が済ませている）。
    Superseded,
}

/// UI に投影する「いま待っている宛先」。`generation` 付きで持ち、古い世代の
/// 終了通知で新しい試行の表示を消さないようにする（[`apply_auth_phase`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthInFlight {
    pub generation: u64,
    pub target: String,
}

/// event loop へ流す phase 通知。`target: Some` = 待機開始、`None` = その世代の終了。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPhase {
    pub generation: u64,
    pub target: Option<String>,
}

/// 本番の席（GUI プロセスに 1 個 — callback port が machine に 1 個しか無いのと対）。
pub static LOGIN: LazyLock<LoginRegistry> = LazyLock::new(LoginRegistry::default);

/// logout の確認ダイアログの二重表示ガード（ダイアログはモーダルなので 1 枚まで）。
static LOGOUT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

// ────────────────────────── calculations ──────────────────────────

/// 新しい login 要求を「誤ダブルクリック」として捨てるか。
/// 捨てるのは**同じ宛先**かつ起動から [`DEBOUNCE`] 未満のときだけ。
fn is_debounced(active: Option<(&str, Instant)>, target: &str, now: Instant) -> bool {
    match active {
        Some((t, started_at)) => {
            t == target && now.saturating_duration_since(started_at) < DEBOUNCE
        }
        None => false,
    }
}

/// phase 通知を現在の表示状態に当てる（純関数）。
///
/// - 開始（`Some`）: 自分より新しい世代が既に表示中でなければ置き換える
/// - 終了（`None`）: **表示中の世代と一致する時だけ**消す。張り替えで先に始まった
///   新しい試行の「待機中」を、遅れて届いた旧試行の終了が消さないための guard
pub fn apply_auth_phase(current: Option<AuthInFlight>, phase: AuthPhase) -> Option<AuthInFlight> {
    match phase.target {
        Some(target) => match current {
            Some(cur) if cur.generation > phase.generation => Some(cur),
            _ => Some(AuthInFlight {
                generation: phase.generation,
                target,
            }),
        },
        None => match current {
            Some(cur) if cur.generation == phase.generation => None,
            other => other,
        },
    }
}

// ───────────────────────────── actions ─────────────────────────────

/// 子を kill して回収する。戻った時点で子の socket（= callback port）は閉じている。
fn kill_and_reap(child: &mut Child) {
    // 既に exit 済みなら kill は失敗するが、wait で回収できれば十分。
    let _ = child.kill();
    let _ = child.wait();
}

impl LoginRegistry {
    fn lock(&self) -> MutexGuard<'_, RegistryInner> {
        // 中で panic しても席の状態は壊れない（Option の出し入れだけ）ので poison は剥がす。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// login 試行を始める。席に旧試行がいれば kill → wait してから `spawn` を呼ぶ。
    ///
    /// `spawn` は lock を持ったまま呼ぶ（= 旧子の回収から新子の bind までに、別の start が
    /// 割り込めない）。本番は `vp auth login --for <target>`、テストは `sleep` を渡す。
    pub fn start(
        &self,
        target: &str,
        spawn: impl FnOnce() -> std::io::Result<Child>,
    ) -> StartOutcome {
        self.start_at(target, Instant::now(), spawn)
    }

    fn start_at(
        &self,
        target: &str,
        now: Instant,
        spawn: impl FnOnce() -> std::io::Result<Child>,
    ) -> StartOutcome {
        let mut inner = self.lock();
        // ⚠️ logout ガードは lock の**内側**で見る。logout 側は「ガード取得 → cancel（lock を取る）」
        // の順なので、ここで false を見て spawn した試行は、必ずその後の cancel に畳まれる。
        if LOGOUT_IN_FLIGHT.load(Ordering::SeqCst) {
            return StartOutcome::Busy;
        }
        let active = inner
            .active
            .as_ref()
            .map(|a| (a.target.as_str(), a.started_at));
        if is_debounced(active, target, now) {
            return StartOutcome::Debounced;
        }
        // 張り替え: 旧子を必ず回収してから次を起動する（callback port の AddrInUse を避ける）。
        let replaced = inner.active.take().map(|mut old| {
            kill_and_reap(&mut old.child);
            old.generation
        });
        match spawn() {
            Ok(child) => {
                inner.last_generation += 1;
                let generation = inner.last_generation;
                inner.active = Some(ActiveLogin {
                    generation,
                    target: target.to_string(),
                    started_at: now,
                    child,
                });
                StartOutcome::Started {
                    generation,
                    replaced,
                }
            }
            Err(e) => {
                tracing::warn!("auth login: `vp auth login` の起動に失敗: {}", e);
                StartOutcome::SpawnFailed { replaced }
            }
        }
    }

    /// 席の試行を kill → wait して空ける。空けた試行の世代を返す（席が空なら `None`）。
    pub fn cancel(&self) -> Option<u64> {
        let mut inner = self.lock();
        let mut old = inner.active.take()?;
        kill_and_reap(&mut old.child);
        tracing::info!(
            "auth login: 待機中の `vp auth login --for {}` をキャンセル (gen {})",
            old.target,
            old.generation
        );
        Some(old.generation)
    }

    /// `generation` の試行が終わるまで待つ（超過で kill）。
    ///
    /// lock は poll の間だけ取る — 待っている間も cancel / start が席に触れる。
    /// 席が別世代になっていたら（= 外された）何もせず [`LoginEnd::Superseded`]。
    pub fn wait(&self, generation: u64, limit: Duration) -> LoginEnd {
        let deadline = Instant::now() + limit;
        loop {
            {
                let mut inner = self.lock();
                let Some(active) = inner.active.as_mut() else {
                    return LoginEnd::Superseded;
                };
                if active.generation != generation {
                    return LoginEnd::Superseded;
                }
                match active.child.try_wait() {
                    Ok(Some(status)) => {
                        inner.active = None;
                        return LoginEnd::Exited(status.success());
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            kill_and_reap(&mut active.child);
                            inner.active = None;
                            return LoginEnd::TimedOut;
                        }
                    }
                    // try_wait 自体の失敗は稀（EBADF 等）— 成否不明のまま待ち続けるより
                    // 片付けて失敗扱いで返す。
                    Err(e) => {
                        tracing::warn!("auth flow: 子プロセスの状態確認に失敗: {}", e);
                        kill_and_reap(&mut active.child);
                        inner.active = None;
                        return LoginEnd::Exited(false);
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// 席が空いているか（テスト / 診断用）。
    #[cfg(test)]
    fn is_idle(&self) -> bool {
        self.lock().active.is_none()
    }
}

/// Login フロー本体（blocking）。成功 = true（caller が `hub/reconnect` を撃つ）。
///
/// `on_phase` は待機の開始 / 終了を世代付きで知らせる（UI の「ブラウザ待機中…」表示用）。
/// 張り替えで外した旧試行の終了もここから流す（その旧試行の監視ループも流すが、
/// [`apply_auth_phase`] は同じ通知を 2 回受けても結果が変わらない）。
///
/// `vp auth login` は default browser で authorize URL を開き、localhost callback で
/// token を受けて `~/.vp/credentials.json` に保存して exit する。
pub fn run_login_blocking(target: &str, on_phase: impl Fn(AuthPhase)) -> bool {
    let vp = locate_vp_binary();
    let outcome = LOGIN.start(target, || {
        tracing::info!(
            "auth login: `vp auth login --for {}` を起動 (browser OAuth): {}",
            target,
            vp.display()
        );
        // ⚠️ 宛先を必ず渡す。省略すると env `VP_OIDC_AUDIENCE` の既定に落ちて**別の席**へ
        // 保存され、「creo に Login したのに creo の token が増えない」になる。
        Command::new(&vp)
            .args(["auth", "login", "--for", target])
            .stdin(Stdio::null())
            .spawn()
    });
    let generation = match outcome {
        StartOutcome::Started {
            generation,
            replaced,
        } => {
            if let Some(old) = replaced {
                tracing::info!("auth login: 待機中の旧試行 (gen {old}) を張り替えた");
                on_phase(AuthPhase {
                    generation: old,
                    target: None,
                });
            }
            generation
        }
        StartOutcome::Debounced => {
            tracing::info!("auth login: 同じ宛先への連打のため無視 ({target})");
            return false;
        }
        StartOutcome::Busy => {
            tracing::info!("auth login: logout の確認中のため無視");
            return false;
        }
        StartOutcome::SpawnFailed { replaced } => {
            if let Some(old) = replaced {
                on_phase(AuthPhase {
                    generation: old,
                    target: None,
                });
            }
            return false;
        }
    };
    on_phase(AuthPhase {
        generation,
        target: Some(target.to_string()),
    });
    let end = LOGIN.wait(generation, LOGIN_TIMEOUT);
    on_phase(AuthPhase {
        generation,
        target: None,
    });
    match end {
        LoginEnd::Exited(true) => {
            tracing::info!("auth login: 完了 (credentials 保存済み)");
            true
        }
        LoginEnd::Exited(false) => {
            tracing::warn!("auth login: `vp auth login` が失敗 exit した");
            false
        }
        LoginEnd::TimedOut => {
            tracing::warn!(
                "auth login: {}s 以内に完了しなかったため中断 (browser 放置?)",
                LOGIN_TIMEOUT.as_secs()
            );
            false
        }
        LoginEnd::Superseded => {
            tracing::info!("auth login: キャンセル / 張り替えで終了 (gen {generation})");
            false
        }
    }
}

/// `auth:cancel` 本体（blocking — kill した子の回収を待つ）。空けた世代の終了を `on_phase` に流す。
pub fn cancel_login_blocking(on_phase: impl Fn(AuthPhase)) {
    if let Some(generation) = LOGIN.cancel() {
        on_phase(AuthPhase {
            generation,
            target: None,
        });
    }
}

/// [`LOGOUT_IN_FLIGHT`] の RAII ガード。取得失敗 = 確認ダイアログ表示中。
/// drop で必ず解放するので、早期 return / panic 経路でもガードが残らない。
struct LogoutGuard;

impl LogoutGuard {
    fn acquire() -> Option<Self> {
        if LOGOUT_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for LogoutGuard {
    fn drop(&mut self) {
        LOGOUT_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// Logout フロー本体（blocking）。待機中の login を先に畳む → 確認ダイアログ →
/// `vp auth logout`。成功 = true。
pub fn run_logout_blocking(target: &str, on_phase: impl Fn(AuthPhase)) -> bool {
    let Some(_guard) = LogoutGuard::acquire() else {
        tracing::info!("auth logout: 既に確認ダイアログ表示中のため click を無視");
        return false;
    };
    // login 待ちと logout を並べない: 待っている間に credentials を消すと、直後に login が
    // 書き戻して「ログアウトしたのに戻っている」になる。ガード取得後なので、ここから
    // ダイアログを閉じるまで新しい login は Busy で弾かれる。
    cancel_login_blocking(&on_phase);
    // 宛先ごとに何が起きるかを文面で正直に言い分ける（「全部消える」と「1 つ切れる」は別物）。
    let description = match target {
        "hub" => {
            "hub 向けの認証情報を削除します。hub federation は匿名接続に落ちます。よろしいですか？"
        }
        "creo" => {
            "creo-memories 向けの認証情報を削除します。ACTIONS の同期が止まります。よろしいですか？"
        }
        _ => {
            "保存済みの認証情報を**すべて**削除します。hub federation は匿名接続に落ち、ACTIONS の同期も止まります。よろしいですか？"
        }
    };
    let result = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title("Creo ID からログアウト")
        .set_description(description)
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show();
    if !matches!(result, rfd::MessageDialogResult::Ok) {
        tracing::info!("auth logout: ユーザーがキャンセル");
        return false;
    }
    let vp = locate_vp_binary();
    // 空文字 = 宛先指定なし = 全部捨てる（CLI の `--for` 省略と同じ意味）。
    let mut args: Vec<&str> = vec!["auth", "logout"];
    if !target.is_empty() {
        args.push("--for");
        args.push(target);
    }
    match Command::new(&vp).args(&args).status() {
        Ok(s) if s.success() => {
            tracing::info!("auth logout: 完了 (credentials 削除済み)");
            true
        }
        Ok(s) => {
            tracing::warn!("auth logout: `vp auth logout` が失敗 exit した: {}", s);
            false
        }
        Err(e) => {
            tracing::warn!("auth logout: `vp auth logout` の起動に失敗: {}", e);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phase(generation: u64, target: Option<&str>) -> AuthPhase {
        AuthPhase {
            generation,
            target: target.map(str::to_string),
        }
    }

    fn flight(generation: u64, target: &str) -> Option<AuthInFlight> {
        Some(AuthInFlight {
            generation,
            target: target.to_string(),
        })
    }

    #[test]
    fn debounce_only_same_target_within_window() {
        let t0 = Instant::now();
        // 席が空なら捨てない
        assert!(!is_debounced(None, "hub", t0));
        // 同じ宛先・窓の内側 = 誤ダブルクリック
        assert!(is_debounced(
            Some(("hub", t0)),
            "hub",
            t0 + Duration::from_millis(200)
        ));
        // 同じ宛先でも窓の外 = やり直し（張り替え）
        assert!(!is_debounced(Some(("hub", t0)), "hub", t0 + DEBOUNCE));
        // 別の宛先は窓の内側でも張り替え
        assert!(!is_debounced(
            Some(("hub", t0)),
            "creo",
            t0 + Duration::from_millis(1)
        ));
    }

    #[test]
    fn phase_end_of_old_generation_does_not_clear_newer_flight() {
        // 張り替え: gen 2 が始まった後に gen 1 の終了が届いても、gen 2 の表示は残る
        let cur = apply_auth_phase(flight(1, "hub"), phase(2, Some("creo")));
        assert_eq!(cur, flight(2, "creo"));
        assert_eq!(
            apply_auth_phase(cur.clone(), phase(1, None)),
            flight(2, "creo")
        );
        // 自分の世代の終了なら消える
        assert_eq!(apply_auth_phase(cur, phase(2, None)), None);
        // 開始が終了より遅れて届いた古い世代は、新しい表示を上書きしない
        assert_eq!(
            apply_auth_phase(flight(3, "hub"), phase(2, Some("creo"))),
            flight(3, "hub")
        );
        // 何も無いところへの終了は何も起きない（cancel と監視ループの二重通知）
        assert_eq!(apply_auth_phase(None, phase(5, None)), None);
    }

    #[cfg(unix)]
    fn sleeper() -> std::io::Result<Child> {
        Command::new("sh").args(["-c", "sleep 30"]).spawn()
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_and_reaps_waiting_child_immediately() {
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } = reg.start("hub", sleeper) else {
            panic!("起動できなかった");
        };
        let t = Instant::now();
        assert_eq!(reg.cancel(), Some(generation));
        // cancel は kill → wait まで済ませて戻る（= `sleep 30` を待たない）
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(reg.is_idle());
        // 監視ループは外されたことを知って即座に抜ける
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Superseded);
        // 空の席の cancel は何もしない
        assert_eq!(reg.cancel(), None);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_reaps_old_child_before_spawning_new_one() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        let StartOutcome::Started {
            generation: first, ..
        } = reg.start_at("hub", t0, sleeper)
        else {
            panic!("1 本目が起動できなかった");
        };
        // 1 本目の監視ループを別スレッドで走らせておく
        let reg = std::sync::Arc::new(reg);
        let watcher = {
            let reg = reg.clone();
            std::thread::spawn(move || reg.wait(first, LOGIN_TIMEOUT))
        };
        // 別宛先の login（窓の内側でも張り替え）。spawn の時点で旧子が回収済みかを確かめる
        let outcome = reg.start_at("creo", t0 + Duration::from_millis(10), || {
            // spawn は lock の中で呼ばれる。この時点で旧試行は席から外れ、kill → wait 済み
            sleeper()
        });
        let StartOutcome::Started {
            generation: second,
            replaced,
        } = outcome
        else {
            panic!("2 本目が起動できなかった: {outcome:?}");
        };
        assert_eq!(replaced, Some(first));
        assert!(second > first);
        // 旧試行の監視ループは「外された」で抜け、2 本目の席には触れない
        assert_eq!(watcher.join().unwrap(), LoginEnd::Superseded);
        assert!(
            !reg.is_idle(),
            "旧試行の後始末が 2 本目の席を空けてはいけない"
        );
        assert_eq!(reg.cancel(), Some(second));
    }

    #[cfg(unix)]
    #[test]
    fn replaced_child_is_reaped_before_new_spawn_runs() {
        // 旧子の pid が spawn の時点で既に存在しない（= 回収済み）ことを直接見る
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        reg.start_at("hub", t0, sleeper);
        let old_pid = reg.lock().active.as_ref().unwrap().child.id();
        let outcome = reg.start_at("hub", t0 + DEBOUNCE, || {
            // kill -0 は存在確認だけ。回収済みなら失敗する
            let alive = Command::new("kill")
                .args(["-0", &old_pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(!alive, "旧子 (pid {old_pid}) が spawn 時点でまだ生きている");
            sleeper()
        });
        assert!(matches!(
            outcome,
            StartOutcome::Started {
                replaced: Some(1),
                ..
            }
        ));
        reg.cancel();
    }

    #[cfg(unix)]
    #[test]
    fn same_target_double_click_is_debounced() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        assert!(matches!(
            reg.start_at("hub", t0, sleeper),
            StartOutcome::Started {
                generation: 1,
                replaced: None
            }
        ));
        let mut spawned = false;
        let outcome = reg.start_at("hub", t0 + Duration::from_millis(300), || {
            spawned = true;
            sleeper()
        });
        assert_eq!(outcome, StartOutcome::Debounced);
        assert!(!spawned, "連打で子を起動してはいけない");
        // 1 本目は生きたまま
        assert_eq!(reg.cancel(), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn wait_reports_exit_and_kills_on_deadline() {
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", || Command::new("sh").args(["-c", "exit 0"]).spawn())
        else {
            panic!()
        };
        assert_eq!(
            reg.wait(generation, Duration::from_secs(5)),
            LoginEnd::Exited(true)
        );
        assert!(reg.is_idle());

        let StartOutcome::Started { generation, .. } =
            reg.start("creo", || Command::new("sh").args(["-c", "exit 1"]).spawn())
        else {
            panic!()
        };
        assert_eq!(
            reg.wait(generation, Duration::from_secs(5)),
            LoginEnd::Exited(false)
        );

        // 期限超過は kill して TimedOut（席が永久に塞がらない）
        let StartOutcome::Started { generation, .. } = reg.start("hub", sleeper) else {
            panic!()
        };
        assert_eq!(
            reg.wait(generation, Duration::from_millis(100)),
            LoginEnd::TimedOut
        );
        assert!(reg.is_idle());
    }

    #[test]
    fn spawn_failure_leaves_seat_empty() {
        let reg = LoginRegistry::default();
        let outcome = reg.start("hub", || Err(std::io::Error::other("no vp")));
        assert_eq!(outcome, StartOutcome::SpawnFailed { replaced: None });
        assert!(reg.is_idle());
    }
}
