//! Chat composer（Pattern B の 2 段デッキ）の上段 = 入力欄の高さの決め方。
//!
//! 入力欄は `CreoTextarea` をそのまま使う（IME・Undo・折り返し・内部スクロールは creo-ui の実装に任せる）。
//! ここで決めるのは「何行まで伸ばすか」だけ:
//!
//! - 1 行から始まり、折り返しで縦に伸びる
//! - 上限は window の高さの約 50%（デッキの枠・区切り線・ボタン段のぶんを差し引く）
//! - 上限に達したら `CreoTextarea` の `max_rows` で高さが止まり、内部スクロールとカーソル追従が効く
//!
//! `CreoTextarea` は生成後に行数を変える API を持たないので、`with_rows`（値を受けて返す builder）を
//! entity の中身へ掛け直す（[`apply_composer_rows`]）。buffer・focus・undo・scroll はそのまま残る。
//! 本来は creo-ui 側に行数の setter（と枠なし描画）を足すのが筋 — 足したらここは setter 呼びに置き換える。

use creo_ui_gpui::{CreoTextarea, tokens};
use gpui::{App, Entity};

/// 入力欄が使ってよい高さの、window 高さに対する比率。
pub(crate) const COMPOSER_MAX_VIEWPORT_RATIO: f32 = 0.5;

/// 入力欄の 1 行の高さ（`CreoTextarea` の `line_height` と同じ式）。
pub(crate) const COMPOSER_LINE_HEIGHT_PX: f32 =
    tokens::TYPOGRAPHY_SIZE_M * tokens::TYPOGRAPHY_LINE_HEIGHT_NORMAL;

/// textarea を上下に器の外へ押し出す量。`CreoTextarea` 自前の 1px 枠と角丸の内縁を、器の矩形クリップの外へ
/// 完全に追い出す（1px だと 4 隅で内側の円弧が覗く）。
pub(crate) const COMPOSER_TEXTAREA_BLEED_Y_PX: f32 = 2.0;

/// 入力欄の器をデッキの内縁から上と左右に入れる量。器は矩形でしか切れないので、角丸（`RADIUS_S` = 8px）の
/// デッキの上 2 隅で地が枠の内縁より外へ出ないだけ内側へ入れる（8px では 2.05px より大きい値が要る）。
pub(crate) const COMPOSER_INPUT_INSET_PX: f32 = 3.0;

/// デッキ内枠から入力テキスト開始位置までの左右余白（`CreoTextarea` 既定 `SPACING_M` の半分）。
pub(crate) const COMPOSER_TEXTAREA_PAD_X_PX: f32 = tokens::SPACING_M * 0.5;

/// textarea を左右に器の外へ押し出す量。`CreoTextarea` 自前の 1px 枠 + `SPACING_M` の横余白のうち
/// 余分をクリップ外へ逃がし、デッキ内縁からの実効横余白を [`COMPOSER_TEXTAREA_PAD_X_PX`] に揃える。
pub(crate) const COMPOSER_TEXTAREA_BLEED_X_PX: f32 =
    COMPOSER_INPUT_INSET_PX + 1.0 + tokens::SPACING_M - COMPOSER_TEXTAREA_PAD_X_PX;

/// デッキのうち、入力欄の文字領域以外が使う高さ:
/// textarea の上下 padding（`SPACING_S` × 2）と自前枠（1px × 2）から押し出し（2px × 2）を引いた残り
/// + 器の上の inset 3px + 区切り線 1px + ボタン段（ボタン 32px + 上下 `SPACING_XS`）+ デッキ外枠の上下 1px。
pub(crate) const COMPOSER_DECK_CHROME_BUDGET_PX: f32 = tokens::SPACING_S * 2.0 + 2.0
    - COMPOSER_TEXTAREA_BLEED_Y_PX * 2.0
    + COMPOSER_INPUT_INSET_PX
    + 1.0
    + super::guided_button::GUIDED_OUTER_H_PX
    + tokens::SPACING_XS * 2.0
    + 2.0;

/// 上限に達しても最低これだけは見せる行数（小さい window で 1 行に潰れない）。
pub(crate) const COMPOSER_MIN_MAX_ROWS: usize = 2;

/// window の高さから、入力欄の最大行数を出す（純関数）。
///
/// `max_text_h = viewport_h × 50% − chrome_budget` を 1 行の高さで割って切り捨てる。
/// 行単位で止めるのは、`CreoTextarea` の高さが `max_rows × line_height` で決まるため
/// （半端な高さで止めると最終行が欠けて見える）。
#[must_use]
pub(crate) fn compute_composer_max_rows(viewport_h: f32, line_h: f32, chrome_budget: f32) -> usize {
    let line_h = line_h.max(1.0);
    let max_text_h = viewport_h * COMPOSER_MAX_VIEWPORT_RATIO - chrome_budget;
    if !max_text_h.is_finite() || max_text_h <= 0.0 {
        return COMPOSER_MIN_MAX_ROWS;
    }
    // f32 → usize の切り捨て。負と NaN は上で弾いている。
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rows = (max_text_h / line_h).floor() as usize;
    rows.max(COMPOSER_MIN_MAX_ROWS)
}

