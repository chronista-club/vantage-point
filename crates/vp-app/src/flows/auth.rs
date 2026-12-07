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
//! - **連打**: 同じ宛先への [`DEBOUNCE`] 未満の再 click だけを誤ダブルクリックとして捨てる。
//!   起動から [`DEBOUNCE`] 未満の cancel と、cancel から [`DEBOUNCE`] 未満の login も同じ扱い
//!   （UI が先に切り替わると、ダブルクリックの 2 打目は逆向きの要求として届く）
//! - **張り替え**: それ以外の login 要求は、旧子プロセスを kill → wait（= port 解放）**してから**
//!   新しい子を spawn する。kill から spawn までを registry の lock 内で行うので、
//!   **GUI が起動した** 2 本の `vp auth login` が同時に port を取り合うことは無い
//!   （端末から手で打った `vp auth login` は席の外 — それと当たれば CLI 側が bind 失敗を出す）
//! - **キャンセル**: 席の子を kill → wait して空ける。戻った時点で port は空いている
//! - **受付順**: 要求は event loop（main thread）で受けた順に [`next_ticket`] の番号札を持つ。
//!   blocking pool の中で実行順が入れ替わっても、最後に適用した札より古い要求は捨てる
//!   （「B の login → cancel」と押したのに、cancel が先に走って B が後から起動する、を防ぐ）
//! - **成功の保全**: 外した試行が実は既に正常終了していた（credentials 保存済み）なら、
//!   その成功を記録しておき、旧試行の監視ループが [`LoginEnd::Exited`]`(true)` として拾う
//!   （caller の `hub/reconnect` が飛ばされない）
//! - **世代**: 席には単調増加の `generation` が付く。監視ループは自分の世代の席が残っている
//!   時だけ後始末する。UI 側も世代付きの phase event を [`apply_auth_phase`] で当てるので、
//!   古い試行の終了が新しい試行の「待機中」表示を消さない
//!
//! ## 実行スレッド
//! rfd の同期ダイアログと `Command` は blocking なので async context から直接呼ばない
//! （`update_flow.rs` と同じ理由）。rfd の macOS 同期ダイアログは別スレッドから呼んでも
//! 内部で main queue に marshal されるため、main の event loop が回っていれば動く。

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// 最後に適用した要求の番号札（[`next_ticket`]）。これより古い札の要求は捨てる。
    last_ticket: u64,
    /// 最後に cancel で席を空けた時のクリック時刻。キャンセルのダブルクリックの 2 打目は、
    /// UI が先に「ログイン」へ戻っていると `auth:login` として届くため、この直後の login を捨てる。
    last_cancelled_at: Option<Instant>,
    active: Option<ActiveLogin>,
    /// 外された時点で既に正常終了していた試行の世代。その試行の監視ループが
    /// [`LoginRegistry::wait`] で取り出す（取り出されるまでの数件しか溜まらない）。
    finished_ok: Vec<u64>,
}

/// ログイン待ちの席。本番は [`LOGIN`] の 1 個だけ、テストは個別に作る。
#[derive(Default)]
pub struct LoginRegistry {
    inner: Mutex<RegistryInner>,
}

/// 席から外した試行（cancel / 張り替え / logout）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retired {
    pub generation: u64,
    /// 外す前に自力で正常終了していた（credentials 保存済み）。この時は**外した側が終了の
    /// phase を流さない** — 成功を拾う旧試行の監視ループが、反映を push した後に流す
    /// （[`Retired::end_phase`]）。
    pub succeeded: bool,
}

impl Retired {
    /// 外した側が流すべき終了 phase（成功していた試行は監視ループに任せるので `None`）。
    pub fn end_phase(self) -> Option<AuthPhase> {
        (!self.succeeded).then(|| AuthPhase::ended(self.generation))
    }
}

