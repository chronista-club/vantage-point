//! agy（Antigravity）の chat で、枠切れと未ログインを案内する帯。
//!
//! agy の使用枠は Gemini と Claude/GPT の 2 系統に分かれ、片方を使い切っても、もう片方は動く。
//! 選択中のモデルの系統が切れた時に、別の系統のモデルを session の候補から選んで切り替えボタンにする。

use creo_ui_gpui::{CreoButton, CreoButtonSize, CreoButtonVariant, logical_px, tokens};
use gpui::{
    AnyElement, ClipboardItem, Context, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::engine_strip::{EngineChipApply, apply_engine_chip};
use super::model::{AcpConfigChoice, AcpConfigOption, AcpConfigView, ChatItem, ChatState};
use super::view::{BannerTone, wrapping_banner, wrapping_choice_button};
use crate::daemon_wire::LaneSessionEntryWire;
use crate::ui::VpShell;
use crate::usage::{EngineUsage, UsageSnapshot};

const LOGIN_COMMAND: &str = "agy login";

/// 使用枠の系統。`agy usage` の窓の id（`gemini-5h` / `3p-weekly` …）の頭と対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pool {
    Gemini,
    ThirdParty,
}

impl Pool {
    /// どちらの系統か分からないモデルは None（案内の対象にも、切り替え先にもしない）。
    fn of_model(model: &str) -> Option<Self> {
        let model = model.to_ascii_lowercase();
        if model.starts_with("gemini") {
            Some(Self::Gemini)
        } else if model.starts_with("claude") || model.starts_with("gpt") {
            Some(Self::ThirdParty)
        } else {
            None
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Gemini => Self::ThirdParty,
            Self::ThirdParty => Self::Gemini,
        }
    }

