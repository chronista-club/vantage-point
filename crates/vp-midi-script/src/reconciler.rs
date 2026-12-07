//! `LedReconciler` — `render_leds` が宣言した目標 LED 状態と前回投影の差分のみ返す純粋計算。
//!
//! `roto_surface.rs` と同じ不変条件:
//! - 初回投影（`projected == None`）は宣言された全項目を送る。
//! - 2 回目以降は前回投影から変化した項目だけを送る。
//! - `reset()` または `ready == false` で `projected = None` に戻し、次回 `ready == true` で全宣言を再送する。

use std::collections::BTreeMap;

use crate::midi::{LedKey, MidiOutFrame};

#[derive(Debug, Default)]
pub struct LedReconciler {
    projected: Option<BTreeMap<LedKey, [u8; 3]>>,
    projected_sysex: Option<Vec<Vec<u8>>>,
}

impl LedReconciler {
    /// 投影済みキャッシュを忘れる（lease 喪失 / daemon 終了時の解放 / ホットリロード / `led-mode` 変更直後）。
    pub fn reset(&mut self) {
        self.projected = None;
        self.projected_sysex = None;
    }

    /// 望む出力フレームを前回投影と突き合わせ、実機へ送るべき差分バイト列だけを返す。
    pub fn reconcile(&mut self, ready: bool, desired: MidiOutFrame) -> Vec<Vec<u8>> {
        if !ready {
            self.reset();
            return Vec::new();
        }
        let mut out: Vec<Vec<u8>> = match &self.projected {
            None => desired.leds.values().map(|b| b.to_vec()).collect(),
            Some(prev) => desired
                .leds
                .iter()
                .filter(|(k, v)| prev.get(*k) != Some(*v))
                .map(|(_, v)| v.to_vec())
                .collect(),
        };
        if self.projected_sysex.as_ref() != Some(&desired.sysex) && !desired.sysex.is_empty() {
            out.extend(desired.sysex.iter().cloned());
        }
        self.projected = Some(desired.leds);
        self.projected_sysex = Some(desired.sysex);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cc_frame(pairs: &[(u8, u8)]) -> MidiOutFrame {
        let mut frame = MidiOutFrame::default();
        for &(cc, val) in pairs {
            frame.push_cc(1, cc, val).unwrap();
        }
        frame
    }

    #[test]
    fn sends_all_on_first_projection_then_only_changes() {
        let mut rec = LedReconciler::default();
        let first = rec.reconcile(true, cc_frame(&[(32, 127), (33, 0), (34, 0)]));
        assert_eq!(
            first,
            vec![vec![0xB0, 32, 127], vec![0xB0, 33, 0], vec![0xB0, 34, 0]]
        );

        let same = rec.reconcile(true, cc_frame(&[(32, 127), (33, 0), (34, 0)]));
        assert!(same.is_empty(), "変化なしなら何も送らない");

        let diff = rec.reconcile(true, cc_frame(&[(32, 0), (33, 127), (34, 0)]));
        assert_eq!(diff, vec![vec![0xB0, 32, 0], vec![0xB0, 33, 127]]);
    }

    #[test]
    fn reset_and_not_ready_forget_projection_and_resend_all() {
        let mut rec = LedReconciler::default();
        let desired = cc_frame(&[(32, 127), (33, 0)]);
        assert_eq!(rec.reconcile(true, desired.clone()).len(), 2);
        assert!(rec.reconcile(false, desired.clone()).is_empty());
        assert_eq!(
            rec.reconcile(true, desired.clone()).len(),
            2,
            "ready 復帰で全宣言を再送する"
        );
        rec.reset();
        assert_eq!(
            rec.reconcile(true, desired).len(),
            2,
            "reset 後も全宣言を再送する"
        );
    }

    #[test]
    fn reconciles_sysex_without_spamming_unchanged_ticks() {
        let mut rec = LedReconciler::default();
        let mut frame = MidiOutFrame::default();
        frame.push_sysex(vec![0xF0, 0x42, 0x01, 0xF7]).unwrap();

        assert_eq!(
            rec.reconcile(true, frame.clone()),
            vec![vec![0xF0, 0x42, 0x01, 0xF7]]
        );
        assert!(rec.reconcile(true, frame.clone()).is_empty());

        let mut next = MidiOutFrame::default();
        next.push_sysex(vec![0xF0, 0x42, 0x02, 0xF7]).unwrap();
        assert_eq!(
            rec.reconcile(true, next),
            vec![vec![0xF0, 0x42, 0x02, 0xF7]]
        );
    }
}
