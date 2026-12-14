//! Chronista Hub / Creo Memories のサービス連携（Login / Logout / Cancel）フロー。`vp auth login` は固定 callback port を bind するので、
//! ログイン待ちは席 1 つで持ち、張り替え・キャンセルは旧子を kill → wait（port 解放）してから進める。
//! 要求の新旧と連打は event loop で受けた時点の番号札で判定する（blocking pool の実行順は入れ替わる）。

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::daemon::launcher::locate_vp_binary;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

const DEBOUNCE: Duration = Duration::from_millis(800);

const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct ActiveLogin {
    generation: u64,
    target: String,
    started_at: Instant,
    child: Child,
}

#[derive(Default)]
struct RegistryInner {
    last_generation: u64,
    last_ticket: u64,
    last_cancelled_at: Option<Instant>,
    active: Option<ActiveLogin>,
    finished_ok: Vec<u64>,
}

#[derive(Default)]
pub struct LoginRegistry {
    inner: Mutex<RegistryInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retired {
    pub generation: u64,
    pub succeeded: bool,
}

impl Retired {
    pub fn end_phase(self) -> Option<AuthPhase> {
        (!self.succeeded).then(|| AuthPhase::ended(self.generation))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Started {
        generation: u64,
        replaced: Option<Retired>,
    },
    Debounced,
    Stale,
    Busy,
    SpawnFailed {
        replaced: Option<Retired>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginEnd {
    Exited(bool),
    TimedOut,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthInFlight {
    pub generation: u64,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPhase {
    pub generation: u64,
    pub target: Option<String>,
}

impl AuthPhase {
    pub fn ended(generation: u64) -> Self {
        Self {
            generation,
            target: None,
        }
    }
}

pub static LOGIN: LazyLock<LoginRegistry> = LazyLock::new(LoginRegistry::default);

static TICKET: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub seq: u64,
    pub received_at: Instant,
}

pub fn next_ticket() -> Ticket {
    Ticket {
        seq: TICKET.fetch_add(1, Ordering::SeqCst) + 1,
        received_at: Instant::now(),
    }
}

static LOGOUT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn is_debounced(active: Option<(&str, Instant)>, target: &str, now: Instant) -> bool {
    match active {
        Some((t, started_at)) => {
            t == target && now.saturating_duration_since(started_at) < DEBOUNCE
        }
        None => false,
    }
}

fn is_just_after_cancel(last_cancelled_at: Option<Instant>, now: Instant) -> bool {
    last_cancelled_at.is_some_and(|t| now.saturating_duration_since(t) < DEBOUNCE)
}

/// 終了は表示中の世代と一致する時だけ消す — 遅れて届いた旧試行の終了が新しい「待機中」を消さないため。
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

/// 戻り値 = kill より先に自力で正常終了していたか。exit 済みの子への signal は終了ステータスを変えないので、
/// `wait` が success なら kill 前に credentials を保存していたと分かる。
fn kill_and_reap(child: &mut Child) -> bool {
    let _ = child.kill();
    child.wait().is_ok_and(|status| status.success())
}

fn retire(inner: &mut RegistryInner, mut old: ActiveLogin) -> Retired {
    let succeeded = kill_and_reap(&mut old.child);
    if succeeded {
        inner.finished_ok.push(old.generation);
    }
    Retired {
        generation: old.generation,
        succeeded,
    }
}

fn retire_active(inner: &mut RegistryInner) -> Option<Retired> {
    let old = inner.active.take()?;
    tracing::info!(
        "auth login: 待機中の `vp auth login --for {}` をキャンセル (gen {})",
        old.target,
        old.generation
    );
    Some(retire(inner, old))
}

fn admit_ticket(inner: &mut RegistryInner, ticket: Ticket) -> bool {
    if ticket.seq < inner.last_ticket {
        return false;
    }
    inner.last_ticket = ticket.seq;
    true
}

impl LoginRegistry {
    fn lock(&self) -> MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `spawn` は lock を持ったまま呼ぶ — 旧子の回収から新子の spawn までに別の start を割り込ませない。
    pub fn start(
        &self,
        target: &str,
        ticket: Ticket,
        spawn: impl FnOnce() -> std::io::Result<Child>,
    ) -> StartOutcome {
        let now = ticket.received_at;
        let mut inner = self.lock();
        // logout ガードは lock の内側で見る。logout 側は「ガード取得 → cancel（lock）」の順なので、
        // ここで false を見て spawn した試行は必ずその後の cancel に畳まれる。
        if LOGOUT_IN_FLIGHT.load(Ordering::SeqCst) {
            return StartOutcome::Busy;
        }
        if !admit_ticket(&mut inner, ticket) {
            return StartOutcome::Stale;
        }
        let active = inner
            .active
            .as_ref()
            .map(|a| (a.target.as_str(), a.started_at));
        if is_debounced(active, target, now) || is_just_after_cancel(inner.last_cancelled_at, now) {
            return StartOutcome::Debounced;
        }
        let replaced = inner.active.take().map(|old| retire(&mut inner, old));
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

    /// 起動直後の cancel も捨てる — UI が先に「キャンセル」に変わるとダブルクリックの 2 打目は cancel で届く。
    pub fn cancel(&self, ticket: Ticket) -> Option<Retired> {
        let mut inner = self.lock();
        let started_at = inner.active.as_ref().map(|a| a.started_at);
        if started_at.is_some_and(|t| ticket.received_at.saturating_duration_since(t) < DEBOUNCE) {
            tracing::info!("auth login: 起動直後の cancel のため無視（ダブルクリックの 2 打目）");
            return None;
        }
        if !admit_ticket(&mut inner, ticket) {
            return None;
        }
        let retired = retire_active(&mut inner);
        if retired.is_some() {
            inner.last_cancelled_at = Some(ticket.received_at);
        }
        retired
    }

    /// logout は札の新旧に関わらず席を空け、札は進める（札で弾くと login を生かしたまま credentials を消しうる）。
    pub fn cancel_for_logout(&self, ticket: Ticket) -> Option<Retired> {
        let mut inner = self.lock();
        inner.last_ticket = inner.last_ticket.max(ticket.seq);
        retire_active(&mut inner)
    }

    pub fn advance_ticket(&self, ticket: Ticket) {
        let mut inner = self.lock();
        inner.last_ticket = inner.last_ticket.max(ticket.seq);
    }

    pub fn wait(&self, generation: u64, limit: Duration) -> LoginEnd {
        let deadline = Instant::now() + limit;
        loop {
            {
                let mut inner = self.lock();
                if inner.active.as_ref().map(|a| a.generation) != Some(generation) {
                    if let Some(i) = inner.finished_ok.iter().position(|g| *g == generation) {
                        inner.finished_ok.swap_remove(i);
                        return LoginEnd::Exited(true);
                    }
                    return LoginEnd::Superseded;
                }
                let Some(active) = inner.active.as_mut() else {
                    return LoginEnd::Superseded;
                };
                match active.child.try_wait() {
                    Ok(Some(status)) => {
                        inner.active = None;
                        return LoginEnd::Exited(status.success());
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let finished_ok = kill_and_reap(&mut active.child);
                            inner.active = None;
                            return if finished_ok {
                                LoginEnd::Exited(true)
                            } else {
                                LoginEnd::TimedOut
                            };
                        }
                    }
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

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        self.lock().active.is_none()
    }
}

/// `Some(generation)` の時だけ終了 phase を未送出 — caller が reconnect と activity 反映の後に流す
/// （先に流すとボタンが一瞬「連携する」に戻る）。
pub fn run_login_blocking(
    target: &str,
    ticket: Ticket,
    on_phase: impl Fn(AuthPhase),
) -> Option<u64> {
    let vp = locate_vp_binary();
    let outcome = LOGIN.start(target, ticket, || {
        tracing::info!(
            "auth login: `vp auth login --for {}` を起動 (browser OAuth): {}",
            target,
            vp.display()
        );
        // 宛先を必ず渡す。省略すると env の既定 audience に保存され、別の宛先の token になる。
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
                tracing::info!(
                    "auth login: 待機中の旧試行 (gen {}) を張り替えた",
                    old.generation
                );
                if let Some(end) = old.end_phase() {
                    on_phase(end);
                }
            }
            generation
        }
        StartOutcome::Debounced => {
            tracing::info!("auth login: 同じ宛先への連打のため無視 ({target})");
            return None;
        }
        StartOutcome::Stale => {
            tracing::info!("auth login: 後から受けた要求が適用済みのため無視 ({target})");
            return None;
        }
        StartOutcome::Busy => {
            tracing::info!("auth login: logout の確認中のため無視");
            return None;
        }
        StartOutcome::SpawnFailed { replaced } => {
            if let Some(end) = replaced.and_then(Retired::end_phase) {
                on_phase(end);
            }
            return None;
        }
    };
    on_phase(AuthPhase {
        generation,
        target: Some(target.to_string()),
    });
    let end = LOGIN.wait(generation, LOGIN_TIMEOUT);
    match end {
        LoginEnd::Exited(true) => {
            tracing::info!("auth login: 完了 (credentials 保存済み)");
            return Some(generation);
        }
        LoginEnd::Exited(false) => {
            tracing::warn!("auth login: `vp auth login` が失敗 exit した");
        }
        LoginEnd::TimedOut => {
            tracing::warn!(
                "auth login: {}s 以内に完了しなかったため中断 (browser 放置?)",
                LOGIN_TIMEOUT.as_secs()
            );
        }
        LoginEnd::Superseded => {
            tracing::info!("auth login: キャンセル / 張り替えで終了 (gen {generation})");
        }
    }
    on_phase(AuthPhase::ended(generation));
    None
}

pub fn cancel_login_blocking(ticket: Ticket, on_phase: impl Fn(AuthPhase)) {
    if let Some(end) = LOGIN.cancel(ticket).and_then(Retired::end_phase) {
        on_phase(end);
    }
}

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

const LOGOUT_DIALOG_TITLE: &str = "サービス連携の解除";

fn logout_dialog_description(target: &str) -> &'static str {
    match target {
        "hub" => "Chronista Hub の連携を解除します。Hub 接続は匿名状態になります。よろしいですか？",
        "creo" => "Creo Memories の連携を解除します。Actions の同期が止まります。よろしいですか？",
        _ => {
            "Chronista Hub と Creo Memories の連携をすべて解除します。Hub 接続は匿名状態になり、Actions の同期も止まります。よろしいですか？"
        }
    }
}

pub fn run_logout_blocking(target: &str, ticket: Ticket, on_phase: impl Fn(AuthPhase)) -> bool {
    let Some(_guard) = LogoutGuard::acquire() else {
        tracing::info!("auth logout: 既に確認ダイアログ表示中のため click を無視");
        LOGIN.advance_ticket(ticket);
        return false;
    };
    // login 待ちと logout を並べない: 待っている間に消した credentials を直後の login が書き戻す。
    if let Some(end) = LOGIN.cancel_for_logout(ticket).and_then(Retired::end_phase) {
        on_phase(end);
    }
    let description = logout_dialog_description(target);
    let result = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title(LOGOUT_DIALOG_TITLE)
        .set_description(description)
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show();
    if !matches!(result, rfd::MessageDialogResult::Ok) {
        tracing::info!("auth logout: ユーザーがキャンセル");
        return false;
    }
    let vp = locate_vp_binary();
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

    fn tk(seq: u64, received_at: Instant) -> Ticket {
        Ticket { seq, received_at }
    }

    #[cfg(unix)]
    fn later() -> Instant {
        Instant::now() + DEBOUNCE
    }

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
        assert!(!is_debounced(None, "hub", t0));
        assert!(is_debounced(
            Some(("hub", t0)),
            "hub",
            t0 + Duration::from_millis(200)
        ));
        assert!(!is_debounced(Some(("hub", t0)), "hub", t0 + DEBOUNCE));
        assert!(!is_debounced(
            Some(("hub", t0)),
            "creo",
            t0 + Duration::from_millis(1)
        ));
    }

    #[test]
    fn phase_end_of_old_generation_does_not_clear_newer_flight() {
        let cur = apply_auth_phase(flight(1, "hub"), phase(2, Some("creo")));
        assert_eq!(cur, flight(2, "creo"));
        assert_eq!(
            apply_auth_phase(cur.clone(), phase(1, None)),
            flight(2, "creo")
        );
        assert_eq!(apply_auth_phase(cur, phase(2, None)), None);
        assert_eq!(
            apply_auth_phase(flight(3, "hub"), phase(2, Some("creo"))),
            flight(3, "hub")
        );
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
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(1, Instant::now()), sleeper)
        else {
            panic!("起動できなかった");
        };
        let t = Instant::now();
        assert_eq!(
            reg.cancel(tk(2, later())).map(|r| r.generation),
            Some(generation)
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(reg.is_idle());
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Superseded);
        assert_eq!(reg.cancel(tk(3, later())).map(|r| r.generation), None);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_supersedes_old_attempt_without_touching_new_seat() {
        let reg = std::sync::Arc::new(LoginRegistry::default());
        let t0 = Instant::now();
        let StartOutcome::Started {
            generation: first, ..
        } = reg.start("hub", tk(1, t0), sleeper)
        else {
            panic!("1 本目が起動できなかった");
        };
        let watcher = {
            let reg = reg.clone();
            std::thread::spawn(move || reg.wait(first, LOGIN_TIMEOUT))
        };
        let outcome = reg.start("creo", tk(2, t0 + Duration::from_millis(10)), sleeper);
        let StartOutcome::Started {
            generation: second,
            replaced,
        } = outcome
        else {
            panic!("2 本目が起動できなかった: {outcome:?}");
        };
        assert_eq!(
            replaced,
            Some(Retired {
                generation: first,
                succeeded: false
            })
        );
        assert!(second > first);
        assert_eq!(watcher.join().unwrap(), LoginEnd::Superseded);
        assert!(
            !reg.is_idle(),
            "旧試行の後始末が 2 本目の席を空けてはいけない"
        );
        let after_second = t0 + Duration::from_millis(10) + DEBOUNCE;
        assert_eq!(
            reg.cancel(tk(3, after_second)).map(|r| r.generation),
            Some(second)
        );
    }

    #[cfg(unix)]
    #[test]
    fn replaced_child_is_reaped_before_new_spawn_runs() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        reg.start("hub", tk(1, t0), sleeper);
        let old_pid = reg.lock().active.as_ref().unwrap().child.id();
        let outcome = reg.start("hub", tk(2, t0 + DEBOUNCE), || {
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
                replaced: Some(Retired {
                    generation: 1,
                    succeeded: false
                }),
                ..
            }
        ));
        assert!(reg.cancel(tk(3, t0 + DEBOUNCE * 2)).is_some());
        assert!(reg.is_idle());
    }

    #[cfg(unix)]
    #[test]
    fn same_target_double_click_is_debounced() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        assert!(matches!(
            reg.start("hub", tk(1, t0), sleeper),
            StartOutcome::Started {
                generation: 1,
                replaced: None
            }
        ));
        let mut spawned = false;
        let outcome = reg.start("hub", tk(2, t0 + Duration::from_millis(300)), || {
            spawned = true;
            sleeper()
        });
        assert_eq!(outcome, StartOutcome::Debounced);
        assert!(!spawned, "連打で子を起動してはいけない");
        assert_eq!(reg.cancel(tk(3, later())).map(|r| r.generation), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn requests_executed_out_of_order_keep_the_last_received_intent() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        let at = |n: u32| t0 + DEBOUNCE * n;
        reg.start("hub", tk(1, at(0)), sleeper);
        assert_eq!(reg.cancel(tk(3, at(1))).map(|r| r.generation), Some(1));
        let mut spawned = false;
        let outcome = reg.start("creo", tk(2, at(2)), || {
            spawned = true;
            sleeper()
        });
        assert_eq!(outcome, StartOutcome::Stale);
        assert!(!spawned && reg.is_idle());
        reg.start("hub", tk(5, at(3)), sleeper);
        assert_eq!(reg.cancel(tk(4, at(4))).map(|r| r.generation), None);
        assert!(!reg.is_idle());
        reg.cancel(tk(6, at(5)));
    }

    #[cfg(unix)]
    #[test]
    fn success_that_beat_the_cancel_is_still_reported() {
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(1, Instant::now()), || {
                Command::new("sh").args(["-c", "exit 0"]).spawn()
            })
        else {
            panic!()
        };
        while reg
            .lock()
            .active
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let retired = reg.cancel(tk(2, later())).expect("席に試行がいたはず");
        assert_eq!(
            retired,
            Retired {
                generation,
                succeeded: true
            }
        );
        assert_eq!(retired.end_phase(), None);
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Exited(true));
        assert!(reg.lock().finished_ok.is_empty());

        let t1 = later() + DEBOUNCE;
        let StartOutcome::Started { generation, .. } = reg.start("hub", tk(3, t1), sleeper) else {
            panic!()
        };
        reg.cancel(tk(4, t1 + DEBOUNCE));
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Superseded);
    }

