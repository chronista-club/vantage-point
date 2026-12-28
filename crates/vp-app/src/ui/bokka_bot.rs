//! Bokka（歩荷くん）の Bot プレゼンス枠 — World Peek の `Machine Agent` の子ノードに住む小さな bot。
//!
//! - **計算**（純粋）: 常駐の状態・Sync・直近の `session:title`・つつき（poke）から
//!   [`BokkaMood`] を決め、拍（beat）の番号から [`BokkaPose`]（目・視線・跳ね）を、
//!   状態と巡回番号から [`BokkaSpeech`]（ひとこと）を作る。次の拍までの間合いも
//!   [`next_beat_delay`] で決める（毎フレーム描かない。最短でも `CreoMotionTokens::FAST`、待機・うたた寝は秒単位）
//! - **描画**: [`render_bokka_avatar`] が `div` だけで幾何学のシルエット（丸いボディ・背負い荷物・目）を描く。
//!   色はすべて `CreoTheme` から取る。後で Creo Editor で作った歩荷くんのアセットに差し替える時は、
//!   この関数と [`BokkaPose`] の写像だけを入れ替えればよい（状態・ひとことの計算はそのまま使える）

use std::collections::HashMap;
use std::time::Duration;

use creo_ui_gpui::{CreoMotionTokens, CreoTheme, logical_px, to_rgba};
use gpui::{AnyElement, IntoElement, ParentElement, Styled, div};
use vp_bokka::resident::{ResidentState, ResidentStatus};
use vp_chains::ChainRun;

/// 命名の航跡の chain id（`session_title_watcher::TITLE_CHAIN_ID` と同じ文字列）。
pub(crate) const TITLE_CHAIN_ID: &str = "session:title";
/// 航跡の label の頭（`Session Title · <lane>#<session>`）。
const TITLE_LABEL_PREFIX: &str = "Session Title · ";
/// 「さっき命名しました」を言う窓（完了からこの秒数まで）。
pub(crate) const RECENT_TITLE_WINDOW_SECS: u64 = 60;
/// つつかれてから待機へ戻るまで。
pub(crate) const REACT_DURATION: Duration = Duration::from_secs(3);

/// アバターの外寸（論理 px）。
pub(crate) const AVATAR_PX: f32 = 22.0;

// ── 入力（観測した事実） ───────────────────────────────────────────────────────────────────────

/// 直近の `session:title`（命名）の様子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TitleActivity {
    /// 動いていないし、最近実際に命名してもいない。
    Quiet,
    /// いま命名している（`target` = `<lane>#<session>`）。
    Naming { target: String },
    /// `ago_secs` 秒前に `target` を `title` と命名した。
    JustNamed {
        target: String,
        title: String,
        ago_secs: u64,
    },
}

/// 成功で畳まれた `session:title` の run が、実際にタイトルを付けたか。
/// daemon はスキップ（既存タイトルを維持）・変更なし・dry-run も `Succeeded` で畳むので、
/// 航跡のログ末尾の結果行（実際に付けた時だけ `→ <title>` の形）で見分ける。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TitleOutcome {
    Applied(String),
    NotApplied,
}

/// Chain worker が phase の子の出力の後に足す枠の行（完了・link・警告・recover）の頭。
const WORKER_FRAME_MARKS: [&str; 4] = ["✓", "⛓", "⚠", "⤷"];
/// `vp lane rename --auto` の 1 行出力の頭（R-Peek / `vp chain run session:title` の Apply 段）。
const RENAME_AUTO_PREFIX: &str = "[vp lane rename --auto]";

/// 命名の航跡のログ末尾から結果を読む（純粋）。末尾から worker の枠の行を飛ばし、最初の行で決める:
/// - `→ <title>`: daemon の航跡（`TitleTrace::finish`）が実際に付けた時の行
/// - `[vp lane rename --auto] <lane>#<n> → <title>`: Chain の Apply 段が実際に付けた時の行
///   （保存しなかった時は `候補: <title>（保存していません）` で `→` を含まない）
///
/// それ以外（スキップ・変更なし・dry-run など）は付けなかったとみなす。
#[must_use]
pub(crate) fn parse_title_outcome(log_tail: &str) -> TitleOutcome {
    let Some(line) = log_tail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rfind(|l| !WORKER_FRAME_MARKS.iter().any(|m| l.starts_with(m)))
    else {
        return TitleOutcome::NotApplied;
    };
    let title = if let Some(rest) = line.strip_prefix("→") {
        Some(rest)
    } else if let Some(rest) = line.strip_prefix(RENAME_AUTO_PREFIX) {
        // 保存しなかった行（`候補:`）は、候補名に矢印が含まれていても付けたとは読まない
        (!rest.contains("候補:"))
            .then(|| rest.rsplit_once(" → ").map(|(_, t)| t))
            .flatten()
    } else {
        None
    };
    title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map_or(TitleOutcome::NotApplied, |t| {
            TitleOutcome::Applied(t.to_string())
        })
}

