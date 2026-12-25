//! setup 切替や書き込みで LED が初期化されうるため、再び送信可能になったら全状態を送り直す。
use crate::{
    conversation::progress::ProgressPhase, flow::FlowState, repo::lane::LaneInfo,
    roto_midi::switch_led, roto_setup::SETUP, roto_setup_sync::Status,
};
use std::collections::HashSet;

pub(crate) const PINS: usize = 8;

#[derive(Debug, Default)]
pub(crate) struct RotoSurface {
    projected: Option<[bool; PINS]>,
}

// TUI の OSC 通知は daemon に届かないため、ここでは needs-you として拾えない。
pub(crate) fn needs_you(lane: &LaneInfo) -> bool {
    matches!(lane.flow_state, Some(FlowState::AwaitingUser))
        || lane.sessions.as_ref().is_some_and(|view| {
            view.sessions.iter().any(|session| {
                session
                    .progress
                    .as_ref()
                    .is_some_and(|p| p.phase == ProgressPhase::Requesting)
            })
        })
}

pub(crate) fn leds_for_pins<'a>(
    addresses: &[Option<String>; PINS],
    lanes: impl IntoIterator<Item = &'a LaneInfo>,
) -> [bool; PINS] {
    let lit: HashSet<String> = lanes
        .into_iter()
        .filter(|lane| needs_you(lane))
        .map(|lane| lane.address.canonical())
        .collect();
    std::array::from_fn(|i| addresses[i].as_deref().is_some_and(|a| lit.contains(a)))
}

pub(crate) fn ready(status: &Status) -> bool {
    status.lease.is_some() && status.current_setup == Some(SETUP) && !status.configuring
}

impl RotoSurface {
    pub(crate) fn reconcile(&mut self, ready: bool, desired: [bool; PINS]) -> Vec<[u8; 3]> {
        if !ready {
            self.projected = None;
            return Vec::new();
        }
        let messages = match self.projected {
            None => (0..PINS).map(|i| switch_led(i, desired[i])).collect(),
            Some(shown) => (0..PINS)
                .filter(|&i| shown[i] != desired[i])
                .map(|i| switch_led(i, desired[i]))
                .collect(),
        };
        self.projected = Some(desired);
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::progress::ConversationProgressView;
    use crate::lane::session_registry::SessionMode;
    use crate::repo::lane::info::{LaneSessionView, LaneSessionsView};
    use crate::repo::lane::{LaneAddress, LaneState};

    fn lane(
        repo: &str,
        name: &str,
        flow: Option<FlowState>,
        phase: Option<ProgressPhase>,
    ) -> LaneInfo {
        LaneInfo {
            id: Default::default(),
            address: LaneAddress::new(repo, name),
            state: LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-11-05T00:00:00Z".into(),
            pid: Some(1),
            cwd: "/tmp".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: None,
            sessions: phase.map(|phase| LaneSessionsView {
                root: 1,
                focused: 1,
                sessions: vec![LaneSessionView {
                    id: None,
                    key: 1,
                    agent: "claude".into(),
                    mode: SessionMode::Gui,
                    conversation: None,
                    chat_capable: true,
                    image_capable: false,
                    attachment_support: None,
                    model_choices: vec![],
                    effort_choices: vec![],
                    output_style_choices: vec![],
                    settings: None,
                    permission_choices: vec![],
                    last_activity_at: None,
                    last_response_at: None,
                    title: None,
                    acp_config: None,
                    progress: Some(ConversationProgressView {
                        phase,
                        now: None,
                        error: false,
                    }),
                }],
            }),
            flow_state: flow,
        }
    }

    fn status(lease: Option<&str>, current_setup: Option<u8>, configuring: bool) -> Status {
        Status {
            device: "roto".into(),
            lease: lease.map(str::to_owned),
            sequence: 1,
            configuring,
            current_setup,
            error: None,
        }
    }

    #[test]
    fn needs_you_is_awaiting_user_or_a_requesting_session() {
        assert!(needs_you(&lane(
            "vp",
            "sub",
            Some(FlowState::AwaitingUser),
            None
        )));
        assert!(needs_you(&lane(
            "vp",
            "lead",
            None,
            Some(ProgressPhase::Requesting)
        )));
        assert!(!needs_you(&lane(
            "vp",
            "sub",
            Some(FlowState::HitlPending),
            Some(ProgressPhase::Working)
        )));
        assert!(!needs_you(&lane("vp", "lead", None, None)));
    }

    #[test]
    fn leds_follow_pin_addresses_and_ignore_other_lanes() {
        let addresses: [Option<String>; PINS] = [
            Some("creo-memories/lane/lead".into()),
            Some("vantage-point/lane/lead".into()),
            None,
            Some("vantage-point/lane/editor-hub".into()),
            None,
            None,
            None,
            Some("ghost/lane/lead".into()),
        ];
        let lanes = vec![
            lane(
                "creo-memories",
                "lead",
                None,
                Some(ProgressPhase::Requesting),
            ),
            lane("vantage-point", "lead", None, Some(ProgressPhase::Working)),
            lane(
                "vantage-point",
                "editor-hub",
                Some(FlowState::AwaitingUser),
                None,
            ),
            lane("other", "lead", Some(FlowState::AwaitingUser), None),
        ];
        assert_eq!(
            leds_for_pins(&addresses, &lanes),
            [true, false, false, true, false, false, false, false]
        );
    }

    #[test]
    fn ready_needs_our_lease_our_setup_and_no_write_in_flight() {
        assert!(ready(&status(Some("t"), Some(SETUP), false)));
        assert!(!ready(&status(None, Some(SETUP), false)));
        assert!(!ready(&status(Some("t"), Some(3), false)));
        assert!(!ready(&status(Some("t"), None, false)));
        assert!(!ready(&status(Some("t"), Some(SETUP), true)));
    }

    #[test]
    fn reconcile_sends_everything_first_then_only_changes() {
        let mut surface = RotoSurface::default();
        let mut desired = [false; PINS];
        desired[1] = true;
        let first = surface.reconcile(true, desired);
        assert_eq!(first.len(), 8, "最初は実機の姿を知らないので全部送る");
        assert_eq!(first[0], switch_led(0, false));
        assert_eq!(first[1], switch_led(1, true));
        assert!(
            surface.reconcile(true, desired).is_empty(),
            "同じ姿なら送らない"
        );
        desired[1] = false;
        desired[7] = true;
        assert_eq!(
            surface.reconcile(true, desired),
            vec![switch_led(1, false), switch_led(7, true)]
        );
    }

    #[test]
    fn losing_readiness_forgets_the_projection_and_resends_all_when_it_returns() {
        let mut surface = RotoSurface::default();
        let desired = [true; PINS];
        assert_eq!(surface.reconcile(true, desired).len(), 8);
        assert!(surface.reconcile(false, desired).is_empty());
        assert_eq!(
            surface.reconcile(true, desired).len(),
            8,
            "実機の LED は初期化されうるので全部送り直す"
        );
    }
}