/// [`LoginRegistry::start`] の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    /// 新しい試行を起動した。`replaced` = 張り替えで kill した旧試行。
    Started {
        generation: u64,
        replaced: Option<Retired>,
    },
    /// 同じ宛先への [`DEBOUNCE`] 未満の再 click。何もしない。
    Debounced,
    /// 後から受けた要求（cancel / 別の login）が先に適用済み。何もしない。
    Stale,
    /// logout の確認ダイアログ表示中。login は始めない。
    Busy,
    /// 子プロセスの spawn に失敗した（旧試行は既に片付いている）。
    SpawnFailed { replaced: Option<Retired> },
}

/// [`LoginRegistry::wait`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginEnd {
    /// 子が exit した（`true` = 成功 = credentials 保存済み）。
    Exited(bool),
    /// [`LOGIN_TIMEOUT`] 超過で kill した。
    TimedOut,
    /// cancel / 張り替えで席を外された（kill と回収は外した側が済ませている）。
    /// 外された時点で既に正常終了していた場合は、これではなく `Exited(true)` が返る。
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

impl AuthPhase {
    /// `generation` の試行の終了通知。
    pub fn ended(generation: u64) -> Self {
        Self {
            generation,
            target: None,
        }
    }
}

/// 本番の席（GUI プロセスに 1 個 — callback port が machine に 1 個しか無いのと対）。
pub static LOGIN: LazyLock<LoginRegistry> = LazyLock::new(LoginRegistry::default);

/// 要求の番号札の払い出し元（[`next_ticket`]）。
static TICKET: AtomicU64 = AtomicU64::new(0);

/// 要求の番号札 = 受けた順（`seq`）と受けた時刻（`received_at`）。
///
/// registry の判定（古い要求を捨てる / 連打を捨てる）は、どちらも**クリックの時点**で行う。
/// blocking pool に入った後の実行順・実行時刻で判定すると、スケジューリングの遅れで
/// 判定が変わってしまう。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub seq: u64,
    pub received_at: Instant,
}

/// 番号札を払い出す。**event loop（main thread）で IPC を受けた時点で**呼ぶ。
pub fn next_ticket() -> Ticket {
    Ticket {
        seq: TICKET.fetch_add(1, Ordering::SeqCst) + 1,
        received_at: Instant::now(),
    }
}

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