/// 窓の中で成功した `session:title` の run（新しい順でなくてよい）。
fn recent_title_successes(
    runs: &[ChainRun],
    now_ms: u64,
) -> impl Iterator<Item = (&ChainRun, u64)> {
    let window_ms = RECENT_TITLE_WINDOW_SECS * 1000;
    runs.iter()
        .filter(|r| r.chain_id == TITLE_CHAIN_ID)
        .filter(|r| matches!(r.state, vp_chains::ChainRunState::Succeeded))
        .filter_map(|r| r.finished_at_ms.map(|t| (r, t)))
        .filter(move |(_, t)| *t <= now_ms && now_ms - *t <= window_ms)
}

/// 結果をまだ読んでいない、窓の中の成功 run（ログを読みに行く対象）。
#[must_use]
pub(crate) fn title_runs_needing_outcome<'a>(
    runs: &'a [ChainRun],
    now_ms: u64,
    known: &HashMap<String, TitleOutcome>,
) -> Vec<&'a ChainRun> {
    recent_title_successes(runs, now_ms)
        .map(|(r, _)| r)
        .filter(|r| !known.contains_key(&r.run_id))
        .collect()
}

/// 航跡の label から命名対象（`<lane>#<session>`）を取り出す。
fn title_target(label: &str) -> String {
    let target = label
        .strip_prefix(TITLE_LABEL_PREFIX)
        .unwrap_or(label)
        .trim();
    if target.is_empty() {
        "セッション".to_string()
    } else {
        target.to_string()
    }
}

/// ChainStore の run（新しい順でなくてもよい）から、直近の命名の様子を拾う。
/// 動いている run があればそれを優先し、無ければ [`RECENT_TITLE_WINDOW_SECS`] 以内に成功し、
/// `outcomes` で実際にタイトルを付けたと分かっている最新の run を返す（結果が未読・付けなかった run は数えない）。
#[must_use]
pub(crate) fn title_activity(
    runs: &[ChainRun],
    now_ms: u64,
    outcomes: &HashMap<String, TitleOutcome>,
) -> TitleActivity {
    let titles = || runs.iter().filter(|r| r.chain_id == TITLE_CHAIN_ID);
    if let Some(run) = titles()
        .filter(|r| r.state.is_active())
        .max_by_key(|r| r.created_at_ms)
    {
        return TitleActivity::Naming {
            target: title_target(&run.label),
        };
    }
    recent_title_successes(runs, now_ms)
        .filter_map(|(r, t)| match outcomes.get(&r.run_id) {
            Some(TitleOutcome::Applied(title)) => Some((r, t, title)),
            _ => None,
        })
        .max_by_key(|(_, t, _)| *t)
        .map_or(TitleActivity::Quiet, |(r, t, title)| {
            TitleActivity::JustNamed {
                target: title_target(&r.label),
                title: title.clone(),
                ago_secs: (now_ms - t) / 1000,
            }
        })
}

/// 歩荷くんの気分を決める材料。
#[derive(Debug, Clone, Copy)]
pub(crate) struct BokkaSignals<'a> {
    pub(crate) resident: Option<&'a ResidentStatus>,
    pub(crate) sync_in_flight: bool,
    pub(crate) chat_generating: bool,
    pub(crate) title: &'a TitleActivity,
    pub(crate) poked: bool,
    /// 直前の操作・設定の読み込みに失敗している。
    pub(crate) has_error: bool,
}

// ── 気分・姿勢・ひとこと ─────────────────────────────────────────────────────────────────────

/// 歩荷くんの気分（表情とモーションの種類）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BokkaMood {
    /// 待機: 静かな呼吸・まばたき・たまにきょろきょろ。
    Ready,
    /// 荷運び中: 推論の準備・同期・命名の最中。
    Working,
    /// うたた寝: 常駐が居ない・休止・停止。
    Sleeping,
    /// つつかれた: ピョコッと跳ねてこちらを見る。
    Reacting,
}

