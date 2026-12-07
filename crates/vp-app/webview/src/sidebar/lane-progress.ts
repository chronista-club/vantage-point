import type { LaneInfo } from '../generated/LaneInfo';
import { isLaneAlive, rootModeOf } from './lane';
import type { AgentActivity } from '../../session-activity-bridge';

export type LaneDisplayState = 'requesting' | 'working' | 'waiting' | 'unread' | 'stopped';
export const LANE_STATE_LABEL: Record<LaneDisplayState, string> = {
  requesting: '要求中', working: '作業中', waiting: '指示待ち', unread: '完了・未読', stopped: '停止',
};
export const LANE_STATE_GLYPH: Record<LaneDisplayState, string> = {
  requesting: '◆', working: '◌', waiting: '●', unread: '✓', stopped: '☾',
};

export function rootProgress(lane: LaneInfo) {
  return lane.sessions?.sessions.find(s => s.key === lane.sessions?.root)?.progress;
}

export function laneDisplayState(lane: LaneInfo, unread = 0, live?: AgentActivity): LaneDisplayState {
  const progress = rootModeOf(lane) === 'gui' ? rootProgress(lane) : undefined;
  if (!isLaneAlive(lane) || progress?.phase === 'stopped' || (!progress && live === 'error')) return 'stopped';
  if (rootModeOf(lane) === 'gui' && progress?.phase === 'requesting') return 'requesting';
  if (progress?.phase === 'working') return 'working';
  if (!progress && (live === 'working' || live === 'thinking')) return 'working';
  if (rootModeOf(lane) !== 'gui' &&
    (lane.flow_state === 'working' || lane.flow_state === 'hitl_pending' || lane.flow_state === 'stuck')) return 'working';
  if (unread > 0) return 'unread';
  return 'waiting';
}

export function activityElapsed(at: number | null | undefined, now: number): string {
  if (at == null || !Number.isFinite(at) || at <= 0) return '—';
  const minutes = Math.floor(Math.max(0, now - at) / 60_000);
  return minutes < 1 ? 'now' : minutes < 60 ? `${minutes}m` : `${Math.floor(minutes / 60)}h`;
}

export function requestingLaneCount(lanes: readonly LaneInfo[]): number {
  return lanes.filter(lane => laneDisplayState(lane) === 'requesting').length;
}