    #[cfg(unix)]
    #[test]
    fn logout_cancel_ignores_tickets() {
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(2, Instant::now()), sleeper)
        else {
            panic!()
        };
        let retired = reg
            .cancel_for_logout(tk(1, Instant::now()))
            .expect("待機中の login を畳むはず");
        assert_eq!(retired.generation, generation);
        assert_eq!(retired.end_phase(), Some(AuthPhase::ended(generation)));
        assert!(reg.is_idle());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_right_after_start_is_a_double_click() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        let StartOutcome::Started { generation, .. } = reg.start("hub", tk(1, t0), sleeper) else {
            panic!()
        };
        assert_eq!(reg.cancel(tk(2, t0 + Duration::from_millis(300))), None);
        assert!(!reg.is_idle());
        assert_eq!(
            reg.cancel(tk(3, t0 + DEBOUNCE)).map(|r| r.generation),
            Some(generation)
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_right_after_cancel_is_a_double_click() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        reg.start("hub", tk(1, t0), sleeper);
        let t1 = t0 + DEBOUNCE;
        assert!(reg.cancel(tk(2, t1)).is_some());
        let mut spawned = false;
        let outcome = reg.start("hub", tk(3, t1 + Duration::from_millis(300)), || {
            spawned = true;
            sleeper()
        });
        assert_eq!(outcome, StartOutcome::Debounced);
        assert!(!spawned && reg.is_idle());
        assert!(matches!(
            reg.start("hub", tk(4, t1 + DEBOUNCE), sleeper),
            StartOutcome::Started { .. }
        ));
        reg.cancel(tk(5, t1 + DEBOUNCE + DEBOUNCE));
    }