/// `input` の行数を「1 行開始・最大 `max_rows` 行」に掛け直す。
///
/// `with_rows` は値を消費する builder なので、使い捨ての `CreoTextarea` と入れ替えて取り出し、
/// 掛けたものを戻す。使い捨て側は focus handle を 1 つ作ってすぐ捨てるだけで、外からは見えない。
pub(crate) fn apply_composer_rows(input: &Entity<CreoTextarea>, max_rows: usize, cx: &mut App) {
    input.update(cx, |textarea, cx| {
        let scratch = CreoTextarea::new("", cx);
        let current = std::mem::replace(textarea, scratch);
        *textarea = current.with_rows(1, Some(max_rows));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const LH: f32 = COMPOSER_LINE_HEIGHT_PX;
    const CHROME: f32 = COMPOSER_DECK_CHROME_BUDGET_PX;

    #[test]
    fn text_area_never_exceeds_half_the_window() {
        for vh in [400.0_f32, 700.0, 900.0, 1117.0, 1440.0, 2160.0] {
            let rows = compute_composer_max_rows(vh, LH, CHROME);
            let deck_h = rows as f32 * LH + CHROME;
            assert!(
                deck_h <= vh * COMPOSER_MAX_VIEWPORT_RATIO || rows == COMPOSER_MIN_MAX_ROWS,
                "vh={vh}: rows={rows} deck={deck_h}"
            );
            // 切り捨てなので、あと 1 行足すと 50% を超える（上限まで使い切っている）
            assert!(
                (rows + 1) as f32 * LH + CHROME > vh * COMPOSER_MAX_VIEWPORT_RATIO,
                "vh={vh}: rows={rows} は上限を使い切っていない"
            );
        }
    }

    #[test]
    fn taller_window_allows_more_rows() {
        let small = compute_composer_max_rows(800.0, LH, CHROME);
        let large = compute_composer_max_rows(1600.0, LH, CHROME);
        assert!(large > small, "small={small} large={large}");
    }

    #[test]
    fn tiny_or_degenerate_window_keeps_a_floor() {
        assert_eq!(
            compute_composer_max_rows(100.0, LH, CHROME),
            COMPOSER_MIN_MAX_ROWS
        );
        assert_eq!(
            compute_composer_max_rows(0.0, LH, CHROME),
            COMPOSER_MIN_MAX_ROWS
        );
        assert_eq!(
            compute_composer_max_rows(f32::NAN, LH, CHROME),
            COMPOSER_MIN_MAX_ROWS
        );
        // line_h が 0 でも 0 除算で暴れない
        assert!(compute_composer_max_rows(1000.0, 0.0, CHROME) >= COMPOSER_MIN_MAX_ROWS);
    }

    #[test]
    fn chrome_budget_matches_the_deck_layout() {
        // 14（textarea の padding 16 + 自前枠 2 − 押し出し 4）+ 3（器の上の inset）+ 1（区切り線）
        // + 32（ボタン）+ 8（ボタン段の上下余白）+ 2（外枠）
        assert!((CHROME - 60.0).abs() < 1e-5, "chrome={CHROME}");
    }

    #[test]
    fn clip_rect_hides_textarea_border_and_stays_inside_deck_corners() {
        let r = tokens::RADIUS_S;
        let inner_r = r - 1.0;
        // 器の 4 隅が textarea の 1px 枠の内縁（半径 r - 1）より厳密に内側にあること
        let dx = (r - COMPOSER_TEXTAREA_BLEED_X_PX).max(0.0);
        let dy = (r - COMPOSER_TEXTAREA_BLEED_Y_PX).max(0.0);
        let ta_corner_dist = dx.hypot(dy);
        assert!(
            ta_corner_dist < inner_r,
            "textarea 枠の円弧がクリップ内に覗く: dist={ta_corner_dist} inner_r={inner_r}"
        );
        // 器の上 2 隅がデッキの 1px 外枠の内縁より厳密に内側にあること
        let deck_corner_dist =
            (r - (1.0 + COMPOSER_INPUT_INSET_PX)).max(0.0) * std::f32::consts::SQRT_2;
        assert!(
            deck_corner_dist < inner_r,
            "器の隅がデッキ角丸の外へはみ出す: dist={deck_corner_dist} inner_r={inner_r}"
        );
    }

    #[test]
    fn effective_horizontal_pad_is_half_of_textarea_default_and_stays_unclipped() {
        // デッキ内縁からの実効左右余白 = 器 inset - 横押し出し + textarea 枠 (1) + SPACING_M = SPACING_M の半分
        let effective_pad_x =
            COMPOSER_INPUT_INSET_PX - COMPOSER_TEXTAREA_BLEED_X_PX + 1.0 + tokens::SPACING_M;
        assert!(
            (effective_pad_x - tokens::SPACING_M * 0.5).abs() < 1e-5,
            "effective_pad_x={effective_pad_x}"
        );
        // 器のクリップ端からテキスト領域までの距離が正で、先頭カーソル（2px）が欠けないこと
        let clip_to_text_x = -COMPOSER_TEXTAREA_BLEED_X_PX + 1.0 + tokens::SPACING_M;
        assert!(
            clip_to_text_x >= 4.0,
            "テキストやカーソルがクリップに近すぎる: clip_to_text_x={clip_to_text_x}"
        );
    }
}