/// cancel の直後（[`DEBOUNCE`] 未満）の login か — キャンセルのダブルクリックの 2 打目。
fn is_just_after_cancel(last_cancelled_at: Option<Instant>, now: Instant) -> bool {
    last_cancelled_at.is_some_and(|t| now.saturating_duration_since(t) < DEBOUNCE)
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
///
/// 戻り値 = **kill より先に自力で正常終了していたか**。既に exit 済みの子（zombie）に送った
/// signal は終了ステータスを変えないので、`wait` が success を返せば「kill が届く前に
/// credentials を保存して exit 0 していた」と分かる。kill が勝てば signal 終了で false。
fn kill_and_reap(child: &mut Child) -> bool {
    let _ = child.kill();
    child.wait().is_ok_and(|status| status.success())
}

/// 席から外した試行を片付ける（kill → 回収）。既に正常終了していたら成功を記録する。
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

/// 席の試行を外して片付ける（席が空なら `None`）。
fn retire_active(inner: &mut RegistryInner) -> Option<Retired> {
    let old = inner.active.take()?;
    tracing::info!(
        "auth login: 待機中の `vp auth login --for {}` をキャンセル (gen {})",
        old.target,
        old.generation
    );
    Some(retire(inner, old))
}

/// 要求の番号札が、既に適用した要求より古いか（古ければ捨てる）。適用するなら札を進める。
fn admit_ticket(inner: &mut RegistryInner, ticket: Ticket) -> bool {
    if ticket.seq < inner.last_ticket {
        return false;
    }
    inner.last_ticket = ticket.seq;
    true
}

impl LoginRegistry {
    fn lock(&self) -> MutexGuard<'_, RegistryInner> {
        // 中で panic しても席の状態は壊れない（Option の出し入れだけ）ので poison は剥がす。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// login 試行を始める。席に旧試行がいれば kill → wait してから `spawn` を呼ぶ。
    ///
    /// `spawn` は lock を持ったまま呼ぶ（= 旧子の回収から新子の spawn までに、別の start が
    /// 割り込めない。新子の bind は lock の外だが、次の start は先にその新子を回収する）。
    /// 本番は `vp auth login --for <target>`、テストは `sleep` を渡す。
    ///
    /// 連打の判定と「起動時刻」はどちらも札の `received_at`（= クリックの時刻）で測る。
    pub fn start(
        &self,
        target: &str,
        ticket: Ticket,
        spawn: impl FnOnce() -> std::io::Result<Child>,
    ) -> StartOutcome {
        let now = ticket.received_at;
        let mut inner = self.lock();
        // ⚠️ logout ガードは lock の**内側**で見る。logout 側は「ガード取得 → cancel（lock を取る）」
        // の順なので、ここで false を見て spawn した試行は、必ずその後の cancel に畳まれる。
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
        // 張り替え: 旧子を必ず回収してから次を起動する（callback port の AddrInUse を避ける）。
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

    /// 席の試行を kill → wait して空ける。空けた試行を返す（席が空 / 札が古い なら `None`）。
    ///
    /// 起動から [`DEBOUNCE`] 未満の cancel も捨てる — ダブルクリックの 2 打目は、UI が先に
    /// 「キャンセル」へ変わっていると `auth:login` ではなく `auth:cancel` として届くため
    /// （login 側の連打判定だけでは、起動したばかりの試行を 2 打目が畳んでしまう）。
    /// 「起動から」は、login と cancel それぞれのクリック時刻（札の `received_at`）の差で測る。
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

    /// logout 用: **札の新旧に関わらず**席を空け、札は進める。
    ///
    /// - 無条件に畳む: logout は「login 待ちと並べない」排他の約束で、意図の新旧を比べる対象では
    ///   ない（札で弾くと、実行順が逆転した時に login を生かしたまま credentials を消してしまう）。
    ///   logout の確認ダイアログはモーダルなので、「logout の直後に押した login」を潰す実害は無い
    /// - 札は進める: logout より前に受けた login が、logout の**後に**実行されて蘇らないように
    pub fn cancel_for_logout(&self, ticket: Ticket) -> Option<Retired> {
        let mut inner = self.lock();
        inner.last_ticket = inner.last_ticket.max(ticket.seq);
        retire_active(&mut inner)
    }

    /// 札だけを進める（2 つ目の logout がダイアログの二重表示ガードで弾かれた時）。
    /// 弾かれた logout も「それより前に受けた login を蘇らせない」約束は守る。
    pub fn advance_ticket(&self, ticket: Ticket) {
        let mut inner = self.lock();
        inner.last_ticket = inner.last_ticket.max(ticket.seq);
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
                if inner.active.as_ref().map(|a| a.generation) != Some(generation) {
                    // 外された。外した側が「既に正常終了していた」と記録していれば成功として返す。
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
                            // 期限ちょうどに exit 0 していたなら成功として拾う（kill が負けた）。
                            let finished_ok = kill_and_reap(&mut active.child);
                            inner.active = None;
                            return if finished_ok {
                                LoginEnd::Exited(true)
                            } else {
                                LoginEnd::TimedOut
                            };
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

/// Login フロー本体（blocking）。
///
/// 戻り値 `Some(generation)` = 成功（credentials 保存済み）。**この時だけ終了の phase を
/// まだ流していない** — caller が `hub/reconnect` と activity の引き直しを push した後に
/// `generation` の終了を流す（[`AuthPhase::ended`]）。先に流すと、新しい `auth_targets` が
/// 届くまでの間ボタンが一瞬「ログイン」に戻る。`None` = 失敗 / キャンセル / 連打 / 古い札で、
/// 終了の phase は流し済み。
///
/// `ticket` = 要求を受けた順の番号札（[`next_ticket`]、event loop で振る）。
/// `on_phase` は待機の開始 / 終了を世代付きで知らせる（UI の「ブラウザ待機中…」表示用）。
/// 張り替えで外した旧試行の終了もここから流す（その旧試行の監視ループも流すが、
/// [`apply_auth_phase`] は同じ通知を 2 回受けても結果が変わらない）。
///
/// `vp auth login` は default browser で authorize URL を開き、localhost callback で
/// token を受けて `~/.vp/credentials.json` に保存して exit する。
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
            // 終了の phase は caller が反映後に流す（上の doc）。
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

/// `auth:cancel` 本体（blocking — kill した子の回収を待つ）。空けた試行の終了を `on_phase` に流す。
///
/// 空けた試行が実は既に成功していた場合は流さない — その監視ループが `Some(generation)` を
/// 返し、caller が反映を push した後に流す（[`Retired::end_phase`]）。
pub fn cancel_login_blocking(ticket: Ticket, on_phase: impl Fn(AuthPhase)) {
    if let Some(end) = LOGIN.cancel(ticket).and_then(Retired::end_phase) {
        on_phase(end);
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
///
/// `ticket` = 受付順の番号札。畳むのは札に関わらず行い、札は進める
/// （[`LoginRegistry::cancel_for_logout`]）。
pub fn run_logout_blocking(target: &str, ticket: Ticket, on_phase: impl Fn(AuthPhase)) -> bool {
    let Some(_guard) = LogoutGuard::acquire() else {
        tracing::info!("auth logout: 既に確認ダイアログ表示中のため click を無視");
        // 弾いても札は進める — この logout より前に受けた login が後から蘇らないように。
        LOGIN.advance_ticket(ticket);
        return false;
    };
    // login 待ちと logout を並べない: 待っている間に credentials を消すと、直後に login が
    // 書き戻して「ログアウトしたのに戻っている」になる。ガード取得後なので、ここから
    // ダイアログを閉じるまで新しい login は Busy で弾かれる。
    if let Some(end) = LOGIN.cancel_for_logout(ticket).and_then(Retired::end_phase) {
        on_phase(end);
    }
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

    fn tk(seq: u64, received_at: Instant) -> Ticket {
        Ticket { seq, received_at }
    }

    /// 連打の窓を過ぎた時刻（cancel は起動直後だと誤クリックとして捨てられる）。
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
        // cancel は kill → wait まで済ませて戻る（= `sleep 30` を待たない）
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(reg.is_idle());
        // 監視ループは外されたことを知って即座に抜ける
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Superseded);
        // 空の席の cancel は何もしない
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
        // 1 本目の監視ループを別スレッドで走らせておく（張り替えの前後どちらで見ても同じ結果になる）
        let watcher = {
            let reg = reg.clone();
            std::thread::spawn(move || reg.wait(first, LOGIN_TIMEOUT))
        };
        // 別宛先の login は窓の内側でも張り替え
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
        // 旧試行の監視ループは「外された」で抜け、2 本目の席には触れない
        assert_eq!(watcher.join().unwrap(), LoginEnd::Superseded);
        assert!(
            !reg.is_idle(),
            "旧試行の後始末が 2 本目の席を空けてはいけない"
        );
        // 2 本目の起動時刻は t0 + 10ms で記録してあるので、窓はそこから測る
        let after_second = t0 + Duration::from_millis(10) + DEBOUNCE;
        assert_eq!(
            reg.cancel(tk(3, after_second)).map(|r| r.generation),
            Some(second)
        );
    }

    #[cfg(unix)]
    #[test]
    fn replaced_child_is_reaped_before_new_spawn_runs() {
        // 旧子の pid が spawn の時点で既に存在しない（= 回収済み）ことを直接見る
        let reg = LoginRegistry::default();
        let t0 = Instant::now();
        reg.start("hub", tk(1, t0), sleeper);
        let old_pid = reg.lock().active.as_ref().unwrap().child.id();
        let outcome = reg.start("hub", tk(2, t0 + DEBOUNCE), || {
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
                replaced: Some(Retired {
                    generation: 1,
                    succeeded: false
                }),
                ..
            }
        ));
        // 後始末: 2 本目の起動（t0 + DEBOUNCE）から窓を過ぎた時刻で畳む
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
        // 1 本目は生きたまま
        assert_eq!(reg.cancel(tk(3, later())).map(|r| r.generation), Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn requests_executed_out_of_order_keep_the_last_received_intent() {
        // 受けた順: A の login(1) → B の login(2) → cancel(3)。blocking pool で
        // cancel(3) が B の login(2) より先に走っても、B が後から起動してはいけない。
        // 時刻は窓（DEBOUNCE）の倍数で離して置き、連打の判定に掛からないようにする。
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
        // 古い札の cancel も、新しい試行を畳まない
        reg.start("hub", tk(5, at(3)), sleeper);
        assert_eq!(reg.cancel(tk(4, at(4))).map(|r| r.generation), None);
        assert!(!reg.is_idle());
        reg.cancel(tk(6, at(5)));
    }

    #[cfg(unix)]
    #[test]
    fn success_that_beat_the_cancel_is_still_reported() {
        // 子が exit 0（= credentials 保存済み）した後、監視ループが拾う前に cancel が入った。
        // 旧監視ループは「外された」ではなく成功を返す（caller の hub/reconnect が飛ばない）。
        let reg = LoginRegistry::default();
        let StartOutcome::Started { generation, .. } =
            reg.start("hub", tk(1, Instant::now()), || {
                Command::new("sh").args(["-c", "exit 0"]).spawn()
            })
        else {
            panic!()
        };
        // 子が確実に終わるまで待つ。監視ループ（wait）は呼ばない = まだ拾っていない状態。
        // try_wait は終了ステータスを Child に控えるので、後の kill → wait も同じ exit 0 を返す。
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
        // 外した側は終了 phase を流さない（成功を拾う監視ループが反映の後に流す）
        assert_eq!(retired.end_phase(), None);
        assert_eq!(reg.wait(generation, LOGIN_TIMEOUT), LoginEnd::Exited(true));
        // 記録は 1 回で取り出される（溜まらない）
        assert!(reg.lock().finished_ok.is_empty());

        // kill が勝った（まだ待っていた）試行は成功扱いにしない
        // （cancel 直後の login は連打として捨てられるので、窓の外の時刻で受けたことにする）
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
        // 受けた順: logout(1) → login(2)、実行順: login(2) → logout(1)。logout は札を見ずに
        // login を畳む（login を生かしたまま credentials を消さない）。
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
        // ダブルクリックの 2 打目が「キャンセル」に変わったボタンへ当たった: 起動したばかりの
        // 試行を畳まない。窓を過ぎた cancel は効く。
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
        // キャンセルのダブルクリック: 1 打目で席が空き、UI が「ログイン」へ戻った所に 2 打目が
        // auth:login として届く。browser を開き直さない。窓を過ぎた login は効く。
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
        // 2 打目は起動の 200ms 後に受けたが、blocking pool で実行されたのは 900ms 後。
        // 判定は受けた時刻で行うので、やはり誤クリックとして捨てる。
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
        // 受けた順: logout(1) → login(2) → logout(3)。logout(3) がダイアログの二重表示ガードで
        // 弾かれても札は進むので、後から走った login(2) は起動しない。
        let reg = LoginRegistry::default();
        reg.advance_ticket(tk(3, Instant::now()));
        let outcome = reg.start("hub", tk(2, Instant::now()), || {
            Err(std::io::Error::other("起動してはいけない"))
        });
        assert_eq!(outcome, StartOutcome::Stale);
    }

    #[test]
    fn login_received_before_logout_does_not_revive_after_it() {
        // 受けた順: login(1) → logout(2)、実行順: logout(2) → login(1)。logout が札を進めるので、
        // 後から走った古い login は起動しない。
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

        // 期限超過は kill して TimedOut（席が永久に塞がらない）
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
}