    fn window_prefix(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-",
            Self::ThirdParty => "3p-",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::ThirdParty => "Claude / GPT",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolState {
    Exhausted {
        resets_at_ms: Option<u64>,
    },
    Available,
    /// 使用量をまだ取れていない。
    Unknown,
}

fn pool_state(usage: Option<&EngineUsage>, pool: Pool, now_ms: u64) -> PoolState {
    let windows: Vec<_> = usage
        .into_iter()
        .flat_map(|u| &u.windows)
        .filter(|w| w.id.starts_with(pool.window_prefix()))
        .collect();
    if windows.is_empty() {
        return PoolState::Unknown;
    }
    // 使用量は間隔を空けて取るので、リセットの時刻を過ぎた窓の値は古い。
    let spent: Vec<_> = windows
        .iter()
        .filter(|w| w.used_pct >= 100.0 && w.resets_at_ms.is_none_or(|at| at > now_ms))
        .collect();
    if spent.is_empty() {
        return PoolState::Available;
    }
    // 切れた窓が全部戻るまで使えない。1 つでも時刻が分からなければ、戻る時刻も分からない。
    let resets_at_ms = spent
        .iter()
        .map(|w| w.resets_at_ms)
        .collect::<Option<Vec<_>>>()
        .and_then(|all| all.into_iter().max());
    PoolState::Exhausted { resets_at_ms }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Quota,
    SignedOut,
}

/// agy 1.6.4 が出す文言で見分ける。ACP のエラーには機械で読める種別が付かない。
fn classify_error(message: &str) -> Option<Failure> {
    let m = message.to_ascii_lowercase();
    if [
        "quota reached",
        "quota exceeded",
        "resource_exhausted",
        "resource has been exhausted",
    ]
    .iter()
    .any(|p| m.contains(p))
    {
        return Some(Failure::Quota);
    }
    let signed_out = m.contains("not signed in")
        || (m.contains("authentication required") && !m.contains("proxy authentication required"));
    signed_out.then_some(Failure::SignedOut)
}

/// 枠切れの文が応答の本文で届いたか。agy は枠切れを ACP のエラーにせず、本文に流して turn を普通に終える
/// （doc 88 §6.4 の実測）。途中まで進んだ応答の後ろにも付くので最後の行だけを見て、その文の引用は除く。
fn quota_reply_line(text: &str) -> Option<&str> {
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    // 位置を元の文に使うので、長さの変わらない ASCII だけの小文字化にする。
    let lower = line.to_ascii_lowercase();
    let at = lower.find("quota reached")?;
    let rest = &lower[at..];
    let quotes = ['`', '「', '"', '“'];
    // 文の頭は `Individual` / `Third-party` のような語。その直前の記号が引用符なら引用。
    let quoted = line[..at]
        .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == ' ')
        .ends_with(quotes)
        || rest.contains(quotes);
    let real = [
        "resets in",
        "resource_exhausted",
        "upgrade your subscription",
    ]
    .iter()
    .any(|p| rest.contains(p));
    (real && !quoted).then_some(line)
}

/// 直近の発話が断られていれば、その文と理由。次の発話か、普通の応答が出たら None。
fn latest_failure(chat: &ChatState) -> Option<(&str, Failure)> {
    chat.items
        .iter()
        .rev()
        .take_while(|i| !matches!(i, ChatItem::User { .. }))
        .find_map(|i| match i {
            ChatItem::Error { message, .. } => {
                Some(classify_error(message).map(|f| (message.as_str(), f)))
            }
            ChatItem::Assistant { text, .. } => Some(
                quota_reply_line(text)
                    .filter(|_| !chat.is_streaming)
                    .map(|line| (line, Failure::Quota)),
            ),
            _ => None,
        })
        .flatten()
}

/// 枠切れで断られた事実。切り替えた後もその文は会話に残るので、最初に見た時のモデルの系統と一緒に覚える
/// （今のモデルで判定すると、切り替えた先が切れたように見える）。
///
/// 同じ事実かどうかは文で見分ける。項目の id は、つなぎ直して履歴を受け取り直すと変わる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaRefusal {
    text: String,
    pool: Pool,
    at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Advice {
    SignIn,
    Quota {
        pool: Pool,
        resets_at_ms: Option<u64>,
        /// 切り替え先の候補。空なら、もう一方の系統も切れているか、候補に無い。
        choices: Vec<AcpConfigChoice>,
        other: PoolState,
    },
}

/// `refusals` は系統ごとに最後の 1 件を持つ。
fn advise(
    model: Option<&AcpConfigOption>,
    chat: &ChatState,
    usage: Option<&EngineUsage>,
    refusals: &mut Vec<QuotaRefusal>,
    now_ms: u64,
) -> Option<Advice> {
    let failure = latest_failure(chat);
    if matches!(failure, Some((_, Failure::SignedOut))) {
        return Some(Advice::SignIn);
    }

    let model = model?;
    let pool = Pool::of_model(&model.current_value)?;
    let refused_now = failure.map(|(text, _)| {
        if let Some(known) = refusals.iter().find(|r| r.text == text) {
            return known.pool;
        }
        refusals.retain(|r| r.pool != pool);
        refusals.push(QuotaRefusal {
            text: text.to_string(),
            pool,
            at_ms: now_ms,
        });
        pool
    });

    // 断られた後に取り直した使用量があれば、そちらが新しい（開き直した会話に残る古い文もここで消える）。
    let refused = |p: Pool| {
        refusals.iter().any(|r| {
            r.pool == p
                && usage
                    .and_then(|u| u.fetched_at_ms)
                    .is_none_or(|at| at <= r.at_ms)
        })
    };
    let spent = PoolState::Exhausted { resets_at_ms: None };
    let current = match pool_state(usage, pool, now_ms) {
        s @ PoolState::Exhausted { .. } => s,
        _ if refused_now == Some(pool) && refused(pool) => spent,
        s => s,
    };
    let PoolState::Exhausted { resets_at_ms } = current else {
        return None;
    };
    let other = match pool_state(usage, pool.other(), now_ms) {
        s @ PoolState::Exhausted { .. } => s,
        _ if refused(pool.other()) => spent,
        s => s,
    };
    let choices = if matches!(other, PoolState::Exhausted { .. }) {
        Vec::new()
    } else {
        model
            .choices
            .iter()
            .filter(|c| Pool::of_model(&c.value) == Some(pool.other()))
            .cloned()
            .collect()
    };
    Some(Advice::Quota {
        pool,
        resets_at_ms,
        choices,
        other,
    })
}

fn quota_text(
    pool: Pool,
    resets_at_ms: Option<u64>,
    has_choices: bool,
    other: PoolState,
    offset: chrono::FixedOffset,
) -> String {
    let at = |ms: Option<u64>| {
        ms.and_then(|ms| crate::usage::format_reset_at(ms, offset))
            .map(|t| format!("（{t} に戻る）"))
            .unwrap_or_default()
    };
    let head = format!(
        "{} の使用枠を使い切りました{}。",
        pool.label(),
        at(resets_at_ms)
    );
    let tail = match other {
        PoolState::Exhausted { resets_at_ms } => format!(
            "{} の枠も残っていません{}。",
            pool.other().label(),
            at(resets_at_ms)
        ),
        _ if !has_choices => String::new(),
        PoolState::Available => format!(
            "{} の枠は残っています。切り替えてから、もう一度送ってください。",
            pool.other().label()
        ),
        PoolState::Unknown => format!(
            "{} は別の枠です（残りは未確認）。切り替えてから、もう一度送ってください。",
            pool.other().label()
        ),
    };
    head + &tail
}

/// Composer の上に出す案内。agy の session でなければ何も出さない。
pub(crate) fn render_agy_advice(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let entry = entry.filter(|e| e.agent == "agy")?;
    let config: AcpConfigView = entry
        .acp_config
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let key = (lane.to_string(), session_key);
    let mut refusals = shell
        .chat_ui
        .agy_quota_refusals
        .remove(&key)
        .unwrap_or_default();
    let advice = advise(
        config.options.iter().find(|o| o.id == "model"),
        chat,
        agy_usage(shell.ui.sidebar_state.engine_usage.as_ref()),
        &mut refusals,
        u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
    );
    if !refusals.is_empty() {
        shell.chat_ui.agy_quota_refusals.insert(key, refusals);
    }

    let theme = shell.creo_theme(cx);
    let band = div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS));
    let band = match advice? {
        Advice::SignIn => band.child(
            wrapping_banner(
                BannerTone::Error,
                format!(
                    "agy にログインしていません。ターミナルで `{LOGIN_COMMAND}` を実行してログインし、もう一度送ってください。"
                ),
                &theme,
            )
            .child(
                div().flex_shrink_0().child(
                    CreoButton::new(
                        SharedString::from(format!("agy-login-copy-{session_key}")),
                        "コマンドをコピー",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(|_ev, _win, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(LOGIN_COMMAND.into()));
                    }),
                ),
            ),
        ),
        Advice::Quota {
            pool,
            resets_at_ms,
            choices,
            other,
        } => {
            let text = quota_text(
                pool,
                resets_at_ms,
                !choices.is_empty(),
                other,
                *chrono::Local::now().offset(),
            );
            let buttons = choices.into_iter().map(|choice| {
                let lane = lane.to_string();
                let apply = EngineChipApply::Acp {
                    agent: entry.agent.clone(),
                    opt_id: "model".into(),
                    snapshot: config.options.clone(),
                };
                wrapping_choice_button(
                    SharedString::from(format!("agy-switch-{session_key}-{}", choice.value)),
                    format!("{} に切り替え", choice.name),
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    apply_engine_chip(shell, &lane, session_key, &apply, &choice.value, cx);
                }))
            });
            band.child(wrapping_banner(BannerTone::Error, text, &theme))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap(logical_px(tokens::SPACING_XS))
                        .children(buttons),
                )
        }
    };
    Some(band.into_any_element())
}