/// つつきを除いた気分（つつかれた後に何を話すかもこれで決める）。
#[must_use]
pub(crate) fn bokka_base_mood(signals: &BokkaSignals<'_>) -> BokkaMood {
    if signals.sync_in_flight
        || signals.chat_generating
        || matches!(signals.title, TitleActivity::Naming { .. })
    {
        return BokkaMood::Working;
    }
    match signals.resident.map(|s| s.state) {
        Some(ResidentState::Ready) => BokkaMood::Ready,
        Some(ResidentState::Starting) => BokkaMood::Working,
        Some(
            ResidentState::Unavailable
            | ResidentState::Disabled
            | ResidentState::Idle
            | ResidentState::Stopped,
        )
        | None => BokkaMood::Sleeping,
    }
}

/// いまの気分（つつかれていれば `Reacting`）。
#[must_use]
pub(crate) fn bokka_mood(signals: &BokkaSignals<'_>) -> BokkaMood {
    if signals.poked {
        BokkaMood::Reacting
    } else {
        bokka_base_mood(signals)
    }
}

/// 目の形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BokkaEyes {
    Open,
    /// まばたき・うたた寝。
    Closed,
    /// こちらを見る（少し大きく開く）。
    Wide,
}

/// ある拍での姿勢。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BokkaPose {
    pub(crate) eyes: BokkaEyes,
    /// 視線（-1 = 左、0 = 正面、1 = 右）。
    pub(crate) gaze: i8,
    /// ボディの持ち上がり（負で上へ。px）。
    pub(crate) lift_px: f32,
    /// 背負い荷物の持ち上がり（負で上へ。px）。
    pub(crate) pack_lift_px: f32,
    /// うたた寝の「z」を出すか。
    pub(crate) dozing_mark: bool,
}

impl BokkaPose {
    const REST: Self = Self {
        eyes: BokkaEyes::Open,
        gaze: 0,
        lift_px: 0.0,
        pack_lift_px: 0.0,
        dozing_mark: false,
    };
}

/// 待機の 1 周（6 拍）: 正面 → 息を吸う → まばたき → 左を見る → 息を吸う → 右を見る。
const READY_CYCLE: u32 = 6;
const READY_BLINK_BEAT: u32 = 2;

/// 気分と拍の番号から姿勢を決める（純粋）。
#[must_use]
pub(crate) fn bokka_pose(mood: BokkaMood, beat: u32) -> BokkaPose {
    match mood {
        BokkaMood::Ready => {
            let rest = BokkaPose::REST;
            match beat % READY_CYCLE {
                1 | 4 => BokkaPose {
                    lift_px: -0.5,
                    ..rest
                },
                READY_BLINK_BEAT => BokkaPose {
                    eyes: BokkaEyes::Closed,
                    ..rest
                },
                3 => BokkaPose { gaze: -1, ..rest },
                5 => BokkaPose { gaze: 1, ..rest },
                _ => rest,
            }
        }
        BokkaMood::Working => {
            let up = beat % 2 == 1;
            BokkaPose {
                eyes: BokkaEyes::Open,
                gaze: 1,
                lift_px: if up { -1.5 } else { 0.0 },
                pack_lift_px: if up { -2.0 } else { 0.0 },
                dozing_mark: false,
            }
        }
        BokkaMood::Sleeping => {
            let exhale = beat % 2 == 1;
            BokkaPose {
                eyes: BokkaEyes::Closed,
                gaze: 0,
                lift_px: if exhale { 0.5 } else { 0.0 },
                pack_lift_px: 0.0,
                dozing_mark: exhale,
            }
        }
        BokkaMood::Reacting => BokkaPose {
            eyes: BokkaEyes::Wide,
            gaze: 0,
            lift_px: if beat == 0 { -3.0 } else { 0.0 },
            pack_lift_px: if beat == 0 { -1.0 } else { 0.0 },
            dozing_mark: false,
        },
    }
}

/// 次の拍までの間合い（純粋）。まばたきとピョコッの戻りだけ `CreoMotionTokens` の短い時間で、
/// それ以外は秒単位で寝ている（World Peek が開いている間だけ tick を回す前提）。
#[must_use]
pub(crate) fn next_beat_delay(mood: BokkaMood, beat: u32) -> Duration {
    match mood {
        BokkaMood::Ready if beat % READY_CYCLE == READY_BLINK_BEAT => CreoMotionTokens::FAST,
        BokkaMood::Ready => Duration::from_millis(1_400),
        BokkaMood::Working => Duration::from_millis(560),
        BokkaMood::Sleeping => Duration::from_millis(2_400),
        BokkaMood::Reacting if beat == 0 => CreoMotionTokens::NORMAL,
        BokkaMood::Reacting => Duration::from_millis(900),
    }
}

