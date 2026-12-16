use super::RrailTab;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Hidden,
    Line,
    Full,
}

#[derive(Default)]
pub(super) struct Stack([Mode; RrailTab::ALL.len()]);

impl Stack {
    pub(super) fn mode(&self, tab: RrailTab) -> Mode {
        self.0[tab.index()]
    }
    pub(super) fn items(&self) -> impl Iterator<Item = RrailTab> + '_ {
        RrailTab::ALL
            .into_iter()
            .filter(|&t| self.mode(t) != Mode::Hidden)
    }
    // GPUI の直下の子は見出し1個と、展開時だけ本文1個。
    pub(super) fn header_index(&self, tab: RrailTab) -> usize {
        self.items()
            .take_while(|&t| t != tab)
            .map(|t| 1 + usize::from(self.mode(t) == Mode::Full))
            .sum()
    }
    pub(super) fn show(&mut self, tab: RrailTab) {
        self.0[tab.index()] = Mode::Full;
    }
    pub(super) fn toggle(&mut self, tab: RrailTab) {
        self.0[tab.index()] = match self.mode(tab) {
            Mode::Hidden => Mode::Full,
            _ => Mode::Hidden,
        };
    }
    pub(super) fn fold(&mut self, tab: RrailTab) {
        self.0[tab.index()] = match self.mode(tab) {
            Mode::Full => Mode::Line,
            Mode::Line => Mode::Full,
            Mode::Hidden => Mode::Hidden,
        };
    }
    pub(super) fn levels(&self, open: bool) -> [f32; RrailTab::ALL.len()] {
        self.0.map(|mode| match (open, mode) {
            (true, Mode::Full) => 1.0,
            (true, Mode::Line) => 0.68,
            _ => 0.42,
        })
    }
}

pub(super) const PULSE_BEATS: f32 = 8.;

/// 1 行表示の地が 1 往復する秒数（calculation）。`bpm` は `safe_bpm` で安全な範囲に収める。
pub(super) fn pulse_period_secs(bpm: f32) -> f32 {
    PULSE_BEATS * 60. / super::super::ambient_path::safe_bpm(bpm)
}

pub(super) fn pulse(phase: f32) -> f32 {
    0.12 + 0.07 * (phase * std::f32::consts::TAU).cos()
}

#[cfg(test)]
mod tests {
    use super::*;
    use RrailTab::*;
    #[test]
    fn stack_order_and_fold_are_independent_of_width_owner() {
        let mut s = Stack::default();
        s.toggle(Logs);
        s.toggle(Prs);
        s.fold(Logs);
        assert_eq!(s.items().collect::<Vec<_>>(), [Prs, Logs]);
        assert_eq!(s.mode(Logs), Mode::Line);
        assert_eq!(s.mode(Prs), Mode::Full);
        s.toggle(Prs);
        assert_eq!(s.items().next(), Some(Logs));
        s.show(Logs);
        assert_eq!(s.mode(Logs), Mode::Full);
        s.toggle(Logs);
        assert!(s.items().next().is_none());
    }
    #[test]
    fn reveal_counts_headers_and_open_bodies() {
        let mut s = Stack::default();
        for t in [Prs, Skills, Subagents, Inspector] {
            s.show(t);
        }
        assert_eq!(s.header_index(Inspector), 6);
        s.fold(Skills);
        s.toggle(Prs);
        assert_eq!(s.header_index(Inspector), 3);
        assert_eq!(s.header_index(Skills), 0);
    }
    #[test]
    fn pulse_is_continuous_and_only_tints_the_background() {
        // 既定 82.7 BPM で 8 拍 = 約 5.8 秒
        assert!((pulse_period_secs(82.7) - 5.804).abs() < 0.001);
        // 拍に同期する: BPM を倍にすると周期は半分
        assert!((pulse_period_secs(60.) - 2. * pulse_period_secs(120.)).abs() < 1e-4);
        // 不正な BPM でも有限の正の周期に倒れる
        for bpm in [f32::NAN, 0., -1., f32::INFINITY] {
            let p = pulse_period_secs(bpm);
            assert!(p.is_finite() && p > 0., "bpm={bpm} -> {p}");
        }
        assert_eq!(pulse(0.), pulse(1.));
        assert!(pulse(0.) > pulse(0.5));
        for i in 0..=100 {
            assert!((0.04..=0.20).contains(&pulse(i as f32 / 100.)));
        }
    }
    #[test]
    fn three_brightness_levels_and_closed_drawer() {
        let mut s = Stack::default();
        s.show(Chains);
        s.show(Subagents);
        s.fold(Subagents);
        let levels = s.levels(true);
        assert!(levels[Code.index()] < levels[Subagents.index()]);
        assert!(levels[Subagents.index()] < levels[Chains.index()]);
        assert_eq!(s.levels(false), Stack::default().levels(true));
        assert_eq!(s.mode(Chains), Mode::Full);
    }
}