fn agy_usage(snapshot: Option<&UsageSnapshot>) -> Option<&EngineUsage> {
    snapshot?.engines.iter().find(|e| e.engine == "agy")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageWindow;

    const NOW: u64 = 1_798_123_955_591;
    // agy 1.6.4 の log に残っていた実際の文（時間は差し替え）。
    const QUOTA: &str = "generating and executing: transport error (ResourceExhausted, HTTP 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 42m10s.: RESOURCE_EXHAUSTED (code 429)";

    fn model(current: &str) -> AcpConfigOption {
        let choice = |value: &str, name: &str| AcpConfigChoice {
            value: value.into(),
            name: name.into(),
            description: None,
        };
        AcpConfigOption {
            id: "model".into(),
            name: "Model".into(),
            current_value: current.into(),
            choices: vec![
                choice("gemini-4-neon", "Gemini Neon"),
                choice("claude-opus-5-5", "Claude Opus 5.5"),
                choice("mystery-1", "Mystery"),
            ],
        }
    }

    fn usage(windows: &[(&str, f32, Option<u64>)]) -> EngineUsage {
        EngineUsage {
            engine: "agy".into(),
            windows: windows
                .iter()
                .map(|(id, used_pct, resets_at_ms)| UsageWindow {
                    id: (*id).into(),
                    used_pct: *used_pct,
                    resets_at_ms: *resets_at_ms,
                    ..UsageWindow::default()
                })
                .collect(),
            ..EngineUsage::default()
        }
    }

    fn chat(events: &[serde_json::Value]) -> ChatState {
        let mut chat = ChatState::new();
        for ev in events {
            chat.fold_event(ev);
        }
        chat
    }

    fn error(message: &str) -> serde_json::Value {
        serde_json::json!({"kind": "error", "message": message})
    }

    fn values(advice: &Option<Advice>) -> Vec<&str> {
        match advice {
            Some(Advice::Quota { choices, .. }) => {
                choices.iter().map(|c| c.value.as_str()).collect()
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn spent_pool_offers_only_real_choices_of_the_other_pool() {
        let u = usage(&[
            ("gemini-weekly", 75.6, Some(NOW + 9)),
            ("gemini-5h", 100.0, Some(NOW + 5)),
            ("3p-5h", 0.4, None),
        ]);
        let quiet = chat(&[]);
        let on = |current: &str| {
            advise(
                Some(&model(current)),
                &quiet,
                Some(&u),
                &mut Vec::new(),
                NOW,
            )
        };
        let got = on("gemini-4-neon");
        assert_eq!(values(&got), vec!["claude-opus-5-5"]);
        assert!(matches!(
            got,
            Some(Advice::Quota { resets_at_ms: Some(at), .. }) if at == NOW + 5
        ));
        assert_eq!(on("claude-opus-5-5"), None, "残っている系統では出さない");
        assert_eq!(on("mystery-1"), None, "系統の分からないモデルでは出さない");
    }

    #[test]
    fn both_pools_spent_offers_nothing_to_switch_to() {
        let u = usage(&[("gemini-5h", 100.0, None), ("3p-weekly", 100.0, None)]);
        let got = advise(
            Some(&model("gemini-4-neon")),
            &chat(&[]),
            Some(&u),
            &mut Vec::new(),
            NOW,
        );
        assert!(values(&got).is_empty());
    }

    #[test]
    fn pool_state_ignores_windows_already_reset_and_waits_for_the_last_one() {
        let state = |w: &[(&str, f32, Option<u64>)]| pool_state(Some(&usage(w)), Pool::Gemini, NOW);
        assert_eq!(
            state(&[("gemini-5h", 100.0, Some(NOW - 1))]),
            PoolState::Available
        );
        assert_eq!(
            state(&[
                ("gemini-5h", 100.0, Some(NOW + 1)),
                ("gemini-weekly", 100.0, Some(NOW + 7))
            ]),
            PoolState::Exhausted {
                resets_at_ms: Some(NOW + 7)
            }
        );
        assert_eq!(
            state(&[
                ("gemini-5h", 100.0, Some(NOW + 1)),
                ("gemini-weekly", 100.0, None)
            ]),
            PoolState::Exhausted { resets_at_ms: None }
        );
        assert_eq!(state(&[("gemini-5h", 99.9, None)]), PoolState::Available);
        assert_eq!(state(&[("3p-5h", 100.0, None)]), PoolState::Unknown);
    }

    fn reply(text: &str) -> [serde_json::Value; 2] {
        [
            serde_json::json!({"kind": "message_chunk", "text": text}),
            serde_json::json!({"kind": "turn_completed"}),
        ]
    }

    // agy 1.6.4 の会話の記録に残っていた本文（時間は差し替え）。
    const QUOTA_REPLY: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 42m10s.";

    #[test]
    fn quota_text_in_a_normal_reply_counts_but_talking_about_it_does_not() {
        let on = |text: &str| {
            let failed = chat(&reply(text));
            assert!(!failed.items.is_empty(), "応答が積まれている");
            advise(
                Some(&model("gemini-4-neon")),
                &failed,
                None,
                &mut Vec::new(),
                NOW,
            )
        };
        assert_eq!(values(&on(QUOTA_REPLY)), vec!["claude-opus-5-5"]);
        assert_eq!(
            values(&on(&format!("途中まで調べました。\n\n{QUOTA_REPLY}\n"))),
            vec!["claude-opus-5-5"]
        );
        assert_eq!(
            values(&on(&format!("`main.rs` を確認{QUOTA_REPLY}"))),
            vec!["claude-opus-5-5"],
            "改行なしでつながった時、前の応答の記号は関係ない"
        );
        for talk in [
            "`Individual quota reached. Resets in 1m` が出た時の処理を直しました。".to_string(),
            format!("{QUOTA_REPLY}\n\nこの文を検知します。"),
            format!("agy は「{QUOTA_REPLY}」と返します"),
            "The quota reached its cap yesterday.".to_string(),
        ] {
            assert_eq!(on(&talk), None, "{talk}");
        }
    }

    #[test]
    fn refusal_without_usage_advises_and_goes_quiet_after_the_switch() {
        let failed = chat(&reply(QUOTA_REPLY));
        let mut refusals = Vec::new();
        let mut on = |current: &str, chat: &ChatState| {
            advise(Some(&model(current)), chat, None, &mut refusals, NOW)
        };
        assert_eq!(
            values(&on("gemini-4-neon", &failed)),
            vec!["claude-opus-5-5"]
        );
        assert_eq!(
            on("claude-opus-5-5", &failed),
            None,
            "切り替えた先が切れたように見せない"
        );
    }

    #[test]
    fn replayed_history_does_not_move_the_refusal_to_the_new_model() {
        let mut c = chat(&reply(QUOTA_REPLY));
        let mut refusals = Vec::new();
        assert!(advise(Some(&model("gemini-4-neon")), &c, None, &mut refusals, NOW).is_some());
        let before = c.items[0].item_id();
        c.fold_event(&serde_json::json!({"kind": "replay_start"}));
        for ev in reply(QUOTA_REPLY) {
            c.fold_event(&ev);
        }
        c.fold_event(&serde_json::json!({"kind": "replay_end"}));
        assert_ne!(c.items[0].item_id(), before, "id は変わる");
        assert_eq!(
            advise(
                Some(&model("claude-opus-5-5")),
                &c,
                None,
                &mut refusals,
                NOW
            ),
            None
        );
    }

    #[test]
    fn both_refused_does_not_recommend_the_one_refused_before() {
        let mut stale = usage(&[("gemini-5h", 98.0, None), ("3p-5h", 97.0, None)]);
        stale.fetched_at_ms = Some(NOW - 60_000);
        let first = chat(&[error(QUOTA)]);
        let second = chat(&[error(QUOTA), error("Third-party quota reached")]);
        for u in [Some(&stale), None] {
            let mut refusals = Vec::new();
            let mut on = |current: &str, chat: &ChatState, now: u64| {
                advise(Some(&model(current)), chat, u, &mut refusals, now)
            };
            assert_eq!(
                values(&on("gemini-4-neon", &first, NOW)),
                vec!["claude-opus-5-5"]
            );
            assert!(
                values(&on("claude-opus-5-5", &second, NOW + 1)).is_empty(),
                "使用量の表示が古くても、まだ無くても勧めない"
            );
        }
    }

    #[test]
    fn usage_fetched_after_the_refusal_wins() {
        let failed = chat(&reply(QUOTA_REPLY));
        let mut u = usage(&[("gemini-5h", 3.0, None), ("3p-5h", 0.4, None)]);
        let mut refusals = Vec::new();
        let mut on = |fetched: u64, now: u64| {
            u.fetched_at_ms = Some(fetched);
            advise(
                Some(&model("gemini-4-neon")),
                &failed,
                Some(&u),
                &mut refusals,
                now,
            )
        };
        assert!(on(NOW - 1, NOW).is_some());
        assert_eq!(on(NOW + 5, NOW + 6), None);
    }

    #[test]
    fn next_message_clears_the_advice() {
        let moved_on = chat(&[
            error(QUOTA),
            serde_json::json!({"kind": "user_message", "text": "続けて"}),
        ]);
        assert!(moved_on.items.len() > 1, "発話が積まれている");
        let got = advise(
            Some(&model("gemini-4-neon")),
            &moved_on,
            None,
            &mut Vec::new(),
            NOW,
        );
        assert_eq!(got, None);
    }

    #[test]
    fn signed_out_is_told_even_before_the_config_arrives() {
        let failed = chat(&[error(
            "会話を確定できません: Authentication required: not signed in",
        )]);
        assert_eq!(
            advise(None, &failed, None, &mut Vec::new(), NOW),
            Some(Advice::SignIn)
        );
    }

    #[test]
    fn unrelated_errors_are_not_classified() {
        assert_eq!(classify_error(QUOTA), Some(Failure::Quota));
        assert_eq!(
            classify_error("Error: not signed in; run 'agy login' to sign in"),
            Some(Failure::SignedOut)
        );
        for other in [
            "proxy authentication required",
            "connection refused",
            "disk quota",
            "Unknown error",
        ] {
            assert_eq!(classify_error(other), None, "{other}");
        }
    }

    #[test]
    fn text_does_not_promise_a_remaining_quota_it_has_not_seen() {
        let utc = chrono::FixedOffset::east_opt(0).unwrap();
        let text = |other, has| quota_text(Pool::Gemini, None, has, other, utc);
        assert!(text(PoolState::Available, true).contains("残っています"));
        assert!(text(PoolState::Unknown, true).contains("未確認"));
        assert!(!text(PoolState::Available, false).contains("切り替え"));
        assert!(
            text(PoolState::Exhausted { resets_at_ms: None }, false).contains("残っていません")
        );
    }
}