/// 吹き出しのひとこと。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BokkaSpeech {
    pub(crate) text: String,
    /// 実際の出来事（直近の命名など）に結びついたひとことか。
    pub(crate) event_linked: bool,
}

impl BokkaSpeech {
    fn status(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            event_linked: false,
        }
    }

    fn event(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            event_linked: true,
        }
    }
}

/// 推論モデルの短い呼び名（`plamo-2-1b-q4.gguf` → `plamo`）。
fn short_model_name(raw: &str) -> Option<String> {
    let file = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let head = file
        .split(['-', '_', '.', ':'])
        .find(|s| !s.is_empty())?
        .trim();
    (!head.is_empty()).then(|| head.to_string())
}

/// 待機中につつかれた時の候補（`variant` で巡回）。
fn ready_lines(resident: Option<&ResidentStatus>) -> Vec<String> {
    let mut lines = Vec::new();
    let model = resident
        .and_then(|s| s.chat_model.as_deref())
        .and_then(short_model_name);
    match (model, resident.and_then(|s| s.latency_ms)) {
        (Some(m), Some(ms)) => lines.push(format!("{m} あったまってます · {ms}ms")),
        (Some(m), None) => lines.push(format!("{m} あったまってます")),
        (None, Some(ms)) => lines.push(format!("あったまってます · {ms}ms")),
        (None, None) => {}
    }
    lines.push("いつでも命名できます".to_string());
    lines.push("話題が変わったら教えますね".to_string());
    lines
}

fn pick(lines: &[&str], variant: u32) -> String {
    lines[(variant as usize) % lines.len()].to_string()
}

/// いまのひとこと（純粋）。`variant` はつつかれた回数などで、同じ状態でも言い回しを巡回させる。
#[must_use]
pub(crate) fn bokka_speech(signals: &BokkaSignals<'_>, variant: u32) -> BokkaSpeech {
    if signals.has_error && !signals.poked {
        return BokkaSpeech::status("うまく運べませんでした · 開いて確認");
    }
    if let TitleActivity::JustNamed { title, .. } = signals.title
        && bokka_base_mood(signals) != BokkaMood::Working
    {
        return BokkaSpeech::event(format!("さっき「{title}」と命名しました"));
    }
    if let TitleActivity::Naming { target } = signals.title {
        return BokkaSpeech::event(if signals.poked {
            pick(&["荷物を積んでます…", "よいしょ、運んでます…"], variant)
        } else {
            format!("{target} を命名中…")
        });
    }
    let disabled = signals
        .resident
        .is_some_and(|s| s.state == ResidentState::Disabled);
    match bokka_base_mood(signals) {
        BokkaMood::Working if signals.sync_in_flight => BokkaSpeech::status(if signals.poked {
            pick(&["荷物を積んでます…", "山小屋へ運んでます…"], variant)
        } else {
            "モデルを荷揚げ中…".to_string()
        }),
        BokkaMood::Working if signals.chat_generating => BokkaSpeech::status(if signals.poked {
            pick(&["お返事を書いてます…", "もう少しで書けます…"], variant)
        } else {
            "お返事を書いてます…".to_string()
        }),
        BokkaMood::Working => BokkaSpeech::status(if signals.poked {
            pick(&["あったまってきました…", "もうすぐ動けます…"], variant)
        } else {
            "あったまってます…".to_string()
        }),
        BokkaMood::Sleeping if disabled => BokkaSpeech::status(if signals.poked {
            pick(&["命名は OFF なので休憩中…", "呼ばれたら起きます"], variant)
        } else {
            "命名は OFF · 休憩中…".to_string()
        }),
        BokkaMood::Sleeping => BokkaSpeech::status(if signals.poked {
            pick(&["ちょっと休憩中…", "呼ばれたら起きます"], variant)
        } else {
            "ちょっと休憩中…".to_string()
        }),
        BokkaMood::Ready | BokkaMood::Reacting => {
            if signals.poked {
                let lines = ready_lines(signals.resident);
                let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                BokkaSpeech::status(pick(&refs, variant))
            } else {
                BokkaSpeech::status("いつでも命名できます")
            }
        }
    }
}