    #[cfg(unix)]
    #[test]
    fn delayed_double_click_cancel_is_judged_by_receive_time() {
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        reg.start("hub", tk(1, t0), sleeper);
        std::thread::sleep(DEBOUNCE + Duration::from_millis(100));
        assert_eq!(reg.cancel(tk(2, t0 + Duration::from_millis(200))), None);
        assert!(!reg.is_idle());
        reg.cancel(tk(3, later()));
    }

    #[test]
    fn rejected_double_logout_still_advances_the_ticket() {
        let reg = LoginRegistry::default();
        reg.advance_ticket(tk(3, Instant::now()));
        let outcome = reg.start("hub", tk(2, Instant::now()), || {
            Err(std::io::Error::other("起動してはいけない"))
        });
        assert_eq!(outcome, StartOutcome::Stale);
    }

    #[test]
    fn login_received_before_logout_does_not_revive_after_it() {
        let reg = LoginRegistry::default();
        assert_eq!(reg.cancel_for_logout(tk(2, Instant::now())), None);
        let mut spawned = false;
        let outcome = reg.start("hub", tk(1, Instant::now()), || {
            spawned = true;
            Err(std::io::Error::other("起動してはいけない"))
        });
        assert_eq!(outcome, StartOutcome::Stale);
        assert!(!spawned);
    }