// ── 描画（GPUI） ─────────────────────────────────────────────────────────────────────────────

/// 歩荷くんのアバター（[`AVATAR_PX`] 四方）。丸いボディ・背負い荷物・目だけの幾何学シルエット。
/// 色は `CreoTheme` から導出する（ボディ = `brand_primary`、うたた寝中は `text_tertiary`、
/// 目 = `surface_surface`、荷物 = `surface_bg_emphasis` + `text_tertiary` の枠）。
pub(crate) fn render_bokka_avatar(
    mood: BokkaMood,
    pose: BokkaPose,
    theme: &CreoTheme,
) -> AnyElement {
    const BODY_PX: f32 = 15.0;
    const BODY_LEFT: f32 = 6.0;
    const BODY_TOP: f32 = 4.5;

    let body_color = if mood == BokkaMood::Sleeping {
        to_rgba(theme.text_tertiary)
    } else {
        to_rgba(theme.brand_primary)
    };
    let eye_color = to_rgba(theme.surface_surface);
    let (eye_w, eye_h) = match pose.eyes {
        BokkaEyes::Open => (2.5, 2.5),
        BokkaEyes::Closed => (3.5, 1.0),
        BokkaEyes::Wide => (3.0, 3.5),
    };
    let eye_top = 6.0 - eye_h * 0.5;
    let gaze_dx = f32::from(pose.gaze) * 1.2;
    let eye = |center_x: f32| {
        div()
            .absolute()
            .left(logical_px(center_x - eye_w * 0.5 + gaze_dx))
            .top(logical_px(eye_top))
            .w(logical_px(eye_w))
            .h(logical_px(eye_h))
            .rounded_full()
            .bg(eye_color)
    };

    let pack = div()
        .absolute()
        .left(logical_px(1.5))
        .top(logical_px(6.5 + pose.pack_lift_px))
        .w(logical_px(8.0))
        .h(logical_px(11.0))
        .rounded(logical_px(2.5))
        .bg(to_rgba(theme.surface_bg_emphasis))
        .border_1()
        .border_color(to_rgba(theme.text_tertiary));

    let body = div()
        .absolute()
        .left(logical_px(BODY_LEFT))
        .top(logical_px(BODY_TOP + pose.lift_px))
        .size(logical_px(BODY_PX))
        .rounded_full()
        .bg(body_color)
        .child(eye(BODY_PX * 0.5 - 2.8))
        .child(eye(BODY_PX * 0.5 + 2.8));

    let mut avatar = div()
        .relative()
        .flex_shrink_0()
        .size(logical_px(AVATAR_PX))
        .child(pack)
        .child(body);
    if pose.dozing_mark {
        avatar = avatar.child(
            div()
                .absolute()
                .right(logical_px(-2.0))
                .top(logical_px(-3.0))
                .text_size(logical_px(8.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child("z"),
        );
    }
    avatar.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vp_chains::ChainRunState;

    fn run(chain_id: &str, label: &str, state: ChainRunState, finished: Option<u64>) -> ChainRun {
        run_with_id("0000000000001-0000abcd", chain_id, label, state, finished)
    }

    fn run_with_id(
        run_id: &str,
        chain_id: &str,
        label: &str,
        state: ChainRunState,
        finished: Option<u64>,
    ) -> ChainRun {
        serde_json::from_value(serde_json::json!({
            "run_id": run_id,
            "chain_id": chain_id,
            "label": label,
            "repo_root": "/repo",
            "slot": chain_id,
            "phases": [],
            "state": serde_json::to_value(&state).unwrap(),
            "created_at_ms": 1,
            "finished_at_ms": finished,
        }))
        .unwrap()
    }

    fn ready(latency: Option<u64>, model: Option<&str>) -> ResidentStatus {
        let mut s = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        s.latency_ms = latency;
        s.chat_model = model.map(str::to_string);
        s
    }

    fn signals<'a>(
        resident: Option<&'a ResidentStatus>,
        title: &'a TitleActivity,
        sync: bool,
        poked: bool,
    ) -> BokkaSignals<'a> {
        BokkaSignals {
            resident,
            sync_in_flight: sync,
            chat_generating: false,
            title,
            poked,
            has_error: false,
        }
    }

    #[test]
    fn title_activity_prefers_running_then_recent_success_within_window() {
        let now = 1_000_000;
        let none = HashMap::new();
        assert_eq!(title_activity(&[], now, &none), TitleActivity::Quiet);

        let old = run(
            TITLE_CHAIN_ID,
            "Session Title · lead#1",
            ChainRunState::Succeeded,
            Some(now - 61_000),
        );
        let mut outcomes = HashMap::new();
        outcomes.insert(old.run_id.clone(), TitleOutcome::Applied("古い名前".into()));
        assert_eq!(
            title_activity(std::slice::from_ref(&old), now, &outcomes),
            TitleActivity::Quiet,
            "窓の外は数えない"
        );

        let recent = run_with_id(
            "r-recent",
            TITLE_CHAIN_ID,
            "Session Title · probe#2",
            ChainRunState::Succeeded,
            Some(now - 12_000),
        );
        assert_eq!(
            title_activity(std::slice::from_ref(&recent), now, &none),
            TitleActivity::Quiet,
            "ログをまだ読んでいない成功は「命名しました」に使わない"
        );
        assert_eq!(
            title_runs_needing_outcome(std::slice::from_ref(&recent), now, &none).len(),
            1
        );
        outcomes.insert(
            "r-recent".into(),
            TitleOutcome::Applied("設計の見直し".into()),
        );
        assert!(
            title_runs_needing_outcome(std::slice::from_ref(&recent), now, &outcomes).is_empty()
        );
        let other_chain = run(
            "bokka:sync",
            "Bokka Base · Sync",
            ChainRunState::Succeeded,
            Some(now - 1_000),
        );
        let just = TitleActivity::JustNamed {
            target: "probe#2".into(),
            title: "設計の見直し".into(),
            ago_secs: 12,
        };
        assert_eq!(
            title_activity(&[old.clone(), recent.clone(), other_chain], now, &outcomes),
            just
        );

        let skipped = run_with_id(
            "r-skipped",
            TITLE_CHAIN_ID,
            "Session Title · probe#5",
            ChainRunState::Succeeded,
            Some(now - 2_000),
        );
        outcomes.insert("r-skipped".into(), TitleOutcome::NotApplied);
        assert_eq!(
            title_activity(&[skipped, recent.clone()], now, &outcomes),
            just,
            "スキップ・変更なしで畳まれた新しい run より、実際に命名した run を言う"
        );

        let failed = run(
            TITLE_CHAIN_ID,
            "Session Title · probe#3",
            ChainRunState::Cancelled,
            Some(now - 1_000),
        );
        assert_eq!(
            title_activity(&[failed, recent.clone()], now, &outcomes),
            just,
            "失敗・キャンセルの run は「命名しました」に使わない"
        );

        let running = run(
            TITLE_CHAIN_ID,
            "Session Title · lead#4",
            ChainRunState::Running {
                phase_index: 1,
                round: 1,
                ceiling: 1,
            },
            None,
        );
        assert_eq!(
            title_activity(&[recent, running], now, &outcomes),
            TitleActivity::Naming {
                target: "lead#4".into()
            }
        );
    }

    #[test]
    fn mood_is_derived_from_resident_sync_title_and_poke() {
        let quiet = TitleActivity::Quiet;
        let rdy = ready(Some(2), None);
        assert_eq!(
            bokka_mood(&signals(Some(&rdy), &quiet, false, false)),
            BokkaMood::Ready
        );
        assert_eq!(
            bokka_mood(&signals(None, &quiet, false, false)),
            BokkaMood::Sleeping
        );
        for st in [
            ResidentState::Unavailable,
            ResidentState::Disabled,
            ResidentState::Idle,
            ResidentState::Stopped,
        ] {
            let s = ResidentStatus::new(st, "none", "");
            assert_eq!(
                bokka_mood(&signals(Some(&s), &quiet, false, false)),
                BokkaMood::Sleeping,
                "{st:?}"
            );
        }
        let starting = ResidentStatus::new(ResidentState::Starting, "llama-server", "");
        assert_eq!(
            bokka_mood(&signals(Some(&starting), &quiet, false, false)),
            BokkaMood::Working
        );
        assert_eq!(
            bokka_mood(&signals(Some(&rdy), &quiet, true, false)),
            BokkaMood::Working,
            "同期中は荷運び"
        );
        let naming = TitleActivity::Naming {
            target: "lead#1".into(),
        };
        assert_eq!(
            bokka_mood(&signals(None, &naming, false, false)),
            BokkaMood::Working,
            "命名の航跡が動いていれば常駐の状態に関わらず荷運び"
        );
        assert_eq!(
            bokka_mood(&signals(None, &quiet, true, true)),
            BokkaMood::Reacting,
            "つつかれたら何よりも先に反応する"
        );
        assert_eq!(
            bokka_base_mood(&signals(None, &quiet, true, true)),
            BokkaMood::Working
        );
    }

    #[test]
    fn pose_is_deterministic_per_beat_and_mood() {
        assert_eq!(bokka_pose(BokkaMood::Ready, 0), BokkaPose::REST);
        assert_eq!(bokka_pose(BokkaMood::Ready, 2).eyes, BokkaEyes::Closed);
        assert_eq!(bokka_pose(BokkaMood::Ready, 3).gaze, -1);
        assert_eq!(bokka_pose(BokkaMood::Ready, 5).gaze, 1);
        assert_eq!(
            bokka_pose(BokkaMood::Ready, 8),
            bokka_pose(BokkaMood::Ready, 2)
        );

        assert!(bokka_pose(BokkaMood::Working, 1).lift_px < 0.0);
        assert!(bokka_pose(BokkaMood::Working, 1).pack_lift_px < 0.0);
        assert!(bokka_pose(BokkaMood::Working, 0).lift_px.abs() < f32::EPSILON);

        for beat in 0..4 {
            assert_eq!(
                bokka_pose(BokkaMood::Sleeping, beat).eyes,
                BokkaEyes::Closed
            );
        }
        assert!(bokka_pose(BokkaMood::Sleeping, 1).dozing_mark);

        let hop = bokka_pose(BokkaMood::Reacting, 0);
        assert_eq!(hop.eyes, BokkaEyes::Wide);
        assert_eq!(hop.gaze, 0, "こちらを見る");
        assert!(hop.lift_px < 0.0, "ピョコッと跳ねる");
        assert!(bokka_pose(BokkaMood::Reacting, 1).lift_px.abs() < f32::EPSILON);
    }

    #[test]
    fn beat_delay_is_slow_except_short_recoveries() {
        assert_eq!(
            next_beat_delay(BokkaMood::Ready, READY_BLINK_BEAT),
            CreoMotionTokens::FAST
        );
        assert_eq!(
            next_beat_delay(BokkaMood::Reacting, 0),
            CreoMotionTokens::NORMAL
        );
        for mood in [
            BokkaMood::Ready,
            BokkaMood::Working,
            BokkaMood::Sleeping,
            BokkaMood::Reacting,
        ] {
            for beat in 0..12 {
                let d = next_beat_delay(mood, beat);
                assert!(
                    d >= CreoMotionTokens::FAST,
                    "{mood:?}#{beat}: 60fps のような細かい tick にしない ({d:?})"
                );
            }
        }
        assert!(next_beat_delay(BokkaMood::Sleeping, 0) >= Duration::from_secs(2));
    }

    #[test]
    fn speech_follows_state_and_rotates_variants_when_poked() {
        let quiet = TitleActivity::Quiet;
        let rdy = ready(Some(2), Some("models/plamo-2-1b-q4.gguf"));
        assert_eq!(
            bokka_speech(&signals(Some(&rdy), &quiet, false, false), 0).text,
            "いつでも命名できます"
        );
        let poked = signals(Some(&rdy), &quiet, false, true);
        assert_eq!(bokka_speech(&poked, 0).text, "plamo あったまってます · 2ms");
        assert_eq!(bokka_speech(&poked, 1).text, "いつでも命名できます");
        assert_ne!(bokka_speech(&poked, 2).text, bokka_speech(&poked, 1).text);
        assert_eq!(bokka_speech(&poked, 3), bokka_speech(&poked, 0), "巡回する");

        assert_eq!(
            bokka_speech(&signals(None, &quiet, false, false), 0).text,
            "ちょっと休憩中…"
        );
        assert_eq!(
            bokka_speech(&signals(Some(&rdy), &quiet, true, false), 0).text,
            "モデルを荷揚げ中…"
        );
        assert_eq!(
            bokka_speech(&signals(Some(&rdy), &quiet, true, true), 0).text,
            "荷物を積んでます…"
        );
        let disabled = ResidentStatus::new(ResidentState::Disabled, "none", "");
        assert!(
            bokka_speech(&signals(Some(&disabled), &quiet, false, false), 0)
                .text
                .contains("OFF")
        );
    }

    #[test]
    fn speech_links_to_recent_title_events() {
        let rdy = ready(Some(2), None);
        let just = TitleActivity::JustNamed {
            target: "probe#2".into(),
            title: "設計の見直し".into(),
            ago_secs: 5,
        };
        for poked in [false, true] {
            let sp = bokka_speech(&signals(Some(&rdy), &just, false, poked), 0);
            assert_eq!(sp.text, "さっき「設計の見直し」と命名しました");
            assert!(sp.event_linked);
        }
        let naming = TitleActivity::Naming {
            target: "lead#1".into(),
        };
        let sp = bokka_speech(&signals(Some(&rdy), &naming, false, false), 0);
        assert_eq!(sp.text, "lead#1 を命名中…");
        assert!(sp.event_linked);

        let mut err = signals(Some(&rdy), &just, false, false);
        err.has_error = true;
        assert!(bokka_speech(&err, 0).text.contains("開いて確認"));
    }

    #[test]
    fn title_outcome_reads_the_final_arrow_line_only() {
        let applied = "▶ [2/3] Generate Title (JA)\n候補: ツール一覧\n▶ [3/3] Apply Title\n→ ツール一覧・存在と件数だけ確認\n";
        assert_eq!(
            parse_title_outcome(applied),
            TitleOutcome::Applied("ツール一覧・存在と件数だけ確認".into())
        );
        // クラウドの頭脳では送信先の行が前に付く。結果は最後の行から読む。
        let cloud = "外部送信あり: 頭脳 haiku に会話の断片を送りました\n[vp lane rename --auto] lead#1 → 設計の見直し\n";
        assert_eq!(
            parse_title_outcome(cloud),
            TitleOutcome::Applied("設計の見直し".into())
        );
        let chain_applied = "▶ [3/3] Apply Title — ruby scripts/chains/steps.rb session-title-apply\n[vp lane rename --auto] lead#1 → 設計の見直し\n✓ [3/3] Apply Title (1.2s)\n⛓ link → next (r1)\n";
        assert_eq!(
            parse_title_outcome(chain_applied),
            TitleOutcome::Applied("設計の見直し".into()),
            "Chain 経由の Apply 段の出力も、worker の枠の行を飛ばして読む"
        );
        for not_applied in [
            "[vp lane rename --auto] lead#1 候補: 設計（保存していません）\n✓ [3/3] Apply Title (0.9s)",
            "[vp lane rename --auto] lead#1 候補: A → B（保存していません）\n✓ [3/3] Apply Title (0.9s)",
            "▶ [3/3] Apply Title\nスキップ（既存タイトルを維持）: SLM が答えない",
            "→ 古い候補\n変更なし（同じ名前 / 保護）: 設計",
            "dry-run（保存しない）: 設計",
            "→   ",
            "",
        ] {
            assert_eq!(
                parse_title_outcome(not_applied),
                TitleOutcome::NotApplied,
                "{not_applied:?}"
            );
        }
    }

    #[test]
    fn short_model_name_takes_the_family_head() {
        assert_eq!(
            short_model_name("/x/models/plamo-2-1b-q4.gguf").as_deref(),
            Some("plamo")
        );
        assert_eq!(short_model_name("qwen3:4b").as_deref(), Some("qwen3"));
        assert_eq!(short_model_name("  ").as_deref(), None);
    }

    #[test]
    fn chat_generating_drives_working_mood_and_speech_consistently() {
        let ready = ready(Some(4), Some("plamo-3-8b"));
        let sig = BokkaSignals {
            resident: Some(&ready),
            sync_in_flight: false,
            chat_generating: true,
            title: &TitleActivity::Quiet,
            poked: false,
            has_error: false,
        };
        assert_eq!(bokka_mood(&sig), BokkaMood::Working);
        assert_eq!(bokka_speech(&sig, 0).text, "お返事を書いてます…");

        let poked = BokkaSignals { poked: true, ..sig };
        assert_eq!(bokka_mood(&poked), BokkaMood::Reacting);
        assert_eq!(bokka_base_mood(&poked), BokkaMood::Working);
        assert_eq!(bokka_speech(&poked, 0).text, "お返事を書いてます…");
        assert_eq!(bokka_speech(&poked, 1).text, "もう少しで書けます…");

        let sync_priority = BokkaSignals {
            sync_in_flight: true,
            ..sig
        };
        assert_eq!(bokka_speech(&sync_priority, 0).text, "モデルを荷揚げ中…");
    }
}