    #[cfg(unix)]
    #[test]
    fn wait_reports_exit_and_kills_on_deadline() {
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(1, Instant::now()), || {
                Command::new("sh").args(["-c", "exit 0"]).spawn()
            })
        else {
            panic!()
        };
        assert_eq!(
            reg.wait(generation, Duration::from_secs(5)),
            LoginEnd::Exited(true)
        );
        assert!(reg.is_idle());

        let StartOutcome::Started { generation, .. } =
            reg.start("creo", tk(2, Instant::now()), || {
                Command::new("sh").args(["-c", "exit 1"]).spawn()
            })
        else {
            panic!()
        };
        assert_eq!(
            reg.wait(generation, Duration::from_secs(5)),
            LoginEnd::Exited(false)
        );

        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(3, Instant::now()), sleeper)
        else {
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
        let outcome = reg.start("hub", tk(1, Instant::now()), || {
            Err(std::io::Error::other("no vp"))
        });
        assert_eq!(outcome, StartOutcome::SpawnFailed { replaced: None });
        assert!(reg.is_idle());
    }

    #[test]
    fn logout_dialog_uses_service_integration_vocabulary() {
        assert_eq!(LOGOUT_DIALOG_TITLE, "サービス連携の解除");
        let hub = logout_dialog_description("hub");
        assert!(hub.contains("Chronista Hub") && hub.contains("連携を解除"));
        let creo = logout_dialog_description("creo");
        assert!(creo.contains("Creo Memories") && creo.contains("連携を解除"));
        let all = logout_dialog_description("");
        assert!(
            all.contains("Chronista Hub")
                && all.contains("Creo Memories")
                && all.contains("連携")
                && !all.contains("**")
        );
    }
}
